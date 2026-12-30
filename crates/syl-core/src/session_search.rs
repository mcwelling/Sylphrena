//! Searching what was said in past sessions.
//!
//! The index is an SQLite full-text table of the user's messages and
//! Syl's replies. Tool output is left out: it is bulky, and more likely to
//! hold secrets or text from elsewhere. It is only a cache of the session
//! logs, brought up to date before each search, and lives in
//! `~/.syl/cache/` rather than the project, which could ship a database of
//! its own. Sessions recorded in another directory (a clone's `.syl/`, or
//! this project before it was moved) are skipped.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

use crate::api::types::{ContentBlock, MessageContent};
use crate::session::{format_utc, load_entries, one_line, Entry, EntryKind};

/// How the output of a search that found nothing starts.
pub const NOTHING: &str = "No past session mentions";

/// Bump to rebuild every index.
const SCHEMA: i64 = 1;
const MAX_HITS: usize = 20;
const MAX_MESSAGE: usize = 3_000;
const MAX_EXCHANGE: usize = 12_000;

/// One thing said in a session.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub entry: String,
    pub ts: u64,
    /// `user` or `syl`.
    pub who: &'static str,
    /// Starts an exchange (a prompt, not steering).
    pub prompt: bool,
    pub text: String,
}

/// What the user and Syl said, in order.
pub fn said(entries: &[Entry]) -> Vec<Said> {
    entries
        .iter()
        .filter_map(|e| {
            let (who, prompt, text) = match &e.kind {
                EntryKind::Steer { text } => ("user", false, text.clone()),
                EntryKind::Message { message } => {
                    let user = message.role == "user";
                    let text = match &message.content {
                        MessageContent::Text(t) => t.clone(),
                        MessageContent::Blocks(b) => b
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Text { text, .. } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    };
                    (if user { "user" } else { "syl" }, user, text)
                }
                _ => return None,
            };
            (!text.trim().is_empty()).then(|| Said { entry: e.id.clone(), ts: e.ts, who, prompt, text })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub session: String,
    pub entry: String,
    pub ts: u64,
    pub who: String,
    /// The words around the match, matches in «».
    pub extract: String,
}

pub struct SessionIndex {
    conn: Connection,
    sessions_dir: PathBuf,
    project: PathBuf,
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Whether a session was recorded in `project` (a canonical path).
fn recorded_in(entries: &[Entry], project: &Path) -> bool {
    entries.iter().any(|e| matches!(&e.kind, EntryKind::Session { cwd, .. } if canonical(Path::new(cwd)) == project))
}

impl SessionIndex {
    /// Open the project's index, making a new one if it is missing or
    /// damaged. Without `user_dir` (`~/.syl`) it is built in memory.
    pub fn open(sessions_dir: &Path, project_dir: &Path, user_dir: Option<&Path>) -> Result<Self> {
        let project = canonical(project_dir);
        let conn = match user_dir {
            None => prepare(Connection::open_in_memory()?)?,
            Some(u) => {
                let dir = u.join("cache");
                make_private_dir(&dir)?;
                let name = hex::encode(Sha256::digest(project.to_string_lossy().as_bytes()));
                let path = dir.join(format!("sessions-{}.db", &name[..16]));
                match Connection::open(&path).map_err(anyhow::Error::from).and_then(prepare) {
                    Ok(c) => c,
                    // Another Syl has it: not damage.
                    Err(e) if is_busy(&e) => return Err(e.context("the session index is in use")),
                    Err(e) => {
                        tracing::warn!("rebuilding the session index: {e:#}");
                        std::fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?;
                        prepare(Connection::open(&path)?)?
                    }
                }
            }
        };
        Ok(SessionIndex { conn, sessions_dir: sessions_dir.to_path_buf(), project })
    }

    /// Index logs that are new or changed, and forget ones that are gone.
    /// Returns how many sessions were skipped as another directory's.
    pub fn refresh(&mut self) -> Result<usize> {
        let mut on_disk: HashMap<String, (i64, i64)> = HashMap::new();
        if let Ok(read) = std::fs::read_dir(&self.sessions_dir) {
            for e in read.filter_map(|e| e.ok()) {
                let path = e.path();
                let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else { continue };
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if !meta.is_file() {
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos() as i64);
                on_disk.insert(id.to_string(), (meta.len() as i64, mtime));
            }
        }
        // Immediate: two Syls refreshing at once take turns, rather than
        // one failing when it goes from reading to writing.
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let known: HashMap<String, (i64, i64)> = tx
            .prepare("SELECT session, size, mtime FROM logs")?
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, state) in &known {
            if on_disk.get(id) != Some(state) {
                tx.execute("DELETE FROM said WHERE session = ?1", params![id])?;
                tx.execute("DELETE FROM logs WHERE session = ?1", params![id])?;
            }
        }
        for (id, state) in &on_disk {
            if known.get(id) == Some(state) {
                continue;
            }
            let entries = load_entries(&self.sessions_dir, id).unwrap_or_default();
            let ours = recorded_in(&entries, &self.project);
            tx.execute("INSERT INTO logs (session, size, mtime, ours) VALUES (?1, ?2, ?3, ?4)", params![id, state.0, state.1, ours])?;
            if ours {
                let mut add = tx.prepare_cached("INSERT INTO said (text, session, entry, who, ts) VALUES (?1, ?2, ?3, ?4, ?5)")?;
                for s in said(&entries) {
                    add.execute(params![s.text, id, s.entry, s.who, s.ts as i64])?;
                }
            }
        }
        let skipped: i64 = tx.query_row("SELECT count(*) FROM logs WHERE NOT ours", [], |r| r.get(0))?;
        tx.commit()?;
        Ok(skipped as usize)
    }

    /// The best matches: messages with every word, or failing that any of
    /// them. `skip` is a session to leave out (the current one).
    pub fn search(&self, query: &str, limit: usize, skip: Option<&str>) -> Result<Vec<Hit>> {
        // Quoted, so nothing in a query is FTS5 syntax.
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .map(|w| format!("\"{w}\""))
            .collect();
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, MAX_HITS);
        let all = self.matching(&words.join(" "), limit, skip)?;
        if !all.is_empty() || words.len() == 1 {
            return Ok(all);
        }
        self.matching(&words.join(" OR "), limit, skip)
    }

    fn matching(&self, fts: &str, limit: usize, skip: Option<&str>) -> Result<Vec<Hit>> {
        let mut q = self.conn.prepare_cached(
            "SELECT session, entry, ts, who, snippet(said, 0, '«', '»', '…', 40) FROM said \
             WHERE said MATCH ?1 AND session <> ?2 ORDER BY rank, session",
        )?;
        let rows = q.query_map(params![fts, skip.unwrap_or("")], |r| {
            Ok(Hit { session: r.get(0)?, entry: r.get(1)?, ts: r.get::<_, i64>(2)? as u64, who: r.get(3)?, extract: r.get(4)? })
        })?;
        // A fork repeats its original's messages: show each one once.
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for hit in rows {
            let hit = hit?;
            if seen.insert(hit.entry.clone()) {
                out.push(hit);
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// The exchange `entry` is part of: the prompt before it, and what was
    /// said until the next one.
    pub fn exchange(&self, session: &str, entry: &str) -> Result<String> {
        let entries = load_entries(&self.sessions_dir, session).with_context(|| format!("no session {session}"))?;
        if !recorded_in(&entries, &self.project) {
            anyhow::bail!("session {session} was recorded in another directory");
        }
        let all = said(&entries);
        let at = all.iter().position(|s| s.entry == entry).with_context(|| format!("no message {entry} in session {session}"))?;
        let start = all[..=at].iter().rposition(|s| s.prompt).unwrap_or(at);
        let end = all[at + 1..].iter().position(|s| s.prompt).map_or(all.len(), |i| at + 1 + i);
        let mut out = format!("Session {session}, {} UTC. What was said then; it may be out of date.\n", format_utc(all[start].ts));
        for (i, s) in all[start..end].iter().enumerate() {
            let part = format!("\n[{}]\n{}\n", s.who, clip(s.text.trim(), MAX_MESSAGE));
            // The message asked for is always shown.
            if out.len() + part.len() > MAX_EXCHANGE && start + i != at {
                out.push_str("\n[...]\n");
                if start + i > at {
                    break;
                }
                continue;
            }
            out.push_str(&part);
        }
        Ok(out)
    }
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{} [... {} more characters]", &s[..i], s.chars().count() - max),
        None => s.to_string(),
    }
}

fn is_busy(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(e.downcast_ref::<rusqlite::Error>().and_then(|e| e.sqlite_error_code()), Some(DatabaseBusy | DatabaseLocked))
}

fn prepare(conn: Connection) -> Result<Connection> {
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA {
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             DROP TABLE IF EXISTS said;
             DROP TABLE IF EXISTS logs;
             CREATE TABLE logs (session TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, ours INTEGER NOT NULL);
             CREATE VIRTUAL TABLE said USING fts5(
               text, session UNINDEXED, entry UNINDEXED, who UNINDEXED, ts UNINDEXED,
               tokenize = 'porter unicode61');
             PRAGMA user_version = {SCHEMA};
             COMMIT;"
        ))?;
    }
    Ok(conn)
}

/// The index holds what was said, so only the user may read it.
fn make_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Search, as text for the model or the terminal.
pub fn search_text(index: &mut SessionIndex, query: &str, limit: usize, skip: Option<&str>) -> Result<String> {
    let skipped = index.refresh()?;
    let hits = index.search(query, limit, skip)?;
    let mut out = if hits.is_empty() {
        format!("{NOTHING} {}. Other words may find it.", one_line(query, 200))
    } else {
        let lines: Vec<String> = hits
            .iter()
            .map(|h| {
                format!("{} UTC · session {} · entry {} · {}\n  {}", format_utc(h.ts), h.session, h.entry, h.who, one_line(&h.extract, 500))
            })
            .collect();
        lines.join("\n")
    };
    if skipped > 0 {
        out.push_str(&format!("\n({skipped} session(s) recorded in another directory were not searched.)"));
    }
    Ok(out)
}

/// The `session_search` tool. `skip` is the current session, unless some
/// of it has been compacted away.
pub fn run(
    input: &serde_json::Value,
    sessions_dir: Option<&Path>,
    project_dir: &Path,
    user_dir: Option<&Path>,
    skip: Option<&str>,
) -> (String, bool) {
    let go = || -> Result<String> {
        let dir = sessions_dir.context("sessions aren't saved to disk here, so there are none to search")?;
        let arg = |k: &str| input[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        let mut index = SessionIndex::open(dir, project_dir, user_dir)?;
        match (arg("session"), arg("entry"), arg("query")) {
            (Some(s), Some(e), _) => index.exchange(s, e),
            (None, None, Some(q)) => {
                let limit = input["limit"].as_u64().unwrap_or(8) as usize;
                search_text(&mut index, q, limit, skip)
            }
            _ => anyhow::bail!("give a 'query', or a 'session' and 'entry' from a result to read that exchange"),
        }
    };
    match go() {
        Ok(t) => (t, false),
        Err(e) => (format!("[Tool error: {e:#}]"), true),
    }
}
