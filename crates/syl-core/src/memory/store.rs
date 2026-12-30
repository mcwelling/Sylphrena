//! The files: reading, changing and undoing.
//!
//! Every change is made under a lock, written to a temporary file and
//! renamed into place, and leaves the version it replaced in
//! `.history/`, so [`MemoryStore::undo`] can put it back.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::entry::Note;
use super::ledger::Ledger;
use crate::commands::{contained, is_link};
use crate::session::{format_utc, now_ms};
use crate::util::is_safe_key;

/// Files larger than this aren't read as memories.
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Changes kept in `.history/`, per scope.
const MAX_HISTORY: usize = 200;

/// Whose memories: this project's (`.syl/memory/`) or the user's own, for
/// every project (`~/.syl/memory/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    User,
    Project,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
        }
    }

    pub fn parse(s: &str) -> Option<Scope> {
        match s {
            "user" => Some(Scope::User),
            "project" => Some(Scope::Project),
            _ => None,
        }
    }
}

/// A memory as read from disk.
#[derive(Debug, Clone)]
pub struct Memory {
    pub scope: Scope,
    pub key: String,
    pub note: Note,
    /// The whole file.
    pub raw: String,
    /// The file's SHA-256.
    pub hash: String,
    /// `YYYY-MM-DD`: the header's `updated`, else the file's own time.
    pub updated: String,
    /// Written by Syl or approved by the user, with exactly this content.
    pub approved: bool,
}

impl Memory {
    /// `project/key`, unique across scopes.
    pub fn id(&self) -> String {
        id_of(self.scope, &self.key)
    }
}

pub fn id_of(scope: Scope, key: &str) -> String {
    format!("{}/{key}", scope.name())
}

/// What a change did.
#[derive(Debug, Clone)]
pub struct Change {
    pub scope: Scope,
    pub key: String,
    /// The file before (None: it didn't exist) and after (None: deleted).
    pub before: Option<String>,
    pub after: Option<String>,
}

impl Change {
    pub fn diff(&self) -> String {
        let name = format!("{}.md", id_of(self.scope, &self.key));
        crate::tools::fs::unified_diff(&name, self.before.as_deref().unwrap_or(""), self.after.as_deref().unwrap_or(""))
    }

    pub fn hash(&self) -> Option<String> {
        self.after.as_deref().map(hash)
    }
}

pub fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Where a project's memories, and the user's, are kept.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    project_dir: PathBuf,
    user_dir: Option<PathBuf>,
    ledger: Option<Ledger>,
    /// The project is the home directory: `.syl/memory/` is the user's own.
    is_home: bool,
}

impl MemoryStore {
    /// `user_dir` is `~/.syl`. Without one there are no user memories, and
    /// no project memory can be approved (so none is loaded or written).
    pub fn new(project_dir: &Path, user_dir: Option<&Path>) -> Self {
        let own = project_dir.join(".syl");
        let is_home = user_dir.is_some_and(|u| match (u.canonicalize(), own.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => u == own,
        });
        MemoryStore {
            project_dir: project_dir.to_path_buf(),
            user_dir: user_dir.filter(|_| !is_home).map(Path::to_path_buf),
            ledger: user_dir.map(|u| Ledger::new(u, project_dir)),
            is_home,
        }
    }

    /// Whether the project is the home directory, so that its memories are
    /// the user's own, seen in every project.
    pub fn is_home(&self) -> bool {
        self.is_home
    }

    pub fn project_dir(&self) -> &Path {
        &self.project_dir
    }

    /// The directory for a scope (in the home directory both are the same).
    pub fn dir(&self, scope: Scope) -> PathBuf {
        match (&self.user_dir, scope) {
            (Some(u), Scope::User) => u.join("memory"),
            _ => self.project_dir.join(".syl/memory"),
        }
    }

    /// The scope a request for `scope` is stored under.
    fn effective(&self, scope: Scope) -> Result<Scope> {
        match scope {
            Scope::User if self.is_home => Ok(Scope::Project),
            Scope::User if self.user_dir.is_none() => bail!("there is no home directory to keep user memories in"),
            s => Ok(s),
        }
    }

    /// A project's directories mustn't lead out of it through a link.
    fn dir_is_safe(&self, scope: Scope, dir: &Path) -> bool {
        scope == Scope::User || contained(dir, &self.project_dir)
    }

    fn read_scope(&self, scope: Scope) -> (Vec<Memory>, Vec<String>) {
        let dir = self.dir(scope);
        let (mut found, mut problems) = (Vec::new(), Vec::new());
        let Ok(read) = std::fs::read_dir(&dir) else { return (found, problems) };
        if !self.dir_is_safe(scope, &dir) {
            problems.push(format!("{} leads outside the project through a symbolic link; not read", dir.display()));
            return (found, problems);
        }
        let approved = match (&self.ledger, scope, self.is_home) {
            (Some(l), Scope::Project, false) => l.approved(),
            _ => BTreeMap::new(),
        };
        for e in read.filter_map(|e| e.ok()) {
            let name = e.file_name();
            let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".md")) else { continue };
            if key.is_empty() || key.starts_with('.') || key.chars().any(char::is_control) {
                continue;
            }
            match read_file(&e.path()) {
                Ok((raw, modified)) => {
                    let hash = hash(&raw);
                    let note = Note::parse(&raw);
                    let trusted = scope == Scope::User
                        || self.is_home
                        || approved.get(key).is_some_and(|h| h.contains(&hash));
                    found.push(Memory {
                        scope,
                        key: key.to_string(),
                        updated: note.updated.clone().unwrap_or(modified),
                        note,
                        raw,
                        hash,
                        approved: trusted,
                    });
                }
                Err(why) => problems.push(format!("{}: {why}", id_of(scope, key))),
            }
        }
        found.sort_by(|a, b| a.key.cmp(&b.key));
        problems.sort();
        (found, problems)
    }

    /// Every memory file, the user's first, and what couldn't be read.
    pub fn read_all(&self) -> (Vec<Memory>, Vec<String>) {
        let (mut all, mut problems) = (Vec::new(), Vec::new());
        if self.user_dir.is_some() {
            (all, problems) = self.read_scope(Scope::User);
        }
        let (project, more) = self.read_scope(Scope::Project);
        all.extend(project);
        problems.extend(more);
        (all, problems)
    }

    /// The memories that may be used.
    pub fn approved(&self) -> Vec<Memory> {
        self.read_all().0.into_iter().filter(|m| m.approved).collect()
    }

    /// Memories Syl didn't write and the user hasn't approved.
    pub fn held_back(&self) -> Vec<Memory> {
        self.read_all().0.into_iter().filter(|m| !m.approved).collect()
    }

    /// Approve these exact contents.
    pub fn approve(&self, memories: &[Memory]) -> Result<()> {
        let entries: Vec<(String, String)> = memories
            .iter()
            .filter(|m| m.scope == Scope::Project)
            .map(|m| (m.key.clone(), m.hash.clone()))
            .collect();
        self.approve_hashes(&entries)
    }

    fn approve_hashes(&self, entries: &[(String, String)]) -> Result<()> {
        if self.is_home || entries.is_empty() {
            return Ok(());
        }
        let ledger = self.ledger.as_ref().context("there is no home directory to record approvals in")?;
        ledger.approve(entries)
    }

    /// Drop every approval for this project.
    pub fn forget_approvals(&self) -> Result<()> {
        self.ledger.as_ref().map_or(Ok(()), Ledger::forget)
    }

    pub fn find(&self, scope: Scope, key: &str) -> Option<Memory> {
        let scope = self.effective(scope).ok()?;
        self.read_scope(scope).0.into_iter().find(|m| m.key == key)
    }

    /// Change one memory: `f` gets the current one and returns the new file
    /// text, or None to delete it. The change is approved, since it was
    /// made through Syl. An unapproved memory can't be changed.
    pub fn change(
        &self,
        scope: Scope,
        key: &str,
        f: impl FnOnce(Option<&Memory>) -> Result<Option<String>>,
    ) -> Result<Change> {
        let scope = self.effective(scope)?;
        let dir = self.prepare(scope)?;
        let _lock = lock(&dir.join(".lock"))?;
        let current = self.current(scope, &dir, key)?;
        if let Some(m) = current.as_ref().filter(|m| !m.approved) {
            bail!("the memory `{}` wasn't written by Syl here and the user hasn't approved it (/memory trust), so it can't be changed", m.key);
        }
        if current.is_none() && !is_safe_key(key) {
            bail!("invalid memory key '{key}'. Use letters, digits, '-', '_' or '.' (no '..', no leading '.')");
        }
        let after = f(current.as_ref())?;
        let before = current.map(|m| m.raw);
        if after.is_none() && before.is_none() {
            bail!("no memory named '{key}'");
        }
        if before != after {
            self.record(&dir, key, before.as_deref(), after.is_none())?;
            self.put(scope, &dir, key, after.as_deref())?;
        }
        Ok(Change { scope, key: key.to_string(), before, after })
    }

    /// Put the newest change back (in `scope` and for `key` only, if given). What it
    /// replaces goes to `.history/undone/`, so nothing is lost. Undoing
    /// again goes back one more change.
    pub fn undo(&self, scope: Option<Scope>, key: Option<&str>) -> Result<Change> {
        let scopes = match scope {
            Some(s) => vec![self.effective(s)?],
            None if self.user_dir.is_some() => vec![Scope::Project, Scope::User],
            None => vec![Scope::Project],
        };
        let newest = scopes
            .into_iter()
            .filter_map(|s| {
                let r = history(&self.dir(s)).into_iter().rfind(|r| key.is_none_or(|k| k == r.key))?;
                Some((r.ts, s))
            })
            .max();
        let Some((_, scope)) = newest else { bail!("there is no memory change to undo") };
        let dir = self.prepare(scope)?;
        let _lock = lock(&dir.join(".lock"))?;
        let record = history(&dir).into_iter().rfind(|r| key.is_none_or(|k| k == r.key)).context("there is no memory change to undo")?;
        let after = if record.op == "created" { None } else { Some(read_file(&record.path).map_err(anyhow::Error::msg)?.0) };
        // A cloned project can ship a history too: only contents Syl wrote
        // or the user approved come back.
        if let (Some(text), Scope::Project, false) = (&after, scope, self.is_home) {
            let known = self.ledger.as_ref().map(Ledger::approved).unwrap_or_default();
            if !known.get(&record.key).is_some_and(|h| h.contains(&hash(text))) {
                bail!("the earlier version of '{}' wasn't written by Syl here, so it isn't restored ({})", record.key, record.path.display());
            }
        }
        let before = self.current(scope, &dir, &record.key)?.map(|m| m.raw);
        if let Some(text) = &before {
            let undone = dir.join(".history/undone");
            std::fs::create_dir_all(&undone)?;
            if !self.dir_is_safe(scope, &undone) {
                bail!("{} leads outside the project", undone.display());
            }
            write_atomic(&undone.join(format!("{:013}-{}.md", now_ms(), record.key)), text)?;
        }
        self.put(scope, &dir, &record.key, after.as_deref())?;
        std::fs::remove_file(&record.path)?;
        Ok(Change { scope, key: record.key, before, after })
    }

    /// Create a scope's directories, refusing ones that lead elsewhere.
    fn prepare(&self, scope: Scope) -> Result<PathBuf> {
        let dir = self.dir(scope);
        let history = dir.join(".history");
        for d in [&dir, &history] {
            std::fs::create_dir_all(d).with_context(|| format!("could not create {}", d.display()))?;
            if !self.dir_is_safe(scope, d) {
                bail!("{} leads outside the project through a symbolic link", d.display());
            }
        }
        Ok(dir)
    }

    /// The memory now, re-read under the lock. A file that is there but
    /// can't be read is an error, so it's never replaced unseen.
    fn current(&self, scope: Scope, dir: &Path, key: &str) -> Result<Option<Memory>> {
        if let Some(m) = self.read_scope(scope).0.into_iter().find(|m| m.key == key) {
            return Ok(Some(m));
        }
        if is_safe_key(key) && std::fs::symlink_metadata(dir.join(format!("{key}.md"))).is_ok() {
            bail!("the memory file for '{key}' can't be read");
        }
        Ok(None)
    }

    fn put(&self, scope: Scope, dir: &Path, key: &str, text: Option<&str>) -> Result<()> {
        let path = dir.join(format!("{key}.md"));
        match text {
            Some(text) => {
                // Approved first: a crash in between leaves an approval
                // nothing uses, not a memory that is held back.
                if scope == Scope::Project {
                    self.approve_hashes(&[(key.to_string(), hash(text))])?;
                }
                write_atomic(&path, text).with_context(|| format!("could not write {}", path.display()))
            }
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
        }
    }

    /// Keep the version about to be replaced, and drop the oldest records.
    fn record(&self, dir: &Path, key: &str, before: Option<&str>, deleting: bool) -> Result<()> {
        let records = history(dir);
        let op = match (before, deleting) {
            (None, _) => "created",
            (_, true) => "deleted",
            _ => "changed",
        };
        // Always after the last one, so the order holds within a millisecond.
        let ts = now_ms().max(records.last().map_or(0, |r| r.ts + 1));
        write_atomic(&dir.join(format!(".history/{ts:013}-{op}-{key}.md")), before.unwrap_or(""))
            .context("could not keep the previous version")?;
        for old in records.iter().take((records.len() + 1).saturating_sub(MAX_HISTORY)) {
            let _ = std::fs::remove_file(&old.path);
        }
        Ok(())
    }
}

struct Record {
    ts: u64,
    op: String,
    key: String,
    path: PathBuf,
}

/// The changes made in a memory directory, oldest first. Records from the
/// future aren't ours: a clone could ship one to stand in front of every
/// real change.
fn history(dir: &Path) -> Vec<Record> {
    let latest = now_ms() + 24 * 3600 * 1000;
    let Ok(read) = std::fs::read_dir(dir.join(".history")) else { return Vec::new() };
    let mut out: Vec<Record> = read
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.strip_suffix(".md")?.to_string();
            let mut parts = name.splitn(3, '-');
            let ts = parts.next()?.parse().ok().filter(|t| *t <= latest)?;
            let op = parts.next().filter(|o| ["created", "changed", "deleted"].contains(o))?.to_string();
            let key = parts.next()?.to_string();
            Some(Record { ts, op, key, path: e.path() })
        })
        .collect();
    out.sort_by(|a, b| (a.ts, &a.key).cmp(&(b.ts, &b.key)));
    out
}

/// A regular file's text and the day it was last changed.
fn read_file(path: &Path) -> std::result::Result<(String, String), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file (links aren't followed)".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("larger than {} KB", MAX_FILE_BYTES / 1024));
    }
    let raw = crate::util::read_regular(path).map_err(|e| e.to_string())?;
    let ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    Ok((raw, format_utc(ms)[..10].to_string()))
}

/// Replace `path` in one step: readers see the old text or the new, and a
/// link at `path` is replaced rather than followed.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("no parent directory")?;
    let tmp = dir.join(format!(".tmp-{}", crate::session::new_session_id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Hold `path` locked until the result is dropped.
pub(crate) fn lock(path: &Path) -> Result<std::fs::File> {
    if std::fs::symlink_metadata(path).is_ok() && is_link(path) {
        bail!("{} is a symbolic link", path.display());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => bail!("another Syl is changing memories; try again"),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}
