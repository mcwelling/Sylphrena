//! ChatGPT plan inference over stateless streaming Responses requests.
pub mod auth;
const API: &str = "https://api.openai.com/v1";
fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}

use super::{
    api::{
        client::{syl_tools, BlockDeltaEvent, CancelledError},
        models::DiscoveredModel,
        types::{ContentBlock as Block, MessageContent, StopReason, TurnResult, Usage},
    },
    model::{DeltaFn, ModelAdapter, ModelRequest, NoticeFn},
};
use anyhow::{ensure, Context, Result};
use eventsource_stream::Eventsource;
use futures_util::{future::BoxFuture, StreamExt};
use reqwest::{Client, Response};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub struct ChatGptAdapter {
    http: Client,
    catalog: Vec<String>,
}

impl ChatGptAdapter {
    pub fn new(timeout_ms: u64) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_millis(timeout_ms))
            .read_timeout(std::time::Duration::from_millis(timeout_ms))
            .build()?;
        Ok(Self {
            http,
            catalog: Vec::new(),
        })
    }

    async fn request(&self, body: Option<&Value>) -> Result<Response> {
        let mut token = auth::token(None).await?;
        for attempt in 0..2 {
            let request = match body {
                Some(data) => self.http.post(format!("{API}/responses")).json(data),
                None => self.http.get(format!("{API}/models")),
            };
            let response = request.bearer_auth(&token).send().await?;
            match response.status().as_u16() {
                200 => return Ok(response),
                401 if attempt == 0 => token = auth::token(Some(token)).await?,
                401 | 403 => anyhow::bail!(
                    "ChatGPT authorization failed. Run syl login chatgpt and check plan access."
                ),
                429 => anyhow::bail!(
                    "ChatGPT plan usage or rate limit reached. Check ChatGPT settings before retrying."
                ),
                _ => {
                    let status = response.status();
                    let data = response.json::<Value>().await.unwrap_or_default();
                    anyhow::bail!("ChatGPT {status}: {}", failure(&data["error"]))
                }
            }
        }
        unreachable!()
    }
    pub async fn models(&mut self) -> Result<Vec<DiscoveredModel>> {
        let catalog: Value = self.request(None).await?.json().await?;
        let models: Vec<_> = catalog["models"]
            .as_array()
            .context("Missing ChatGPT catalog")?
            .iter()
            .filter(|m| m["visibility"] == "list")
            .filter_map(|m| {
                let id = m["slug"].as_str()?;
                Some(DiscoveredModel {
                    id: id.to_string(),
                    display_name: m["display_name"].as_str().unwrap_or(id).to_string(),
                    max_input_tokens: m["context_window"].as_u64(),
                })
            })
            .collect();
        ensure!(!models.is_empty(), "No visible ChatGPT models");
        self.catalog = models.iter().map(|m| m.id.clone()).collect();
        Ok(models)
    }
}
fn failure(error: &Value) -> String {
    if error["code"] == "context_length_exceeded" {
        return "prompt is too long".into();
    }
    error["message"]
        .as_str()
        .unwrap_or("Request failed")
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect()
}
impl ModelAdapter for ChatGptAdapter {
    fn complete<'a>(
        &'a self,
        req: ModelRequest<'a>,
        cancel: CancellationToken,
        _: NoticeFn<'a>,
        delta: DeltaFn<'a>,
    ) -> BoxFuture<'a, Result<TurnResult>> {
        Box::pin(async move {
            let request = async {
                ensure!(
                    self.catalog.contains(&req.config.model),
                    "Model {} is unavailable on this ChatGPT plan",
                    req.config.model
                );
                let body = payload(req)?;
                let response = self.request(Some(&body)).await?;
                consume(response, &body, delta).await
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(CancelledError.into()),
                result = request => result,
            }
        })
    }
}

fn payload(req: ModelRequest<'_>) -> Result<Value> {
    let mut input = vec![];
    for msg in req.messages {
        let text = |s: &str| json!({"role":msg.role,"content":s});
        match &msg.content {
            MessageContent::Text(t) => input.push(text(t)),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        Block::Text { text: t, .. } => input.push(text(t)),
                        Block::Image { source } => {
                            let url = format!("data:{};base64,{}", source.media_type, source.data);
                            input.push(json!({"role":"user","content":[{"type":"input_image","image_url":url}]}));
                        }
                        Block::ToolUse {
                            id,
                            name,
                            input: args,
                        } => {
                            input.push(json!({
                                "type":"function_call", "namespace":"syl", "name":name,
                                "arguments":args.to_string(), "call_id":id
                            }));
                        }
                        Block::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => {
                            let output = if *is_error == Some(true) {
                                format!("Tool error: {content}")
                            } else {
                                content.clone()
                            };
                            input.push(json!({
                                "type":"function_call_output","call_id":tool_use_id,"output":output
                            }));
                        }
                        // Keep opaque reasoning intact in the tool chain. Syl discards it
                        // on resume and compaction just like signed Claude thinking.
                        Block::RedactedThinking { data } => {
                            if let Some(item) = data.strip_prefix("openai:") {
                                let item: Value = serde_json::from_str(item)?;
                                ensure!(item["type"] == "reasoning", "Invalid reasoning item");
                                input.push(item);
                            }
                        }
                        Block::Thinking { .. } => {}
                    }
                }
            }
        }
    }
    let config = req.config;
    let instructions = req
        .system
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut body = json!({
        "model": config.model, "input": input, "store": false, "stream": true,
        "include": ["reasoning.encrypted_content"], "instructions": instructions
    });
    if config.tools && !config.tool_choice_none {
        let tools: Vec<_> = syl_tools()
            .as_array()
            .into_iter()
            .flatten()
            .chain(config.extra_tools.iter())
            .filter(|t| t["name"].as_str().is_some_and(|n| config.tool_allowed(n)))
            .map(|t| {
                json!({
                    "type":"function", "name":t["name"], "description":t["description"],
                    "strict":false, "parameters":t["input_schema"]
                })
            })
            .collect();
        if !tools.is_empty() {
            body["tools"] = json!([{
                "type":"namespace","name":"syl","description":"Syl project tools","tools":tools
            }]);
        }
    }
    Ok(body)
}

async fn consume(response: Response, body: &Value, delta: DeltaFn<'_>) -> Result<TurnResult> {
    let mut events = response.bytes_stream().eventsource();
    while let Some(event) = events.next().await {
        let event = event?;
        if event.data.trim().is_empty() {
            continue;
        }
        if event.data.trim() == "[DONE]" {
            break;
        }
        let data: Value = serde_json::from_str(&event.data)?;
        let text = || data["delta"].as_str().unwrap_or_default().to_owned();
        match data["type"].as_str() {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                delta(BlockDeltaEvent::TextDelta { text: text() })
            }
            // Parallel calls can interleave. Use completed arguments keyed by call ID.
            Some("response.function_call_arguments.delta") => {}
            Some("response.reasoning_summary_text.delta") => {
                delta(BlockDeltaEvent::ThinkingDelta { text: text() })
            }
            Some("response.failed") => {
                anyhow::bail!("ChatGPT: {}", failure(&data["response"]["error"]))
            }
            Some("error") => anyhow::bail!(
                "ChatGPT: {}",
                failure(if data["error"].is_object() {
                    &data["error"]
                } else {
                    &data
                })
            ),
            Some("response.completed") => return finish(&data["response"], body, false),
            Some("response.incomplete") => return finish(&data["response"], body, true),
            _ => {}
        }
    }
    anyhow::bail!("ChatGPT stream closed before completion")
}
fn finish(response: &Value, body: &Value, incomplete: bool) -> Result<TurnResult> {
    let mut content = vec![];
    let mut calls = std::collections::HashSet::new();
    let mut refused = false;
    for item in response["output"]
        .as_array()
        .context("Missing ChatGPT output")?
    {
        match item["type"].as_str() {
            Some("reasoning") if item["encrypted_content"].is_string() => {
                content.push(Block::RedactedThinking {
                    data: format!("openai:{item}"),
                })
            }
            Some("reasoning") => {}
            Some("message") => {
                for part in item["content"]
                    .as_array()
                    .context("Missing message content")?
                {
                    let text = if part["type"] == "refusal" {
                        refused = true;
                        &part["refusal"]
                    } else {
                        &part["text"]
                    };
                    content.push(Block::Text {
                        text: text.as_str().context("Invalid message text")?.into(),
                        cache_control: None,
                    });
                }
            }
            Some("function_call") if incomplete => {}
            Some("function_call") => {
                ensure!(
                    item.get("status")
                        .is_none_or(|status| status == "completed"),
                    "ChatGPT returned an unfinished tool call"
                );
                let name = item["name"].as_str().context("Missing function name")?;
                let id = item["call_id"].as_str().context("Missing call id")?;
                ensure!(
                    item["namespace"] == "syl"
                        && body["tools"][0]["tools"]
                            .as_array()
                            .is_some_and(|tools| tools.iter().any(|t| t["name"] == name)),
                    "ChatGPT requested an unavailable tool"
                );
                ensure!(
                    !id.is_empty()
                        && id.len() <= 128
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                        && calls.insert(id),
                    "Invalid or duplicate call id"
                );
                let input: Value =
                    serde_json::from_str(item["arguments"].as_str().context("Missing arguments")?)?;
                ensure!(input.is_object(), "Expected tool arguments object");
                content.push(Block::ToolUse {
                    id: id.into(),
                    name: name.into(),
                    input,
                });
            }
            _ => anyhow::bail!("Unexpected ChatGPT output item"),
        }
    }
    let stop_reason = if incomplete {
        match response["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => StopReason::MaxTokens,
            Some("context_length_exceeded") => StopReason::ContextWindowExceeded,
            Some("content_filter") => StopReason::Other("refusal".into()),
            _ => anyhow::bail!("ChatGPT returned an incomplete response"),
        }
    } else if refused {
        StopReason::Other("refusal".into())
    } else if !calls.is_empty() {
        StopReason::ToolUse
    } else {
        ensure!(
            content.iter().any(|b| matches!(b, Block::Text { .. })),
            "ChatGPT returned no text or tool calls"
        );
        StopReason::EndTurn
    };
    let u = &response["usage"];
    let cached = u["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or_default();
    let usage = Usage {
        input_tokens: u["input_tokens"]
            .as_u64()
            .unwrap_or_default()
            .saturating_sub(cached),
        output_tokens: u["output_tokens"].as_u64().unwrap_or_default(),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
    };
    Ok(TurnResult {
        content,
        stop_reason,
        usage,
    })
}

#[cfg(test)]
mod tests;
