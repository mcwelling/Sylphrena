//! Narrow subscription smoke test. No project prompts, tools or session state.
use syl_core::chatgpt::auth;
use anyhow::{ensure, Context, Result};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::{io::Write, time::Duration};
use syl_container::{Container, Engine};
use syl_core::{config::AppConfig, tools::bash::run_bash};

const API: &str = "https://api.openai.com/v1";
struct Sandbox(Container, #[allow(dead_code)] tempfile::TempDir);
impl Drop for Sandbox {
    fn drop(&mut self) {
        self.0.remove(false);
    }
}
impl Sandbox {
    fn start() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?;
        std::fs::create_dir(path.join(".syl"))?;
        let mut profile = syl_container::profile(&path);
        // Do not forward SSH or git identity to this disposable project.
        profile.mounts.clear();
        profile.after_start.clear();
        profile.legacy_name = None;
        let sandbox = Self(
            Container::new(&path, profile).with_engine(Engine::Podman),
            dir,
        );
        sandbox.0.start_or_resume(false, &|s| eprintln!("{s}"))?;
        Ok(sandbox)
    }
    async fn pwd(&self) -> Result<String> {
        let (out, failed) = run_bash(
            &json!({"command":"pwd"}),
            &AppConfig::default(),
            &self.0,
            None,
            "poc",
            Default::default(),
        )
        .await;
        ensure!(
            !failed && out.trim() == syl_container::WORKDIR,
            "Unexpected Podman working directory"
        );
        Ok(out.trim().to_owned())
    }
}

struct Session<'a> {
    http: &'a Client,
    token: &'a str,
    api: &'a str,
}
impl Session<'_> {
    async fn stream(
        &self,
        body: Value,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<Vec<Value>> {
        let response = self
            .http
            .post(format!("{}/responses", self.api))
            .bearer_auth(self.token)
            .json(&body)
            .send()
            .await?;
        ensure!(
            response.status() != 429,
            "ChatGPT usage or rate limit reached. Check plan usage before retrying."
        );
        if !response.status().is_success() {
            let status = response.status();
            let error = response.json::<Value>().await.unwrap_or_default();
            anyhow::bail!(
                "ChatGPT {status}: {}",
                error["error"]["message"]
                    .as_str()
                    .unwrap_or("Request rejected")
                    .escape_default()
            )
        }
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
            match data["type"].as_str() {
                Some("response.output_text.delta") => {
                    emit(data["delta"].as_str().context("Missing text delta")?)?
                }
                Some("response.completed") => {
                    return data["response"]["output"]
                        .as_array()
                        .cloned()
                        .context("Missing completed output")
                }
                Some("error" | "response.failed" | "response.incomplete") => {
                    anyhow::bail!(
                        "ChatGPT stream failed or incomplete ({}): {}",
                        data["type"],
                        data["response"]["error"]["message"]
                            .as_str()
                            .or_else(|| data["error"]["message"].as_str())
                            .unwrap_or("no details")
                            .escape_default()
                    )
                }
                _ => {}
            }
        }
        anyhow::bail!("Stream closed before response.completed")
    }

    async fn demo(
        &self,
        sandbox: &Sandbox,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let catalog: Value = self
            .http
            .get(format!("{}/models", self.api))
            .bearer_auth(self.token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let model = catalog["models"]
            .as_array()
            .context("No ChatGPT model catalog")?
            .iter()
            .filter(|m| m["visibility"] == "list")
            .find_map(|m| m["slug"].as_str())
            .context("No visible ChatGPT models")?;
        eprintln!("ChatGPT model: {}", model.escape_default());
        let mut input = vec![
            json!({"role":"user","content":"Call syl.sandbox_pwd exactly once. Then report the returned directory in one sentence."}),
        ];
        let mut body = json!({
            "model": model, "input": input, "stream": true, "store": false,
            "include": ["reasoning.encrypted_content"],
            "tools": [{
                "type": "namespace", "name": "syl", "description": "Syl Podman sandbox",
                "tools": [{
                    "type": "function", "name": "sandbox_pwd",
                    "description": "Get the current working directory in the sandbox.",
                    "strict": true,
                    "parameters": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}
                }]
            }],
            "tool_choice": "required", "parallel_tool_calls": false
        });
        let output = self.stream(body.clone(), &mut emit).await?;
        let id = validate_call(&output)?;
        eprintln!("[Syl] Running pwd in Podman");
        let result = sandbox.pwd().await?;
        eprintln!("[Syl] Podman returned {result}");
        input.extend(output);
        input.push(json!({"type":"function_call_output","call_id":id,"output":result}));
        body["input"] = json!(input);
        body["tool_choice"] = json!("none");
        let mut reply = String::new();
        let final_items = self
            .stream(body, &mut |text| {
                reply.push_str(text);
                emit(text)
            })
            .await?;
        ensure!(
            !final_items
                .iter()
                .any(|item| item["type"] == "function_call")
                && reply.contains(&result),
            "Stream did not confirm the sandbox directory"
        );
        Ok(())
    }
}

fn validate_call(output: &[Value]) -> Result<String> {
    let mut calls = output.iter().filter(|item| item["type"] == "function_call");
    let call = calls.next().context("Model returned no function call")?;
    ensure!(
        calls.next().is_none() && call["namespace"] == "syl" && call["name"] == "sandbox_pwd",
        "Expected exactly one syl.sandbox_pwd call"
    );
    let args: Value =
        serde_json::from_str(call["arguments"].as_str().context("Missing arguments")?)?;
    ensure!(args == json!({}), "sandbox_pwd accepts no arguments");
    Ok(call["call_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("Missing call ID")?
        .to_owned())
}

pub async fn run() -> Result<()> {
    tokio::select! {
        result=run_inner()=>result,
        _=tokio::signal::ctrl_c()=>anyhow::bail!("Interrupted"),
    }
}
async fn run_inner() -> Result<()> {
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()?;
    let token = auth::login(&http,false).await?;
    let sandbox = tokio::task::spawn_blocking(Sandbox::start).await??;
    Session {
        http: &http,
        token: &token,
        api: API,
    }
    .demo(&sandbox, |s| {
        print!("{}", s.replace(|c: char| c.is_control() && c != '\n', ""));
        std::io::stdout().flush()?;
        Ok(())
    })
    .await?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests;
