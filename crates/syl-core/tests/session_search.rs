//! Searching past sessions.
use std::path::Path;

use serde_json::json;
use syl_core::api::types::{ContentBlock, Message, MessageContent};
use syl_core::session::{EntryKind, SessionLog};
use syl_core::session_search::{run, SessionIndex, NOTHING};

fn user(t: &str) -> EntryKind {
    EntryKind::Message { message: Message::user_text(t) }
}

fn syl(t: &str) -> EntryKind {
    EntryKind::Message { message: Message::assistant_blocks(vec![ContentBlock::Text { text: t.into(), cache_control: None }]) }
}

/// Log a session and return its id.
fn session(dir: &Path, cwd: &Path, kinds: Vec<EntryKind>) -> String {
    let mut log = SessionLog::create(Some(dir), cwd);
    for k in kinds {
        log.append(k).unwrap();
    }
    log.id().to_string()
}

struct Setup {
    tmp: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("project/.syl/sessions")).unwrap();
        Setup { tmp }
    }
    fn project(&self) -> std::path::PathBuf {
        self.tmp.path().join("project")
    }
    fn sessions(&self) -> std::path::PathBuf {
        self.project().join(".syl/sessions")
    }
    fn home(&self) -> std::path::PathBuf {
        self.tmp.path().join("home/.syl")
    }
    fn search(&self, input: serde_json::Value) -> String {
        run(&input, Some(&self.sessions()), &self.project(), Some(&self.home()), None).0
    }
}

#[test]
fn finds_the_session_that_fixed_it_and_opens_the_exchange() {
    let s = Setup::new();
    session(&s.sessions(), &s.project(), vec![user("rename the parser module"), syl("Renamed.")]);
    let id = session(
        &s.sessions(),
        &s.project(),
        vec![
            user("the container tests time out"),
            syl("The Podman VM was stopped; starting it fixed the timeouts."),
            user("thanks, now something else"),
        ],
    );
    let out = s.search(json!({"query": "container timeouts fix"}));
    assert!(out.contains(&id), "{out}");
    let entry = out.split("entry ").nth(1).unwrap().split(' ').next().unwrap();
    let exchange = s.search(json!({"session": id, "entry": entry}));
    assert!(exchange.contains("[user]\nthe container tests time out") && exchange.contains("Podman VM was stopped"), "{exchange}");
    assert!(!exchange.contains("something else"), "only that exchange");
}

#[test]
fn tool_output_is_not_searched() {
    let s = Setup::new();
    session(
        &s.sessions(),
        &s.project(),
        vec![
            user("show the config"),
            EntryKind::ToolResult { tool_use_id: "t".into(), content: "TOKEN=hunter2".into(), is_error: false },
            syl("Done."),
        ],
    );
    assert!(s.search(json!({"query": "hunter2"})).starts_with(NOTHING));
}

#[test]
fn sessions_from_elsewhere_are_skipped_and_said_to_be() {
    let s = Setup::new();
    let id = session(&s.sessions(), Path::new("/somebody/else"), vec![user("run the frobnicator"), syl("ok")]);
    let out = s.search(json!({"query": "frobnicator"}));
    assert!(out.starts_with(NOTHING) && out.contains("1 session(s) recorded in another directory"), "{out}");
    let log = syl_core::session::load_entries(&s.sessions(), &id).unwrap();
    assert!(s.search(json!({"session": id, "entry": log[1].id})).contains("another directory"));
}

#[test]
fn the_index_follows_the_logs() {
    let s = Setup::new();
    let mut log = SessionLog::create(Some(&s.sessions()), &s.project());
    log.append(user("alpha")).unwrap();
    assert!(!s.search(json!({"query": "alpha"})).starts_with(NOTHING));
    log.append(syl("beta")).unwrap();
    assert!(!s.search(json!({"query": "beta"})).starts_with(NOTHING), "an appended message is found");
    // A fork repeats the messages: still one result each.
    let fork = log.fork(Some(&s.sessions()), &s.project(), None).unwrap();
    assert_eq!(s.search(json!({"query": "alpha"})).matches("entry ").count(), 1);
    // A deleted session is forgotten.
    let paths = [log.path().unwrap().to_path_buf(), fork.path().unwrap().to_path_buf()];
    for p in paths {
        std::fs::remove_file(p).unwrap();
    }
    assert!(s.search(json!({"query": "alpha"})).starts_with(NOTHING));
}

#[test]
fn a_damaged_index_is_rebuilt() {
    let s = Setup::new();
    session(&s.sessions(), &s.project(), vec![user("alpha")]);
    s.search(json!({"query": "alpha"}));
    let db = std::fs::read_dir(s.home().join("cache")).unwrap().next().unwrap().unwrap().path();
    std::fs::write(&db, "this is not a database, and long enough to be read as a bad header............").unwrap();
    assert!(!s.search(json!({"query": "alpha"})).starts_with(NOTHING));
}

#[test]
fn queries_are_words_not_syntax() {
    let s = Setup::new();
    session(&s.sessions(), &s.project(), vec![user("fix the NEAR(bug) in col:umn \"quoted\"")]);
    for q in ["NEAR(bug", "col:umn", "\"quoted", "fix AND", "bug*", "-fix"] {
        let (out, e) = run(&json!({"query": q}), Some(&s.sessions()), &s.project(), Some(&s.home()), None);
        assert!(!e && !out.starts_with(NOTHING), "{q}: {out}");
    }
    assert!(s.search(json!({"query": "***"})).starts_with(NOTHING));
}

#[test]
fn the_current_session_can_be_left_out() {
    let s = Setup::new();
    let id = session(&s.sessions(), &s.project(), vec![user("alpha")]);
    let mut i = SessionIndex::open(&s.sessions(), &s.project(), None).unwrap();
    i.refresh().unwrap();
    assert_eq!(i.search("alpha", 5, None).unwrap().len(), 1);
    assert_eq!(i.search("alpha", 5, Some(&id)).unwrap().len(), 0);
}

#[test]
fn stats_count_what_was_opened_and_what_was_missed() {
    let s = Setup::new();
    let call = |id: &str, name: &str, input: serde_json::Value| EntryKind::Message {
        message: Message {
            role: "assistant".into(),
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse { id: id.into(), name: name.into(), input }]),
        },
    };
    let result = |id: &str, content: &str| EntryKind::ToolResult { tool_use_id: id.into(), content: content.into(), is_error: false };
    let mut log = SessionLog::create(Some(&s.sessions()), &s.project());
    for k in [
        user("go"),
        call("1", "memory_read", json!({"key": "pkg"})),
        result("1", "pkg [project]"),
        call("2", "session_search", json!({"query": "lost thing"})),
        result("2", &format!("{NOTHING} lost thing.")),
        call("3", "memory_write", json!({"key": "a"})),
        result("3", "Remembered"),
    ] {
        log.append(k).unwrap();
    }
    log.fork(Some(&s.sessions()), &s.project(), None).unwrap();
    let st = syl_core::memory::stats::gather(&s.sessions());
    assert_eq!((st.opened.get("pkg"), st.writes, st.searches), (Some(&1), 1, 1));
    assert_eq!(st.misses, ["lost thing"]);
}
