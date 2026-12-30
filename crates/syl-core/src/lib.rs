//! Syl's agent core: the loop, tools, sessions, compaction and the model
//! client. It has no terminal dependency; clients drive it through
//! `agent::spawn`, `AgentCommand` and `AgentEvent`.
pub mod acp;
pub mod agents;
pub mod agent;
pub mod attachments;
pub mod checkpoint;
pub mod commands;
pub mod api;
pub mod config;
pub mod control;
pub mod hooks;
pub mod logging;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod permissions;
pub mod pricing;
pub mod session;
pub mod session_search;
pub mod shared;
pub mod system_prompt;
pub mod tools;
pub mod trust;
pub mod util;
pub mod workspace;

pub use agent::{AgentCommand, AgentEvent, AgentHandle, SessionStart, TurnEnd};
pub use syl_container as container;

pub mod chatgpt;
