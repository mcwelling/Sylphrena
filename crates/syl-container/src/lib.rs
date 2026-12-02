//! Syl's containers: [urithiru] with Syl's profile.
//!
//! Urithiru owns the container lifecycle and command execution. What is
//! Syl's lives here: the container names, the image Syl's tools are baked
//! into, the read-only `.syl` mount, and the SSH and git setup.
use std::path::Path;

pub use urithiru::*;

/// Containers are named `syl-agent-<hash>`.
pub const NAME_PREFIX: &str = "syl-agent";
/// Repository Syl's image is tagged in: `syl-agent-ready:<hash of its inputs>`.
pub const IMAGE_REPO: &str = "syl-agent-ready";
/// Container name used by Syl versions before per-project names existed.
pub const LEGACY_CONTAINER_NAME: &str = "syl-agent";
/// Label recording the options a container was started with.
const OPTIONS_LABEL: &str = "syl.options";

/// Syl's container name for a project.
pub fn name_for(project_dir: &Path) -> String {
    urithiru::name_for(NAME_PREFIX, project_dir)
}

/// The container for `project_dir`, with Syl's profile.
pub fn for_project(project_dir: &Path) -> Container {
    let dir = project_dir.canonicalize().unwrap_or_else(|_| project_dir.to_path_buf());
    Container::new(&dir, profile(&dir))
}

/// Syl's profile for a (canonical) project directory.
pub fn profile(project_dir: &Path) -> Profile {
    let state_dir = project_dir.join(".syl");
    let mut p = Profile::new(NAME_PREFIX, state_dir.join("container-ready"));
    p.image_repo = IMAGE_REPO.to_string();
    p.options_label = OPTIONS_LABEL.to_string();
    p.legacy_name = Some(LEGACY_CONTAINER_NAME.to_string());
    p.setup = Some(SETUP_TOOLS_CMD.to_string());
    // Rust lives outside /root, so any user can run and update it.
    p.env.extend(["CARGO_HOME=/usr/local/cargo".into(), "RUSTUP_HOME=/usr/local/rustup".into()]);
    // .syl/ is mounted read-only over the workspace copy so code running
    // in the container can't rewrite Syl's memory (injected into the
    // system prompt), workflows (run as commands), session or log.
    p.mounts.push(Mount::read_only(&state_dir, format!("{WORKDIR}/.syl")));

    let home = std::env::var("HOME").unwrap_or_default();
    let ssh_dir = Path::new(&home).join(".ssh");
    if !home.is_empty() && ssh_dir.exists() {
        p.mounts.push(Mount::read_only(&ssh_dir, HOST_SSH_DIR));
        p.after_start.push(SSH_SETUP_CMD.to_string());
    }
    // The host's git identity.
    for key in ["user.name", "user.email"] {
        let value = std::process::Command::new("git")
            .args(["config", "--global", key])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !value.is_empty() {
            p.after_start.push(format!("git config --global {key} {}", shell_quote(&value)));
        }
    }
    p
}

/// Where the host's `~/.ssh` is mounted, read-only.
const HOST_SSH_DIR: &str = "/run/host-ssh";

/// Copies the read-only SSH keys into the user's own `~/.ssh` (ssh refuses
/// keys it doesn't own, and the mount keeps the host's owner), whichever
/// user commands run as.
const SSH_SETUP_CMD: &str = "bash -c '\
    mkdir -p \"$HOME/.ssh\" \
    && cp -r /run/host-ssh/. \"$HOME/.ssh/\" 2>/dev/null; \
    chmod 700 \"$HOME/.ssh\" \
    && find \"$HOME/.ssh\" -type f -exec chmod 600 {} \\; \
    && find \"$HOME/.ssh\" -name \"*.pub\" -exec chmod 644 {} \\; ; \
    ssh-keyscan -H github.com >> \"$HOME/.ssh/known_hosts\" 2>/dev/null; \
    true\
'";

/// Syl's tools, on top of Urithiru's base (which has git, curl,
/// build-essential, pkg-config, python3, ssh, xz, unzip and mise). Built once
/// into Syl's image, tagged by a hash of this command.
const SETUP_TOOLS_CMD: &str = concat!(
    "apt-get update -qq && ",
    "apt-get install -y --no-install-recommends ",
    "perl jq poppler-utils chafa python3-pil ripgrep wget libssl-dev file less && ",
    // timg is arch-specific — install best-effort so it never blocks the chain
    "apt-get install -y timg 2>/dev/null || echo 'timg not available in repos, skipping' && ",
    // yq, for this machine's architecture (amd64 or arm64)
    "wget -qO /usr/local/bin/yq https://github.com/mikefarah/yq/releases/latest/download/yq_linux_$(dpkg --print-architecture) && ",
    "chmod +x /usr/local/bin/yq && ",
    // Rust toolchain via rustup, outside /root and writable by any user, so
    // it works whether commands run as root or as the host user. The
    // profile sets the same CARGO_HOME and RUSTUP_HOME for commands.
    "export CARGO_HOME=/usr/local/cargo RUSTUP_HOME=/usr/local/rustup && ",
    "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain stable --profile minimal && ",
    "chmod -R a+rwX /usr/local/cargo /usr/local/rustup && ",
    // Symlink into /usr/local/bin so non-login bash shells find cargo/rustc
    "ln -sf /usr/local/cargo/bin/cargo /usr/local/bin/cargo && ",
    "ln -sf /usr/local/cargo/bin/rustc /usr/local/bin/rustc && ",
    "ln -sf /usr/local/cargo/bin/rustup /usr/local/bin/rustup && ",
    "rm -rf /var/lib/apt/lists/*"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_names_existing_containers_have() {
        let p = profile(Path::new("/Users/me/code/a"));
        assert_eq!(p.name_prefix, "syl-agent");
        assert_eq!(p.image_repo, "syl-agent-ready");
        assert_eq!(p.base_image, None);
        assert_eq!(p.options_label, "syl.options");
        assert_eq!(p.marker, Path::new("/Users/me/code/a/.syl/container-ready"));
        assert_eq!(p.legacy_name.as_deref(), Some("syl-agent"));
        assert_eq!(p.mounts[0], Mount::read_only("/Users/me/code/a/.syl", "/workspace/.syl"));
    }

    #[test]
    fn yq_matches_the_machine() {
        assert!(SETUP_TOOLS_CMD.contains("yq_linux_$(dpkg --print-architecture)"));
        assert!(!SETUP_TOOLS_CMD.contains("amd64"));
    }

    #[test]
    fn nothing_depends_on_running_as_root() {
        assert!(!SETUP_TOOLS_CMD.contains("/root"), "tools must be usable by the host user");
        assert!(!SSH_SETUP_CMD.contains("/root") && !SSH_SETUP_CMD.contains("/usr/local/bin"));
        let p = profile(Path::new("/Users/me/code/a"));
        assert!(p.env.contains(&"CARGO_HOME=/usr/local/cargo".to_string()));
        assert!(p.mounts.iter().all(|m| !m.container.starts_with("/root")));
    }
}
