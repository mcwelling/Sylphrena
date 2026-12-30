//! One memory: a markdown file with an optional header.
//!
//! ```markdown
//! ---
//! description: Container tests need the Podman VM running; start it first
//! type: project
//! created: 2026-12-30
//! updated: 2026-12-30
//! source: session 20261230-101500-0193a4
//! paths: [crates/syl-container/tests]
//! pin: true
//! ---
//! The failure looks like a timeout, not a connection error.
//! ```
//!
//! A file without a header is all body, and its first line describes it.
use crate::commands::{field, first_line, front_matter};
use crate::session::one_line;

/// The kinds a memory may have (others are kept, but not offered).
pub const KINDS: &[&str] = &["user", "feedback", "project", "reference"];

const FIELDS: &[&str] = &["description", "type", "created", "updated", "source", "paths", "pin"];

/// What a memory file holds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Note {
    pub description: String,
    pub kind: Option<String>,
    /// `YYYY-MM-DD`.
    pub created: Option<String>,
    pub updated: Option<String>,
    pub source: Option<String>,
    /// Workspace paths the memory is about.
    pub paths: Vec<String>,
    /// Kept in full in every prompt.
    pub pin: bool,
    /// Header fields Syl doesn't know, kept as they are.
    pub extra: Vec<(String, String)>,
    pub body: String,
}

impl Note {
    pub fn parse(text: &str) -> Note {
        let (fields, body) = front_matter(text);
        // Text that merely starts with a `---` rule isn't a header.
        if !fields.iter().any(|(k, _)| FIELDS.contains(&k.as_str())) {
            return Note { description: first_line(text), body: text.trim().to_string(), ..Default::default() };
        }
        let get = |k: &str| field(&fields, k).map(|v| one_line(&v, 300));
        let paths = field(&fields, "paths")
            .map(|p| {
                p.trim_matches(['[', ']'])
                    .split(',')
                    .map(|s| s.trim().trim_matches(['"', '\'']).to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Note {
            description: get("description").unwrap_or_else(|| first_line(&body)),
            kind: get("type"),
            created: get("created"),
            updated: get("updated"),
            source: get("source"),
            paths,
            pin: field(&fields, "pin").is_some_and(|v| v.eq_ignore_ascii_case("true")),
            extra: fields.iter().filter(|(k, _)| !FIELDS.contains(&k.as_str())).cloned().collect(),
            body: body.trim().to_string(),
        }
    }

    /// The file's text.
    pub fn render(&self) -> String {
        let mut out = String::from("---\n");
        let mut put = |k: &str, v: &str| out.push_str(&format!("{k}: {v}\n"));
        put("description", &self.description);
        for (k, v) in [("type", &self.kind), ("created", &self.created), ("updated", &self.updated), ("source", &self.source)] {
            if let Some(v) = v {
                put(k, v);
            }
        }
        if !self.paths.is_empty() {
            put("paths", &format!("[{}]", self.paths.join(", ")));
        }
        if self.pin {
            put("pin", "true");
        }
        for (k, v) in &self.extra {
            put(k, &one_line(v, 1000));
        }
        out.push_str("---\n");
        out.push_str(self.body.trim());
        out.push('\n');
        out
    }
}

/// A description that survives a round trip through the header: one line,
/// with nothing at either end the parser would take for YAML.
pub fn clean_description(text: &str) -> String {
    let mut s = one_line(text, usize::MAX).trim_start_matches(['>', '|', '"', '\'', ' ']).to_string();
    if s.ends_with(['"', '\'']) {
        s.push('.');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_survives_a_round_trip() {
        let n = Note {
            description: clean_description("Use \"pnpm\", never \"npm\""),
            kind: Some("project".into()),
            created: Some("2026-12-30".into()),
            updated: Some("2026-12-31".into()),
            source: Some("session x".into()),
            paths: vec!["a/b.rs".into(), "c".into()],
            pin: true,
            extra: vec![("owner".into(), "me".into())],
            body: "---\nLine: one\n---\nTwo".into(),
        };
        assert_eq!(Note::parse(&n.render()), n);
    }

    #[test]
    fn a_file_without_a_header_is_all_body() {
        let n = Note::parse("# Use pnpm\n\nNot npm.\n");
        assert_eq!((n.description.as_str(), n.body.as_str()), ("Use pnpm", "# Use pnpm\n\nNot npm."));
        let ruled = "---\nTitle: something\n---\nrest";
        assert_eq!(Note::parse(ruled).body, ruled, "not a header Syl knows: nothing is dropped");
        assert!(!Note::parse(ruled).pin);
    }
}
