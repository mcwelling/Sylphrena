//! `/memory`, `/search`, and the question at startup about memories that
//! came with a project.
use std::path::Path;

use syl_core::memory::entry::Note;
use syl_core::memory::prompt::missing_paths;
use syl_core::memory::store::hash;
use syl_core::memory::{age, stats, today, tools, Memory, MemoryStore, Scope};
use syl_core::session::one_line;
use syl_core::session_search::{search_text, SessionIndex};
use syl_core::util::visible;

use crate::slash::SlashAction;

pub const USAGE: &str = "\
/memory                      List memories
/memory <key>                Show one (user/<key> for one of your own, kept for every project)
/memory edit <key>           Open one in $EDITOR, or start a new one
/memory delete <key>         Delete one
/memory undo [key]           Put back the last change (again to go further back)
/memory trust                Review memories that came with this project
/memory stats                Which memories get opened, and searches that found nothing
/memory on | off             Use memory or not, from the next /clear or /resume";

/// `user/key`, `project/key` or `key`. Without a scope, the project's
/// memory, unless only the user has one by that name.
fn target(store: &MemoryStore, arg: &str) -> (Scope, String) {
    if let Some((scope, key)) = arg.split_once('/') {
        if let Some(s) = Scope::parse(scope) {
            return (s, key.to_string());
        }
    }
    let scope = if store.find(Scope::Project, arg).is_none() && store.find(Scope::User, arg).is_some() {
        Scope::User
    } else {
        Scope::Project
    };
    (scope, arg.to_string())
}

/// A code for exactly these memories, so that what is approved is what was
/// shown.
fn code(held: &[Memory]) -> String {
    let all: Vec<String> = held.iter().map(|m| format!("{}={}", m.key, m.hash)).collect();
    hash(&all.join("\n"))[..8].to_string()
}

/// Memories in full, for the user to judge.
fn show_all(memories: &[Memory]) -> String {
    memories
        .iter()
        .map(|m| {
            let body: String = visible(&m.raw).trim_end().lines().map(|l| format!("  │ {l}\n")).collect();
            format!("{}\n{body}", visible(&m.key))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list(store: &MemoryStore, on: bool) -> String {
    let (all, problems) = store.read_all();
    let (used, held): (Vec<Memory>, Vec<Memory>) = all.into_iter().partition(|m| m.approved);
    let mut out = Vec::new();
    if !on {
        out.push("Memory is off (/memory on).".to_string());
    }
    if used.is_empty() {
        out.push("No memories.".to_string());
    } else {
        let now = today();
        for m in &used {
            let name = if m.scope == Scope::User { m.id() } else { m.key.clone() };
            let pin = if m.note.pin { "pinned · " } else { "" };
            let when = age(&m.updated, &now).unwrap_or_else(|| one_line(&m.updated, 20));
            out.push(format!("{}  ({pin}{when})\n    {}", visible(&name), one_line(&m.note.description, 110)));
            let gone = missing_paths(store, m);
            if !gone.is_empty() {
                out.push(format!("    may be out of date: {} no longer there", gone.join(", ")));
            }
        }
        out.push(format!("\n{}: {}.", if used.len() == 1 { "1 memory".into() } else { format!("{} memories", used.len()) }, tools::loads_as(store)));
    }
    if !held.is_empty() {
        let keys: Vec<String> = held.iter().map(|m| one_line(&m.key, 60)).collect();
        out.push(format!("Not loaded, because Syl didn't write them here: {}. Review with /memory trust.", keys.join(", ")));
    }
    out.extend(problems.iter().map(|p| format!("Can't be read: {}", visible(p))));
    out.join("\n")
}

fn trust(store: &MemoryStore, given: &str) -> String {
    let held = store.held_back();
    if held.is_empty() {
        return "Nothing to review: every memory here was written by Syl or approved.".to_string();
    }
    let code = code(&held);
    if given == code {
        return match store.approve(&held) {
            Ok(()) => format!("Approved {}. Syl uses them from your next message on.", held.len()),
            Err(e) => format!("Couldn't approve them: {e:#}"),
        };
    }
    let changed = if given.is_empty() { "" } else { "That isn't the code for what is there now, so nothing was approved.\n\n" };
    format!(
        "{changed}These came with the project, or were changed outside Syl. Approved, they are shown to the model as its own notes:\n\n{}\n\
         To approve exactly these: /memory trust {code}\nTo refuse one, delete its file in .syl/memory/.",
        show_all(&held)
    )
}

fn stats_text(store: &MemoryStore, sessions_dir: &Path) -> String {
    let s = stats::gather(sessions_dir);
    let mut out = vec![format!("{} sessions, {} memory changes, {} searches of past sessions.", s.sessions, s.writes, s.searches)];
    let mut opened: Vec<(&String, &usize)> = s.opened.iter().collect();
    opened.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    out.push(if opened.is_empty() { "No memory has been opened with memory_read.".into() } else { "Opened:".to_string() });
    out.extend(opened.iter().take(20).map(|(k, n)| format!("  {n:>3}×  {}", one_line(k, 80))));
    let never: Vec<String> =
        store.approved().iter().filter(|m| !s.opened.contains_key(&m.key)).map(|m| one_line(&m.key, 60)).collect();
    if !never.is_empty() {
        out.push(format!("Never opened (they may still have been used from the prompt): {}", never.join(", ")));
    }
    if !s.misses.is_empty() {
        out.push("Searches that found nothing:".to_string());
        out.extend(s.misses.iter().rev().take(10).map(|q| format!("  {}", one_line(q, 100))));
    }
    out.join("\n")
}

/// Run `/memory <args>`.
///
/// `allowed` is false when config.toml or `--no-memory` turned memory off
/// for this run, which `/memory on` doesn't change.
pub fn memory(args: &str, store: &MemoryStore, on: bool, allowed: bool, sessions_dir: &Path) -> (SlashAction, String) {
    let (word, rest) = args.split_once(char::is_whitespace).map_or((args, ""), |(w, r)| (w, r.trim()));
    let say = |s: String| (SlashAction::Continue, s);
    let result = |r: anyhow::Result<syl_core::memory::Change>, verb: &str| match r {
        Ok(c) => format!("{verb} {}.\n{}", c.key, visible(&c.diff())),
        Err(e) => format!("{e:#}"),
    };
    match (word, rest) {
        ("", _) => say(list(store, on)),
        ("help", _) => say(USAGE.to_string()),
        ("trust", code) => say(trust(store, code)),
        ("stats", _) => say(stats_text(store, sessions_dir)),
        ("undo", key) => {
            let (scope, key) = match key.split_once('/').and_then(|(s, k)| Some((Scope::parse(s)?, k))) {
                Some((s, k)) => (Some(s), k),
                None => (None, key),
            };
            say(result(store.undo(scope, Some(key).filter(|k| !k.is_empty())), "Undid the last change to"))
        }
        ("on", "") if !allowed => {
            say("Memory was turned off by config.toml or --no-memory. Start Syl without that to use it.".to_string())
        }
        ("on" | "off", "") => {
            let on = word == "on";
            let what = if on {
                "Memory is on. A conversation started without it gets it after /clear."
            } else {
                "Memory is off: the memory tools refuse now, and conversations from the next /clear on get no memories. \
                 What this conversation has already seen stays in it."
            };
            (SlashAction::SetMemory(on), what.to_string())
        }
        ("edit" | "delete", "") => say(format!("Usage: /memory {word} <key>")),
        ("edit", arg) => {
            let (scope, key) = target(store, arg);
            (SlashAction::EditMemory { scope, key }, String::new())
        }
        ("delete", arg) => {
            let (scope, key) = target(store, arg);
            say(result(store.change(scope, &key, |_| Ok(None)), "Deleted"))
        }
        _ => {
            let (scope, key) = target(store, args);
            say(match store.find(scope, &key) {
                Some(m) if m.approved => visible(&tools::describe(store, &m)),
                Some(m) => format!("Not approved, so not loaded (/memory trust):\n\n{}", show_all(&[m])),
                None => format!("Memory '{args}' not found. /memory help lists the commands."),
            })
        }
    }
}

/// The text to open in the editor for a memory: its file, or a new one.
pub fn editable(store: &MemoryStore, scope: Scope, key: &str) -> Result<(Option<String>, String), String> {
    match store.find(scope, key) {
        Some(m) if !m.approved => Err(format!("'{key}' isn't approved yet: review it with /memory trust first.")),
        Some(m) => Ok((Some(m.hash), m.raw)),
        None => Ok((None, Note { created: Some(today()), updated: Some(today()), ..Default::default() }.render())),
    }
}

/// Save what the user wrote, unless the memory changed meanwhile.
pub fn save_edited(store: &MemoryStore, scope: Scope, key: &str, opened: Option<&str>, text: &str) -> String {
    if Note::parse(text).body.is_empty() {
        return "It has no text, so nothing was saved.".to_string();
    }
    let saved = store.change(scope, key, |now| {
        if now.map(|m| m.hash.as_str()) != opened {
            anyhow::bail!("'{key}' was changed by another session while you were editing, so yours wasn't saved");
        }
        if now.is_some_and(|m| m.raw == text) {
            return Ok(Some(text.to_string()));
        }
        // Syl keeps the date in files that have a header.
        let mut note = Note::parse(text);
        if note.created.is_none() && note.updated.is_none() {
            return Ok(Some(text.to_string()));
        }
        note.updated = Some(today());
        Ok(Some(note.render()))
    });
    match saved {
        Ok(c) if c.before == c.after => "No change.".to_string(),
        Ok(c) => format!("Saved {key}.\n{}", visible(&c.diff())),
        Err(e) => format!("{e:#}"),
    }
}

/// `/search <words>`.
pub fn search(query: &str, sessions_dir: &Path, project: &Path, user_dir: Option<&Path>) -> String {
    if query.is_empty() {
        return "Usage: /search <words>  (what you and Syl said in past sessions here)".to_string();
    }
    let found = SessionIndex::open(sessions_dir, project, user_dir).and_then(|mut i| search_text(&mut i, query, 10, None));
    match found {
        Ok(t) => format!("{}\n/resume <session> opens one.", visible(&t)),
        Err(e) => format!("Couldn't search: {e:#}"),
    }
}

/// At startup: show memories that came with the project and ask. Reads the
/// answer from stdin.
pub fn ask_at_startup(store: &MemoryStore) {
    use std::io::Write;
    let held = store.held_back();
    if held.is_empty() {
        return;
    }
    println!("[Syl] This project has memories Syl didn't write here (or that were changed outside Syl):\n");
    println!("{}", show_all(&held));
    print!("Load them, as Syl's own notes? Say yes only if you know where they came from. [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if matches!(answer.trim(), "y" | "Y" | "yes") {
        // Exactly the contents shown above, even if a file changed since.
        if let Err(e) = store.approve(&held) {
            println!("[Syl] Couldn't record that, so they aren't loaded: {e:#}");
        }
    } else {
        println!("[Syl] Not loaded. /memory trust reviews them later.");
    }
}
