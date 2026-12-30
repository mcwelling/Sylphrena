//! The `memory_*` tools.
use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use super::entry::{clean_description, Note, KINDS};
use super::prompt::{self, full, index, missing_paths, PIN_TOKENS};
use super::store::{hash, id_of, Memory, MemoryStore, Scope};
use super::{age, today};
use crate::api::compaction::estimate_text_tokens;

/// Characters a memory's text may have.
pub const MAX_BODY: usize = 6_000;
pub const MAX_DESCRIPTION: usize = 200;
/// Memories a scope may hold.
pub const MAX_MEMORIES: usize = 500;
const MAX_PATHS: usize = 20;
/// Characters of a memory `memory_read` returns (a hand-made file can be
/// larger than a memory Syl would write).
const MAX_READ: usize = 24_000;

/// What the memory tools need from the session.
pub struct MemoryCall<'a> {
    pub store: &'a MemoryStore,
    /// Versions this conversation has read: id → hash.
    pub seen: &'a Mutex<HashMap<String, String>>,
    pub session_id: &'a str,
    /// The tool that brought outside content into the session, if any.
    pub outside: Option<&'a str>,
}

/// Run a memory tool. Returns `(output, is_error)`.
pub fn run(name: &str, input: &Value, ctx: &MemoryCall<'_>) -> (String, bool) {
    let result = match name {
        "memory_read" => read(input, ctx),
        "memory_write" => write(input, ctx),
        "memory_edit" => edit(input, ctx),
        "memory_delete" => delete(input, ctx),
        _ => Err(anyhow::anyhow!("unknown memory tool {name}")),
    };
    match result {
        Ok(text) => (text, false),
        Err(e) => (format!("[Tool error: {e:#}]"), true),
    }
}

fn text(input: &Value, k: &str) -> Option<String> {
    input[k].as_str().map(str::to_string)
}

fn key(input: &Value) -> Result<String> {
    text(input, "key").map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).context("this needs a 'key'")
}

/// The scope asked for, if one was. An unknown one is an error: guessing
/// could write to the wrong place.
fn scope(input: &Value) -> Result<Option<Scope>> {
    match input.get("scope") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v.as_str().and_then(Scope::parse);
            Ok(Some(s.with_context(|| format!("scope must be \"project\" or \"user\", not {v}"))?))
        }
    }
}

fn see(ctx: &MemoryCall<'_>, m: &Memory) {
    ctx.seen.lock().unwrap().insert(m.id(), m.hash.clone());
}

/// A memory with everything known about it.
pub fn describe(store: &MemoryStore, m: &Memory) -> String {
    let mut facts = vec![m.scope.name().to_string()];
    facts.extend(m.note.kind.clone());
    if m.note.pin {
        facts.push("pinned".into());
    }
    let when = age(&m.updated, &today()).map(|a| format!(" ({a})")).unwrap_or_default();
    facts.push(format!("updated {}{when}", m.updated));
    if let Some(s) = &m.note.source {
        facts.push(format!("from {s}"));
    }
    let mut out = format!("{} [{}]\n{}\n", m.key, facts.join(" · "), m.note.description);
    if !m.note.paths.is_empty() {
        out.push_str(&format!("files: {}\n", m.note.paths.join(", ")));
    }
    let gone = missing_paths(store, m);
    if !gone.is_empty() {
        out.push_str(&format!("WARNING: no longer there, so this may be out of date: {}\n", gone.join(", ")));
    }
    out.push('\n');
    out.push_str(&m.note.body);
    out
}

fn read(input: &Value, ctx: &MemoryCall<'_>) -> Result<String> {
    let wanted = scope(input)?;
    let approved = ctx.store.approved();
    let k = text(input, "key").unwrap_or_default().trim().to_string();
    if k.is_empty() {
        let list: Vec<&Memory> = approved.iter().filter(|m| wanted.is_none_or(|s| s == m.scope)).collect();
        if list.is_empty() {
            return Ok("No memories stored yet.".to_string());
        }
        let (mut out, left_out) = index(ctx.store, &list);
        if !left_out.is_empty() {
            out.push_str(&format!("Not listed, for want of room: {}\n", left_out.join(", ")));
        }
        return Ok(cut(&out));
    }
    // The project's first; the user's own of the same name is mentioned.
    let mut found: Vec<&Memory> = approved.iter().filter(|m| m.key == k && wanted.is_none_or(|s| s == m.scope)).collect();
    found.sort_by_key(|m| std::cmp::Reverse(m.scope));
    let Some(m) = found.first() else {
        if ctx.store.held_back().iter().any(|m| m.key == k) {
            bail!("'{k}' came with this project and the user hasn't approved it, so it can't be read as a memory (they can with /memory trust)");
        }
        return Ok(format!("No memory found for '{k}'."));
    };
    see(ctx, m);
    let mut out = cut(&describe(ctx.store, m));
    if found.len() > 1 {
        out.push_str(&format!("\n\n[There is also a user memory named '{k}': read it with scope \"user\".]"));
    }
    Ok(out)
}

fn cut(s: &str) -> String {
    match s.char_indices().nth(MAX_READ) {
        Some((i, _)) => format!("{}\n[... cut: {} characters in all]", &s[..i], s.chars().count()),
        None => s.to_string(),
    }
}

/// Take the optional header fields of a write or edit.
fn apply_fields(note: &mut Note, input: &Value) -> Result<()> {
    if let Some(d) = text(input, "description") {
        let d = clean_description(&d);
        let n = d.chars().count();
        if n > MAX_DESCRIPTION {
            bail!("the description is {n} characters; keep it to {MAX_DESCRIPTION} and put the detail in the content");
        }
        if !d.is_empty() {
            note.description = d;
        }
    }
    if let Some(k) = text(input, "type") {
        if !KINDS.contains(&k.as_str()) {
            bail!("type must be one of {}", KINDS.join(", "));
        }
        note.kind = Some(k);
    }
    if let Some(p) = input["pin"].as_bool() {
        note.pin = p;
    }
    if let Some(paths) = input["paths"].as_array() {
        if paths.len() > MAX_PATHS {
            bail!("at most {MAX_PATHS} paths");
        }
        note.paths = paths
            .iter()
            .map(|p| {
                let p = crate::permissions::normalize_path(p.as_str().unwrap_or(""));
                if p.starts_with('/') || p.starts_with("..") || p.contains([',', '\n', '[', ']']) || p.len() > 300 {
                    bail!("'{p}' isn't a path in the workspace");
                }
                Ok(p)
            })
            .collect::<Result<_>>()?;
    }
    Ok(())
}

/// The new file text, or why it can't be kept.
fn finish(mut note: Note, old: Option<&Memory>, scope: Scope, ctx: &MemoryCall<'_>) -> Result<Option<String>> {
    let len = note.body.chars().count();
    let was = old.map_or(0, |m| m.note.body.chars().count());
    // An oversized file made by hand may still be cut down in steps.
    if len > MAX_BODY && len >= was {
        bail!(
            "that is {len} characters; a memory holds at most {MAX_BODY}. Nothing was saved. Trim it by {}, or split it into one memory per fact",
            len - MAX_BODY
        );
    }
    if note.body.trim().is_empty() {
        bail!("the content is empty; use memory_delete to remove a memory");
    }
    if note.description.is_empty() {
        note.description = clean_description(&crate::commands::first_line(&note.body));
    }
    let others = ctx.store.approved();
    let others = others.iter().filter(|m| old.is_none_or(|o| o.id() != m.id()));
    if old.is_none() && others.clone().filter(|m| m.scope == scope).count() >= MAX_MEMORIES {
        bail!("there are already {MAX_MEMORIES} {} memories. Nothing was saved: delete or merge some first", scope.name());
    }
    let now = today();
    if let Some(o) = old {
        note.created = o.note.created.clone().or_else(|| Some(o.updated.clone()));
    } else {
        note.created = Some(now.clone());
    }
    note.updated = Some(now);
    note.source = Some(match ctx.outside {
        Some(t) => format!("session {} (approved by the user, after {t})", ctx.session_id),
        None => format!("session {}", ctx.session_id),
    });
    let raw = note.render();
    if note.pin {
        let mine = Memory {
            scope,
            key: String::new(),
            hash: hash(&raw),
            updated: String::new(),
            approved: true,
            note: note.clone(),
            raw: raw.clone(),
        };
        let pinned: u64 = others.filter(|m| m.note.pin).map(|m| estimate_text_tokens(&full(ctx.store, m))).sum();
        let own = estimate_text_tokens(&full(ctx.store, &mine));
        if pinned + own > PIN_TOKENS && !old.is_some_and(|o| o.note.pin && o.raw.len() >= raw.len()) {
            bail!(
                "pinned memories hold at most {PIN_TOKENS} tokens in all; others use {pinned} and this one needs {own}. \
                 Nothing was saved: shorten it, unpin another, or save it without pin"
            );
        }
    }
    Ok(Some(raw))
}

/// Remember the new version as read, and report the change as a diff.
fn report(verb: &str, change: super::Change, ctx: &MemoryCall<'_>) -> String {
    let id = id_of(change.scope, &change.key);
    let mut seen = ctx.seen.lock().unwrap();
    match change.hash() {
        Some(h) => seen.insert(id.clone(), h),
        None => seen.remove(&id),
    };
    if change.before == change.after {
        return format!("No change to {id}.");
    }
    format!("{verb} {id} (/memory undo puts it back).\n{}", change.diff())
}

fn write(input: &Value, ctx: &MemoryCall<'_>) -> Result<String> {
    let key = key(input)?;
    let scope = scope(input)?.unwrap_or(Scope::Project);
    let content = text(input, "content").context("memory_write needs 'content'")?;
    let mut existed = false;
    let change = ctx.store.change(scope, &key, |old| {
        if let Some(m) = old {
            existed = true;
            if ctx.seen.lock().unwrap().get(&m.id()) != Some(&m.hash) {
                // Shown now, so the next try can take it into account.
                see(ctx, m);
                bail!(
                    "'{key}' already exists and you haven't read its current version. Nothing was saved. Here it is; \
                     change it with memory_edit, or call memory_write again to replace all of it:\n\n{}",
                    cut(&describe(ctx.store, m))
                );
            }
        }
        let mut note = old.map(|m| m.note.clone()).unwrap_or_default();
        note.body = content.trim().to_string();
        if input["description"].is_null() {
            note.description = clean_description(&crate::commands::first_line(&note.body));
        }
        apply_fields(&mut note, input)?;
        finish(note, old, old.map_or(scope, |m| m.scope), ctx)
    })?;
    Ok(report(if existed { "Replaced" } else { "Remembered" }, change, ctx))
}

fn edit(input: &Value, ctx: &MemoryCall<'_>) -> Result<String> {
    let key = key(input)?;
    let scope = scope(input)?.unwrap_or(Scope::Project);
    let old_string = text(input, "old_string").unwrap_or_default();
    let new_string = text(input, "new_string");
    let change = ctx.store.change(scope, &key, |old| {
        let m = old.with_context(|| format!("no {} memory named '{key}'", scope.name()))?;
        let mut note = m.note.clone();
        match (old_string.as_str(), &new_string) {
            ("", None) => {}
            ("", Some(_)) => bail!("memory_edit needs the 'old_string' to replace"),
            (_, None) => bail!("memory_edit needs a 'new_string' (it may be empty)"),
            (o, Some(n)) => match note.body.matches(o).count() {
                0 => bail!("old_string isn't in '{key}'. Its text is:\n\n{}", cut(&note.body)),
                1 => note.body = note.body.replacen(o, n, 1).trim().to_string(),
                c => bail!("old_string occurs {c} times in '{key}'; include more of the text around it"),
            },
        }
        apply_fields(&mut note, input)?;
        if note == m.note {
            return Ok(Some(m.raw.clone()));
        }
        finish(note, old, m.scope, ctx)
    })?;
    Ok(report("Edited", change, ctx))
}

fn delete(input: &Value, ctx: &MemoryCall<'_>) -> Result<String> {
    let key = key(input)?;
    let scope = scope(input)?.unwrap_or(Scope::Project);
    let change = ctx.store.change(scope, &key, |old| {
        if old.is_none() {
            bail!("no {} memory named '{key}'", scope.name());
        }
        Ok(None)
    })?;
    Ok(report("Deleted", change, ctx))
}

/// Prompt text for tests and `/memory`: how the collection would load.
pub fn loads_as(store: &MemoryStore) -> String {
    let s = prompt::build(store);
    let whole = s.shown.len();
    let listed = s.versions.len() - whole;
    let what = if listed == 0 { "all in full".to_string() } else { format!("{whole} in full, {listed} as an index") };
    format!("about {} tokens in each conversation's prompt, {what}", estimate_text_tokens(&s.text))
}
