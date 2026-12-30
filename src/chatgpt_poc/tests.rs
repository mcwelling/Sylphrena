use super::*;
use wiremock::{
    matchers::{body_partial_json, header, method, path},
    Mock, MockServer, ResponseTemplate,
};

fn call() -> Value {
    json!({"type":"function_call","namespace":"syl","name":"sandbox_pwd","call_id":"call_1","arguments":"{}"})
}
#[test]
fn rejects_unexpected_calls() {
    let mut bad = call();
    bad["arguments"] = json!("{\"command\":\"ls\"}");
    assert!(validate_call(&[bad]).is_err());
    assert!(validate_call(&[call(), call()]).is_err());
    assert!(validate_call(&[]).is_err());
}
fn sse(events: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        events
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>(),
        "text/event-stream",
    )
}
#[tokio::test]
async fn truncated_response_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(vec![
            json!({"type":"response.output_text.delta","delta":"partial"}),
        ]))
        .mount(&server)
        .await;
    let mut text = String::new();
    let result = Session {
        http: &Client::new(),
        token: "fixture",
        api: &server.uri(),
    }
    .stream(json!({}), &mut |s| {
        text.push_str(s);
        Ok(())
    })
    .await;
    assert!(result.is_err());
    assert_eq!(text, "partial");
}
#[tokio::test]
#[ignore = "requires running Podman"]
async fn real_sandbox_mock_subscription() {
    let sandbox = Sandbox::start().unwrap();
    let server = MockServer::start().await;
    Mock::given(path("/models"))
        .and(header("authorization", "Bearer fixture"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"visibility":"list","slug":"test"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/responses"))
        .and(body_partial_json(
            json!({"model":"test","store":false,"stream":true,"tool_choice":"required"}),
        ))
        .respond_with(sse(vec![
            json!({"type":"response.completed","response":{"output":[call()]}}),
        ]))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/responses"))
        .and(body_partial_json(json!({"tool_choice":"none"})))
        .respond_with(sse(vec![
            json!({"type":"response.output_text.delta","delta":"Directory "}),
            json!({"type":"response.output_text.delta","delta":"/workspace"}),
            json!({"type":"response.completed","response":{"output":[]}}),
        ]))
        .expect(1)
        .mount(&server)
        .await;
    let mut chunks = vec![];
    Session {
        http: &Client::new(),
        token: "fixture",
        api: &server.uri(),
    }
    .demo(&sandbox, |s| {
        chunks.push(s.to_owned());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(chunks, ["Directory ", "/workspace"]);
    let body: Value = server
        .received_requests()
        .await
        .unwrap()
        .last()
        .unwrap()
        .body_json()
        .unwrap();
    assert_eq!(body["input"][1], call());
    assert_eq!(
        body["input"][2],
        json!({"type":"function_call_output","call_id":"call_1","output":"/workspace"})
    );
}
