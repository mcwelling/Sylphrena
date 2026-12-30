//! Which project memories the user has approved, or Syl wrote itself.
//!
//! A project's `.syl/memory/` comes with the project, and its contents go
//! into the system prompt: a cloned repository could otherwise tell Syl
//! what "she remembers". So Syl keeps a record outside every project, in
//! `~/.syl/memory-approved.json`, of the exact contents (by hash) of each
//! memory it wrote or the user approved, and loads nothing else.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

/// Versions remembered per memory: enough for `/memory undo` to go back.
const MAX_HASHES: usize = 100;

/// Project directory → memory key → approved content hashes, oldest first.
type Approved = BTreeMap<String, BTreeMap<String, Vec<String>>>;

#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
    project: String,
}

impl Ledger {
    pub fn new(user_dir: &Path, project_dir: &Path) -> Self {
        let project = project_dir.canonicalize().unwrap_or_else(|_| project_dir.to_path_buf());
        Ledger { path: user_dir.join("memory-approved.json"), project: project.to_string_lossy().into_owned() }
    }

    /// This project's approved hashes, by key. An unreadable record approves
    /// nothing.
    pub fn approved(&self) -> BTreeMap<String, Vec<String>> {
        load(&self.path).ok().and_then(|mut a| a.remove(&self.project)).unwrap_or_default()
    }

    /// Drop this project's approvals (a scratch copy that is going away).
    pub fn forget(&self) -> anyhow::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let dir = self.path.parent().context("no directory for the approval record")?;
        let _lock = super::store::lock(&dir.join("memory-approved.lock"))?;
        let mut all = load(&self.path)?;
        if all.remove(&self.project).is_some() {
            super::store::write_atomic(&self.path, &serde_json::to_string_pretty(&all)?)?;
        }
        Ok(())
    }

    /// Record `(key, hash)` pairs as approved.
    pub fn approve(&self, entries: &[(String, String)]) -> anyhow::Result<()> {
        let dir = self.path.parent().context("no directory for the approval record")?;
        std::fs::create_dir_all(dir)?;
        let _lock = super::store::lock(&dir.join("memory-approved.lock"))?;
        // A record that can't be read is an error here: writing over it
        // would drop every other project's approvals.
        let mut all = load(&self.path)?;
        let mine = all.entry(self.project.clone()).or_default();
        for (key, hash) in entries {
            let hashes = mine.entry(key.clone()).or_default();
            hashes.retain(|h| h != hash);
            hashes.push(hash.clone());
            let extra = hashes.len().saturating_sub(MAX_HASHES);
            hashes.drain(..extra);
        }
        super::store::write_atomic(&self.path, &serde_json::to_string_pretty(&all)?)
            .with_context(|| format!("could not write {}", self.path.display()))
    }
}

fn load(path: &Path) -> anyhow::Result<Approved> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t).with_context(|| format!("{} can't be read", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Approved::new()),
        Err(e) => Err(e).with_context(|| format!("{} can't be read", path.display())),
    }
}
