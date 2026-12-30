//! The Syl terminal client. The agent itself lives in `syl-core`; this crate
//! renders its events and turns keystrokes into commands.
pub mod slash;
pub mod tui;
pub mod headless;
pub mod memory_cmd;
pub mod memory_eval;
