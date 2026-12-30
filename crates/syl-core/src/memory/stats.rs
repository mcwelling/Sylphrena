//! How memory is used, read from the session logs: which memories get
//! opened, and which searches of past sessions find nothing.
use std::collections::BTreeMap;
use std::path::Path;

use crate::api::types::{ContentBlock, MessageContent};
use crate::session::{list_sessions, load_entries, EntryKind};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub sessions: usize,
    /// Times each memory was opened, by key.
    pub opened: BTreeMap<String, usize>,
    pub writes: usize,
    pub searches: usize,
    /// Searches that found nothing.
    pub misses: Vec<String>,
}

/// Count over every session in `sessions_dir`. A fork repeats its
/// original's entries, so each call is counted once.
pub fn gather(sessions_dir: &Path) -> Stats {
    let mut s = Stats::default();
    let mut counted = std::collections::HashSet::new();
    for summary in list_sessions(sessions_dir) {
        let Ok(entries) = load_entries(sessions_dir, &summary.id) else { continue };
        s.sessions += 1;
        let mut calls: BTreeMap<String, (String, serde_json::Value)> = BTreeMap::new();
        for e in &entries {
            if !counted.insert(e.id.clone()) {
                continue;
            }
            match &e.kind {
                EntryKind::Message { message } if message.role == "assistant" => {
                    let MessageContent::Blocks(blocks) = &message.content else { continue };
                    for b in blocks {
                        if let ContentBlock::ToolUse { id, name, input } = b {
                            if super::TOOLS.contains(&name.as_str()) {
                                calls.insert(id.clone(), (name.clone(), input.clone()));
                            }
                        }
                    }
                }
                EntryKind::ToolResult { tool_use_id, content, is_error } => {
                    let Some((name, input)) = calls.remove(tool_use_id) else { continue };
                    let arg = |k: &str| input[k].as_str().unwrap_or("").trim().to_string();
                    match name.as_str() {
                        _ if *is_error => {}
                        "memory_read" if !arg("key").is_empty() && !content.starts_with("No memory found") => {
                            *s.opened.entry(arg("key")).or_default() += 1;
                        }
                        "session_search" if !arg("query").is_empty() => {
                            s.searches += 1;
                            if content.starts_with(crate::session_search::NOTHING) {
                                s.misses.push(arg("query"));
                            }
                        }
                        n if super::WRITES.contains(&n) => s.writes += 1,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    s
}
