use super::*;
use crate::{
    api::{
        client::SystemBlock,
        types::{ImageSource, Message},
    },
    config::{build_config, parse_cli_args, AppConfig},
};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

fn request(config: &AppConfig, messages: &[Message]) -> Value {
    payload(ModelRequest {
        config,
        messages,
        system: &[SystemBlock::text("Syl")],
    })
    .unwrap()
}
fn call() -> Value {
    json!({"type":"function_call","namespace":"syl","name":"read_file","arguments":"{\"path\":\"a\"}","call_id":"call_1"})
}
#[test]
fn selection_and_tool_filtering() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "model='claude-haiku-4-5'").unwrap();
    let cli = parse_cli_args(&["--provider", "chatgpt", "-p", "hi"]);
    let mut cfg = build_config(&cli, dir.path());
    assert_eq!(cfg.provider, "chatgpt");
    assert!(cfg.api_key.is_empty());
    assert!(!parse_cli_args(&["--provider", "bogus"]).errors.is_empty());
    cfg.extra_tools = std::sync::Arc::new(vec![
        json!({"name":"mcp__test","input_schema":{"type":"object"},"description":"extra"}),
    ]);
    let body = request(&cfg, &[Message::user_text("hi")]);
    assert_eq!(body["instructions"], "Syl");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert!(body.get("max_output_tokens").is_none());
    let tools = body["tools"][0]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "mcp__test"));
    assert!(!tools.iter().any(|t| t["name"] == "fetch"));
    cfg.tool_choice_none = true;
    assert!(request(&cfg, &[]).get("tools").is_none());
    cfg.tool_choice_none = false;
    cfg.tools = false;
    assert!(request(&cfg, &[]).get("tools").is_none());
}
#[test]
fn stateless_tool_history_preserves_reasoning_and_images() {
    let cfg = AppConfig::default();
    let reasoning = json!({"type":"reasoning","encrypted_content":"opaque","summary":[]});
    let out=finish(&json!({"output":[reasoning,call()],"usage":{"input_tokens":22,"input_tokens_details":{"cached_tokens":15},"output_tokens":8}}),&request(&cfg,&[]),false).unwrap();
    assert_eq!(out.stop_reason, StopReason::ToolUse);
    assert_eq!(
        (
            out.usage.input_tokens,
            out.usage.cache_read_tokens,
            out.usage.output_tokens
        ),
        (7, 15, 8)
    );
    let history = vec![
        Message::assistant_blocks(out.content),
        Message {
            role: "user".into(),
            content: MessageContent::Blocks(vec![
                Block::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "hello".into(),
                    is_error: None,
                },
                Block::Image {
                    source: ImageSource::base64("image/png", "YQ=="),
                },
            ]),
        },
    ];
    let input = &request(&cfg, &history)["input"];
    assert_eq!(input[0], reasoning);
    assert_eq!(input[1], call());
    assert_eq!(
        input[2],
        json!({"type":"function_call_output","call_id":"call_1","output":"hello"})
    );
    assert_eq!(
        input[3]["content"][0]["image_url"],
        "data:image/png;base64,YQ=="
    );
}
#[test]
fn invalid_or_incomplete_calls_never_execute() {
    let body = request(&AppConfig::default(), &[]);
    assert!(finish(&json!({"output":[call(),call()]}), &body, false).is_err());
    assert!(finish(&json!({"output":[call()]}), &json!({}), false).is_err());
    let out = finish(
        &json!({"output":[call()],"incomplete_details":{"reason":"max_output_tokens"}}),
        &body,
        true,
    )
    .unwrap();
    assert_eq!(out.stop_reason, StopReason::MaxTokens);
    assert!(out.tool_uses().is_empty());
}
#[tokio::test]
async fn stream_requires_completion_and_emits_deltas() {
    let server = MockServer::start().await;
    let events = [
        json!({"type":"response.output_text.delta","delta":"Hi"}),
        json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"Hi"}]}]}}),
    ];
    for n in [1, 2] {
        let data = events[..n]
            .iter()
            .map(|e| format!("data: {e}\n\n"))
            .collect::<String>();
        let mock = Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(data, "text/event-stream"))
            .mount_as_scoped(&server)
            .await;
        let text = std::sync::Mutex::new(String::new());
        let turn = consume(
            reqwest::get(server.uri()).await.unwrap(),
            &json!({}),
            &|event| {
                if let BlockDeltaEvent::TextDelta { text: s } = event {
                    text.lock().unwrap().push_str(&s)
                }
            },
        )
        .await;
        assert_eq!(text.into_inner().unwrap(), "Hi");
        assert_eq!(turn.is_ok(), n == 2);
        drop(mock);
    }
}

#[test]
fn unfinished_items_and_unknown_incomplete_reasons_fail_closed() {
    let body = request(&AppConfig::default(), &[]);
    let mut item = call();
    item["status"] = json!("in_progress");
    assert!(finish(&json!({"output":[item]}), &body, false).is_err());
    assert!(finish(&json!({"output":[]}), &body, true).is_err());
    let filtered = json!({"output":[],"incomplete_details":{"reason":"content_filter"}});
    assert_eq!(
        finish(&filtered, &body, true).unwrap().stop_reason,
        StopReason::Other("refusal".into())
    );
}
