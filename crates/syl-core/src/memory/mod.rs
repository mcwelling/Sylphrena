//! Persistent memory: notes that outlive a session.
//!
//! One fact per markdown file, in the project's `.syl/memory/` or, for
//! every project, `~/.syl/memory/` (see [`entry`] for the format and
//! [`store`] for how files are changed and undone). A small collection goes
//! into the system prompt whole; a larger one as pinned notes plus one line
//! for each of the others, which `memory_read` opens (see [`prompt`]).
pub mod entry;
pub mod ledger;
pub mod prompt;
pub mod stats;
pub mod store;
pub mod tools;

pub use store::{Change, Memory, MemoryStore, Scope};

/// Tools that change memories.
pub const WRITES: &[&str] = &["memory_write", "memory_edit", "memory_delete"];

/// Every tool that is turned off with memory.
pub const TOOLS: &[&str] = &["memory_read", "memory_write", "memory_edit", "memory_delete", "session_search"];

/// Why a call must be put to the user, whatever the permission rules say
/// (a rule could come with a cloned project). `outside` names the tool that
/// brought web or MCP content into the session, if one has. In the home
/// directory (`is_home`) the project's memories are the user's own.
pub fn must_ask(tool: &str, input: &serde_json::Value, outside: Option<&str>, is_home: bool) -> Option<String> {
    if !WRITES.contains(&tool) {
        return None;
    }
    if is_home || input["scope"].as_str() == Some("user") {
        return Some("This changes your own memories, which every project sees.".to_string());
    }
    outside.map(|t| {
        format!("This session has read outside content ({t}), which could be steering what Syl remembers.")
    })
}

/// How long ago a `YYYY-MM-DD` date was, in words.
pub fn age(date: &str, today: &str) -> Option<String> {
    let days = days(today)? - days(date)?;
    Some(match days {
        ..=0 => "today".to_string(),
        1 => "yesterday".to_string(),
        2..=59 => format!("{days} days ago"),
        60..=729 => format!("{} months ago", days / 30),
        _ => format!("{} years ago", days * 4 / 1461),
    })
}

/// Days since a fixed point, for a `YYYY-MM-DD` date.
fn days(date: &str) -> Option<i64> {
    let mut parts = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(0..=9999).contains(&y) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    Some(365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * ((m + 9) % 12) + 2) / 5 + d)
}

/// Today, as `YYYY-MM-DD` in UTC.
pub fn today() -> String {
    crate::session::format_utc(crate::session::now_ms())[..10].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_cross_months_and_leap_days() {
        assert_eq!(age("2026-12-30", "2026-12-30").as_deref(), Some("today"));
        assert_eq!(age("2026-12-31", "2027-01-01").as_deref(), Some("yesterday"));
        assert_eq!(age("2028-02-28", "2028-03-01").as_deref(), Some("2 days ago"));
        assert_eq!(age("2026-01-01", "2026-12-30").as_deref(), Some("12 months ago"));
        assert_eq!(age("2020-01-01", "2026-12-30").as_deref(), Some("6 years ago"));
        assert_eq!(age("someday", "2026-12-30"), None);
    }

    #[test]
    fn user_memories_and_outside_content_ask() {
        let project = serde_json::json!({"key": "a"});
        let user = serde_json::json!({"key": "a", "scope": "user"});
        assert_eq!(must_ask("memory_write", &project, None, false), None);
        assert!(must_ask("memory_write", &project, None, true).is_some(), "in the home directory they are the user's");
        assert!(must_ask("memory_delete", &user, None, false).is_some());
        assert!(must_ask("memory_edit", &project, Some("dispatch_agent"), false).unwrap().contains("dispatch_agent"));
        assert_eq!(must_ask("memory_read", &user, Some("fetch"), false), None);
    }
}
