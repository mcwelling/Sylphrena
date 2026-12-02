//! `env_show` and `env_add`: the container's environment, through Urithiru.
//!
//! `env_add` installs into the running container straight away (a tool from
//! mise's registry through the shared runtimes volume, or a Debian package
//! with apt) and returns the spec change that would keep it, as a diff. It
//! never edits the project: the model is told to show the diff to the user.
use serde_json::Value;
use syl_container::env::AddKind;
use syl_container::Container;
use tokio_util::sync::CancellationToken;

pub async fn env_show(container: &Container) -> (String, bool) {
    let c = container.clone();
    match tokio::task::spawn_blocking(move || c.env_show()).await {
        Ok(v) => (serde_json::to_string_pretty(&v).unwrap_or_default(), false),
        Err(e) => (format!("[Tool error: {e}]"), true),
    }
}

pub async fn env_add(input: &Value, container: &Container, cancel: &CancellationToken) -> (String, bool) {
    let Some(name) = input["name"].as_str().map(str::trim).filter(|n| !n.is_empty()) else {
        return ("[Tool error: env_add needs a name]".into(), true);
    };
    let kind = match input["kind"].as_str() {
        None => AddKind::Auto,
        Some(k) => match AddKind::parse(k) {
            Some(k) => k,
            None => return (format!("[Tool error: kind must be auto, tool or package, not {k}]"), true),
        },
    };
    let c = container.clone();
    let owned = name.to_string();
    let work = tokio::task::spawn_blocking(move || c.env_add(&owned, kind, &|_| {}));
    let result = tokio::select! {
        r = work => r,
        // The install itself can't be stopped half-way; it finishes in the
        // background and nothing is reported.
        _ = cancel.cancelled() => return ("[Cancelled]".into(), true),
    };
    match result {
        Ok(Ok(added)) => (describe(&added), false),
        Ok(Err(e)) => (format!("[Tool error: {e}]"), true),
        Err(e) => (format!("[Tool error: {e}]"), true),
    }
}

/// Run a command and report whether a failure is the environment's or the
/// code's, with the `env_add` that would fix each environment finding.
pub async fn env_check(input: &Value, config: &crate::config::AppConfig, container: &Container, cancel: &CancellationToken) -> (String, bool) {
    let Some(command) = input["command"].as_str().filter(|c| !c.trim().is_empty()) else {
        return ("[Tool error: env_check needs a command]".into(), true);
    };
    let secs = input["timeout_secs"].as_u64().unwrap_or(config.timeout_ms / 1000).clamp(1, 24 * 3600);
    match container.env_check(command, std::time::Duration::from_secs(secs), cancel).await {
        Ok(r) => (describe_check(&r), false),
        Err(syl_container::ExecError::Cancelled) => ("[Cancelled]".into(), true),
        Err(e) => (format!("[Tool error: {e}]"), true),
    }
}

/// The check for the model: the verdict first, then each finding with its
/// suggestion, then the output's tails.
fn describe_check(r: &Value) -> String {
    let status = r["status"].as_str().unwrap_or("unknown");
    let mut out = match status {
        "passed" => "Passed.".to_string(),
        "environment" => "Failed, and the environment is at fault:".to_string(),
        "code" => "Failed, and nothing points at the environment: look at the code (or at a failure Urithiru doesn't recognise).".to_string(),
        "timed_out" => format!("Timed out: {}.", r["note"].as_str().unwrap_or("")),
        "not_running" => format!("Not run: {}.", r["note"].as_str().unwrap_or("")),
        other => format!("Status: {other}."),
    };
    if let Some(code) = r["exit_code"].as_i64() {
        out.push_str(&format!(" (exit {code})"));
    }
    for f in r["findings"].as_array().into_iter().flatten() {
        out.push_str(&format!("\n- {}: {}", f["kind"].as_str().unwrap_or(""), f["what"].as_str().unwrap_or("")));
        if let Some(s) = f["suggestion"].as_object() {
            out.push_str(&format!(
                " → env_add {{\"name\": \"{}\", \"kind\": \"{}\"}} ({} confidence)",
                s["env_add"]["name"].as_str().unwrap_or(""),
                s["env_add"]["kind"].as_str().unwrap_or("auto"),
                s["confidence"].as_str().unwrap_or("")
            ));
        }
        if let Some(line) = f["line"].as_str().filter(|l| !l.is_empty()) {
            out.push_str(&format!("\n  from: {line}"));
        }
    }
    for (label, key) in [("stdout", "stdout_tail"), ("stderr", "stderr_tail")] {
        if let Some(t) = r[key].as_str().filter(|t| !t.trim().is_empty()) {
            out.push_str(&format!("\n\n{label} (last lines):\n{t}"));
        }
    }
    out
}

/// The result for the model: what's installed, and the change to show the
/// user.
fn describe(a: &syl_container::env::Added) -> String {
    let what = match &a.version {
        Some(v) => format!("{} {} {v}", a.kind, a.name),
        None => format!("{} {}", a.kind, a.name),
    };
    let file = a.file.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    format!(
        "Installed {what} in the container; it's available now.\n\n\
         It isn't permanent: a recreated container won't have it. Show the user this proposed change to {file} \
         and let them decide whether to apply it. Don't apply it yourself unless they ask.\n\n```diff\n{}```",
        a.diff
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_result_carries_the_diff_and_says_it_is_a_proposal() {
        let a = syl_container::env::Added {
            kind: "tool",
            name: "protoc".into(),
            version: Some("29.3".into()),
            file: "/p/mise.toml".into(),
            new_text: "[tools]\nprotoc = \"29.3\"\n".into(),
            diff: "--- /dev/null\n+++ b/mise.toml\n@@ -0,0 +1,2 @@\n+[tools]\n+protoc = \"29.3\"\n".into(),
        };
        let out = describe(&a);
        assert!(out.starts_with("Installed tool protoc 29.3 in the container"), "{out}");
        assert!(out.contains("proposed change to mise.toml"));
        assert!(out.contains("Don't apply it yourself"));
        assert!(out.contains("```diff\n--- /dev/null\n+++ b/mise.toml\n"));
    }

    #[tokio::test]
    async fn bad_input_is_an_error_not_a_panic() {
        let c = syl_container::Container::new(std::path::Path::new("/nonexistent"), syl_container::Profile::new("t", "/m"))
            .with_engine_binary(syl_container::Engine::Podman, "/nonexistent/engine");
        let cancel = CancellationToken::new();
        assert!(env_add(&serde_json::json!({}), &c, &cancel).await.1);
        let (out, err) = env_add(&serde_json::json!({"name": "jq", "kind": "brew"}), &c, &cancel).await;
        assert!(err && out.contains("auto, tool or package"), "{out}");
        let (out, err) = env_add(&serde_json::json!({"name": "jq"}), &c, &cancel).await;
        assert!(err && out.contains("isn't running"), "{out}");
    }

    #[test]
    fn the_check_reads_as_a_verdict_with_suggestions() {
        let r = serde_json::json!({
            "status": "environment", "exit_code": 1,
            "findings": [{"kind": "missing_header", "what": "openssl/ssl.h",
                "line": "x.c:1:10: fatal error: openssl/ssl.h: No such file or directory",
                "suggestion": {"env_add": {"name": "libssl-dev", "kind": "package"}, "confidence": "high"}}],
            "stdout_tail": "", "stderr_tail": "x.c:1:10: fatal error: openssl/ssl.h: No such file or directory"
        });
        let out = describe_check(&r);
        assert!(out.starts_with("Failed, and the environment is at fault: (exit 1)"), "{out}");
        assert!(out.contains("- missing_header: openssl/ssl.h → env_add {\"name\": \"libssl-dev\", \"kind\": \"package\"} (high confidence)"), "{out}");
        assert!(out.contains("stderr (last lines):"));
        assert!(describe_check(&serde_json::json!({"status": "code", "exit_code": 1})).contains("look at the code"));
    }
}
