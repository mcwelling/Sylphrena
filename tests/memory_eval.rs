//! `syl memory-eval`, with a stand-in `syl` and podman.
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use syl_core::memory::{MemoryStore, Scope};
use syl_rs::memory_eval::{chance, count_event, parse_tasks, report, run_all, Outcome, Run, Scratch};
use tokio_util::sync::CancellationToken;

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
}

#[test]
fn tasks_are_checked() {
    let one = "[[task]]\nname = \"a\"\nprompt = \"p\"\ncheck = \"true\"\n";
    let t = parse_tasks(one).unwrap();
    assert_eq!((t.runs, t.tasks[0].commit.as_str()), (3, "HEAD"));
    assert!(parse_tasks(&format!("{one}{one}")).unwrap_err().to_string().contains("two tasks"));
    assert!(parse_tasks("task = []").is_err());
    assert!(parse_tasks(&one.replace("check", "chekc")).is_err());
}

#[test]
fn the_sign_test_is_right() {
    assert_eq!(chance(0, 0), 1.0);
    assert!((chance(5, 0) - 0.0625).abs() < 1e-12);
    assert!((chance(1, 7) - 0.0703125).abs() < 1e-12);
    assert_eq!(chance(3, 3), 1.0);
}

#[test]
fn broken_runs_count_for_neither_side() {
    let run = |memory, round, passed, broke: Option<&str>| Run {
        task: "t".into(),
        memory,
        round,
        outcome: Outcome { passed, broke: broke.map(String::from), ..Default::default() },
    };
    let text = report(&[run(true, 0, true, None), run(false, 0, false, None), run(true, 1, true, None), run(false, 1, false, Some("API down"))]);
    assert!(text.contains("Of 1 pairs, memory alone passed 1") && text.contains("doesn't settle it"), "{text}");
    assert!(text.contains("without memory  0/1 passed") && text.contains("API down"), "{text}");
}

#[test]
fn subagents_are_counted() {
    let mut o = Outcome::default();
    let usage = r#"{"type":"usage","request":{"input_tokens":1000000,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0},"session":{}}"#;
    count_event(usage, "claude-opus-5-5", &mut o);
    count_event(&format!(r#"{{"type":"subagent","event":{usage}}}"#), "claude-opus-5-5", &mut o);
    count_event("not json", "claude-opus-5-5", &mut o);
    assert_eq!((o.requests, o.usage.input_tokens, o.cost_usd), (2, 2_000_000, 8.0));
}

#[tokio::test]
async fn every_run_starts_afresh_and_nothing_is_left_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let home = tmp.path().join("home/.syl");
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q"]);
    std::fs::write(project.join("a.txt"), "start\n").unwrap();
    // Part of .syl is in git: it mustn't reach the runs.
    std::fs::create_dir_all(project.join(".syl/memory")).unwrap();
    std::fs::write(project.join(".syl/memory/tracked.md"), "in git, not approved").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-qm", "one"]);
    let store = MemoryStore::new(&project, Some(&home));
    store.change(Scope::Project, "hint", |_| Ok(Some("the answer is 42".into()))).unwrap();
    std::fs::write(project.join(".syl/memory/planted.md"), "not approved").unwrap();

    // Podman: `exec` runs the command here, in the scratch clone.
    let scratch_dir = tmp.path().join("scratch");
    let podman = tmp.path().join("podman");
    script(
        &podman,
        &format!(
            "#!/bin/sh\necho \"$1\" >> {log}\ncase \"$1\" in\n exec) shift\n  while :; do case \"$1\" in --env|--workdir) shift 2;; -i) shift;; *) break;; esac; done\n  shift; cd {dir} || exit 125\n  if [ \"$1\" = /bin/sh ] && [ \"$4\" = urithiru-exec ]; then shift 4; fi\n  if [ \"$1\" = timeout ]; then shift 4; fi\n  exec \"$@\";;\n inspect) echo true;;\nesac\n",
            log = tmp.path().join("podman.log").display(),
            dir = scratch_dir.display()
        ),
    );
    // Syl: solves the task only if it finds the memory, says so, and leaves
    // a mess (a file, a commit, a memory of its own).
    let exe = tmp.path().join("syl");
    script(
        &exe,
        "#!/bin/sh\ntest -e junk && { echo 'not reset' >&2; exit 1; }\ntest -e .syl/memory/mine.md && { echo 'memory not reset' >&2; exit 1; }\n\
         case \"$*\" in *'--provider chatgpt --model test-model'*) ;; *) exit 1;; esac\nprompt=$(cat)\ntouch junk; echo mine > .syl/memory/mine.md\n\
         case \"$*\" in *--no-memory*) ;; *) test -e .syl/memory/planted.md || test -e .syl/memory/tracked.md || cp .syl/memory/hint.md a.txt; esac\n\
         test \"$prompt\" = 'answer it' || exit 1\n\
         git -c user.name=t -c user.email=t@example.com commit -qam mess\n\
         echo '{\"type\":\"usage\",\"request\":{\"input_tokens\":10,\"output_tokens\":1}}'\n",
    );
    let bin = podman.clone();
    let cli = syl_core::config::parse_cli_args(&["--provider", "chatgpt", "--model", "test-model"]);
    let scratch = Scratch::new(&project, &scratch_dir, &exe, Some(&home), Duration::from_secs(30), &cli, move |dir, _| {
        syl_core::container::for_project(dir).with_podman(bin).with_workdir(dir.to_string_lossy().into_owned())
    })
    .unwrap();
    let tasks = parse_tasks("runs = 2\n[[task]]\nname = \"a\"\nprompt = \"answer it\"\ncheck = \"grep -q 42 a.txt\"\n").unwrap();
    let head = std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&project).output().unwrap();
    let head = String::from_utf8(head.stdout).unwrap().trim().to_string();
    let results = tmp.path().join("results.jsonl");
    let runs = run_all(&tasks, &[head], &scratch, &CancellationToken::new(), &results).await.unwrap();

    assert!(report(&runs).contains("ChatGPT plan"));
    assert!(!report(&runs).contains('$'));
    let got: Vec<_> = runs.iter().map(|r| (r.memory, r.outcome.passed, r.outcome.broke.clone(), r.outcome.requests)).collect();
    let with = (true, true, None, 1);
    let without = (false, false, None, 1);
    assert_eq!(got, [with.clone(), without.clone(), without, with], "sides alternate, and only memory helps");
    assert_eq!(std::fs::read_to_string(&results).unwrap().lines().count(), 4);

    scratch.clean_up();
    assert!(!scratch_dir.exists());
    let record = std::fs::read_to_string(home.join("memory-approved.json")).unwrap();
    assert!(!record.contains("scratch") && record.contains("project"), "{record}");
    assert!(std::fs::read_to_string(tmp.path().join("podman.log")).unwrap().lines().any(|l| l == "rm"), "the container is removed");
    assert!(!std::fs::read_to_string(tmp.path().join("podman.log")).unwrap().lines().any(|l| l == "rmi"), "Syl's image isn't");
    assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "start\n", "the project is untouched");
}
