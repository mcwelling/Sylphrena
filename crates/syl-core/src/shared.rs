//! State shared between the agent loop and its clients.
//!
//! Every field uses `std::sync::Mutex` because no lock is held across an
//! `.await`: lock, read or modify, unlock.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::api::client::SystemBlock;
use crate::api::models::DiscoveredModel;
use crate::api::rate_limit::{ApiLimits, RateCall};
use crate::api::types::{Message, Usage};

pub struct SharedState {
    /// Conversation history (user and assistant turns).
    pub messages: Mutex<Vec<Message>>,

    /// Cumulative token counts for this session.
    pub session_tokens: Mutex<Usage>,

    /// Sliding window of API calls, for the optional `rate_limit` cap.
    pub recent_calls: Mutex<Vec<RateCall>>,

    /// Rate limits by model. The API limits each model separately, so a
    /// sub-agent's calls (`dispatch_agent` on Haiku, the reviewer) must not
    /// pace the main model's. The buckets are under the model's name; the
    /// estimate of what's cached also under `model␟conversation` for each
    /// conversation (see `client::estimate_key`).
    pub model_limits: Mutex<HashMap<String, ModelLimits>>,

    /// Model for the next turn. Initialised from `AppConfig::model` and
    /// changed with `AgentCommand::SetModel`.
    pub current_model: Mutex<String>,

    /// Models offered by `/model`. Starts as the static fallback list and is
    /// replaced by `api::models::fetch_models` at startup.
    pub available_models: Mutex<Vec<DiscoveredModel>>,

    /// System prompt frozen for the current conversation. Built when the
    /// conversation starts (no assistant turn yet) and then reused unchanged,
    /// because models with preserved thinking (Opus 5.5 and other 5.x
    /// models) reject or drop thinking blocks once `system` changes under
    /// them. Also keeps the prompt cache warm.
    pub system_prompt: Mutex<Option<Vec<SystemBlock>>>,

    /// Tool definitions sent besides the built-in ones, frozen with the
    /// system prompt (MCP tools, the `skill` tool).
    pub extra_tools: Mutex<std::sync::Arc<Vec<serde_json::Value>>>,

    /// Memories this conversation has read, and which version: id → hash.
    /// `memory_write` replaces only a version in here.
    pub memory_seen: Mutex<HashMap<String, String>>,

    /// `/memory off` clears it: the memory tools refuse, and conversations
    /// started from then on get no memories.
    pub memory_on: std::sync::atomic::AtomicBool,

    /// Whether this conversation was started with memory, which fixes the
    /// tools it is offered.
    pub memory_offered: std::sync::atomic::AtomicBool,

    /// What subagents have cost this session, priced at their own models
    /// (their tokens aren't in `session_tokens`).
    pub subagent_cost_usd: Mutex<f64>,
}

/// One model's rate limits, as its requests have seen them.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelLimits {
    /// From the last response's headers.
    pub api: Option<ApiLimits>,
    /// The last successful request: its whole input (uncached, cache reads
    /// and cache writes), when it was sent (ms since epoch, 0 for never)
    /// and how many messages it had. From these the next request's
    /// uncached input is estimated (see `client::input_need`).
    pub last_total: u64,
    pub last_ms: u64,
    pub last_count: usize,
    /// `client::prefix_fingerprint` of everything it sent.
    pub last_prefix: u64,
}

impl SharedState {
    /// `model`'s limits, as its last response left them.
    pub fn api_limits(&self, model: &str) -> Option<ApiLimits> {
        self.model_limits.lock().unwrap().get(model).and_then(|l| l.api)
    }

    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            messages: Mutex::new(Vec::new()),
            session_tokens: Mutex::new(Usage::default()),
            recent_calls: Mutex::new(Vec::new()),
            model_limits: Mutex::new(HashMap::new()),
            current_model: Mutex::new(String::new()),
            available_models: Mutex::new(crate::api::models::static_fallback()),
            system_prompt: Mutex::new(None),
            extra_tools: Mutex::new(Default::default()),
            memory_seen: Mutex::new(HashMap::new()),
            memory_on: std::sync::atomic::AtomicBool::new(true),
            memory_offered: std::sync::atomic::AtomicBool::new(true),
            subagent_cost_usd: Mutex::new(0.0),
        })
    }
}
