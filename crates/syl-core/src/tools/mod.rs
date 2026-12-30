pub mod bash;
pub mod dispatch;
pub mod env;
pub mod fs;
pub mod image;
pub mod workflow;

use std::path::Path;

use syl_container::Container;
use tokio_util::sync::CancellationToken;

use crate::config::AppConfig;
use crate::model::ModelAdapter;
use crate::util::SpillDir;

/// What a tool call needs from the session.
pub struct ToolContext<'a> {
    pub config: &'a AppConfig,
    pub model: &'a dyn ModelAdapter,
    pub container: &'a Container,
    pub memory: crate::memory::tools::MemoryCall<'a>,
    /// Session logs, for `session_search`.
    pub sessions_dir: Option<&'a Path>,
    /// `~/.syl`.
    pub user_dir: Option<&'a Path>,
    /// Some of this session has been compacted away, so searching it helps.
    pub compacted: bool,
    pub workflow_dir: &'a Path,
    /// Where `run_bash` saves output too long to show in full.
    pub spill: Option<&'a SpillDir>,
    /// The project on the host (for skills).
    pub project_dir: &'a Path,
    /// MCP servers' tools.
    pub mcp: Option<&'a crate::mcp::McpHub>,
}

/// The `skill` tool's definition, offered when there are skills.
pub fn skill_tool() -> serde_json::Value {
    serde_json::json!({
        "name": "skill",
        "description": "Load a skill's instructions by name (skills are listed in the system prompt under SKILLS). Do this before a task a skill covers, then follow it.",
        "input_schema": {
            "type": "object",
            "properties": {"name": {"type": "string", "description": "The skill's name."}},
            "required": ["name"]
        }
    })
}

/// Tools that only read: a run of these in one turn is executed
/// concurrently. Everything else runs one at a time, in order.
pub fn is_read_only(name: &str) -> bool {
    matches!(name, "read_file" | "grep" | "glob" | "ls" | "memory_read" | "session_search" | "env_show")
}

/// Run one tool call. Returns `(output, is_error)`.
pub async fn execute(
    name: &str,
    call_id: &str,
    input: &serde_json::Value,
    ctx: &ToolContext<'_>,
    cancel: CancellationToken,
) -> (String, bool) {
    let str_field = |key: &str| input[key].as_str().unwrap_or("").to_string();
    match name {
        "run_bash" => bash::run_bash(input, ctx.config, ctx.container, ctx.spill, call_id, cancel).await,
        "memory_read" | "memory_write" | "memory_edit" | "memory_delete" => crate::memory::tools::run(name, input, &ctx.memory),
        "session_search" => {
            let (input, project) = (input.clone(), ctx.project_dir.to_path_buf());
            let (sessions, user) = (ctx.sessions_dir.map(Path::to_path_buf), ctx.user_dir.map(Path::to_path_buf));
            let skip = (!ctx.compacted).then(|| ctx.memory.session_id.to_string());
            // Indexing many new logs can take a while: off the async runtime.
            tokio::task::spawn_blocking(move || {
                crate::session_search::run(&input, sessions.as_deref(), &project, user.as_deref(), skip.as_deref())
            })
            .await
            .unwrap_or_else(|e| (format!("[Tool error: {e}]"), true))
        }
        "workflow_write" => (
            workflow::workflow_write(ctx.workflow_dir, &str_field("name"), &str_field("content")),
            false,
        ),
        "workflow_delete" => (workflow::workflow_delete(ctx.workflow_dir, &str_field("name")), false),
        "read_file" => fs::read_file(input, ctx.config, ctx.container, &cancel).await,
        "edit_file" => fs::edit_file(input, ctx.config, ctx.container, &cancel).await,
        "write_file" => fs::write_file(input, ctx.config, ctx.container, &cancel).await,
        "grep" => fs::grep(input, ctx.config, ctx.container, &cancel).await,
        "glob" => fs::glob(input, ctx.config, ctx.container, &cancel).await,
        "ls" => fs::ls(input, ctx.config, ctx.container, &cancel).await,
        "fetch" => dispatch::fetch(input, ctx.config, ctx.container, cancel).await,
        // They start subagents, which needs the agent loop (agent.rs).
        "task" | "dispatch_agent" => (format!("[Tool error: {name} can only run in the agent loop]"), true),
        "show_image" => image::show_image(input, ctx.container),
        "env_show" => env::env_show(ctx.container).await,
        "env_add" => env::env_add(input, ctx.container, &cancel).await,
        "env_check" => env::env_check(input, ctx.config, ctx.container, &cancel).await,
        "skill" => crate::commands::load_skill(ctx.project_dir, &str_field("name")),
        other => match ctx.mcp.filter(|m| m.has(other)) {
            Some(mcp) => {
                let (out, is_error) = mcp.call(other, input, &cancel).await;
                (crate::util::process_tool_output_spilled(&out, ctx.spill, call_id), is_error)
            }
            None => (format!("[Tool error: unknown tool `{other}`]"), true),
        },
    }
}
