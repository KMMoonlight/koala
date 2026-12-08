use futures_util::StreamExt;
use koala_llm::{DeltaAggregator, LlmClient, Message};
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

async fn serve_once(response: &'static str) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut request = String::new();
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).await.unwrap();
        request.push_str(std::str::from_utf8(&bytes).unwrap());
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    if response.starts_with("event:") { "text/event-stream" } else { "application/json" },
                    response.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        request
    });
    (base_url, server)
}

#[tokio::test]
async fn compatible_discovery_uses_connection_headers_and_returns_distinct_usable_ids() {
    let (url, server) = serve_once(r#"{"data":[{"id":"remote-b"},{"id":"invalid id"},{"id":"remote-a"},{"id":"remote-b"},{}]}"#).await;
    let headers = HashMap::from([("X-Route".into(), "team-a".into())]);
    let client =
        LlmClient::with_provider("openai_compatible", &url, "example-key", "", &headers).unwrap();
    assert_eq!(
        client.list_model_names().await.unwrap(),
        ["remote-b", "remote-a"]
    );
    let request = server.await.unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /v1/models http/1.1"));
    assert!(request.contains("authorization: bearer example-key"));
    assert!(request.contains("x-route: team-a"));
}

#[tokio::test]
async fn discovery_preserves_model_specific_reasoning_levels_and_valid_defaults() {
    let response = r#"{"data":[
        {"id":"reasoner","effort":{"supported_levels":["low","high","max","high","bad id"],"default_level":"high"}},
        {"id":"other","supported_reasoning_levels":[{"effort":"medium"}],"default_reasoning_level":"unsupported"},
        {"id":"plain"}
    ]}"#;
    for provider in ["openai_compatible", "deepseek"] {
        let (url, server) = serve_once(response).await;
        let client = LlmClient::with_provider(provider, &url, "", "", &HashMap::new()).unwrap();
        let models = client.list_models().await.unwrap();
        let effort = models[0].effort.as_ref().unwrap();
        assert_eq!(models[0].id, "reasoner");
        assert_eq!(effort.levels, ["low", "high", "max"]);
        assert_eq!(effort.default.as_deref(), Some("high"));
        let other = models[1].effort.as_ref().unwrap();
        assert_eq!(other.levels, ["medium"]);
        assert!(other.default.is_none());
        assert!(models[2].effort.is_none());
        assert!(server.await.unwrap().starts_with("GET /v1/models HTTP/1.1"));
    }
}

#[tokio::test]
async fn compatible_discovery_reports_unusable_lists_and_supports_keyless_endpoints() {
    for response in [r#"{"data":[]}"#, r#"{"data":[{"id":"bad id"}]}"#, "invalid"] {
        let (url, server) = serve_once(response).await;
        let client = LlmClient::new(url, "", "manual", &HashMap::new());
        assert!(client.list_model_names().await.is_err());
        assert!(
            !server
                .await
                .unwrap()
                .to_ascii_lowercase()
                .contains("authorization:")
        );
    }
}

#[tokio::test]
async fn anthropic_login_uses_native_messages_api_with_the_saved_key() {
    let response = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-new","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let (url, server) = serve_once(response).await;
    let client = LlmClient::with_provider(
        "anthropic",
        &url,
        "secret-from-login",
        "claude-new",
        &HashMap::new(),
    )
    .unwrap();

    let mut per_request = Message::user("question with runtime data");
    per_request.has_runtime_context = true;
    let answer = client
        .chat(
            &[
                Message::system("Stable prefix"),
                Message::user("hi"),
                Message::assistant("earlier reply"),
                per_request,
            ],
            None,
        )
        .await
        .unwrap();
    let request = server.await.unwrap();
    assert_eq!(answer.content.as_deref(), Some("hello"));
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(payload["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(payload["system"][0]["text"], "Stable prefix");
    let history = &payload["messages"][1]["content"][0];
    assert_eq!(history["text"], "earlier reply");
    assert_eq!(history["cache_control"]["type"], "ephemeral");
    assert!(!payload["messages"][2].to_string().contains("cache_control"));
    assert!(request.starts_with("POST /v1/messages HTTP/1.1"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-api-key: secret-from-login")
    );
}

#[tokio::test]
async fn model_picker_reads_new_ids_from_the_active_provider() {
    let response = r#"{"data":[{"id":"claude-brand-new","type":"model"}],"has_more":false}"#;
    let (url, server) = serve_once(response).await;
    let client = LlmClient::with_provider(
        "anthropic",
        &url,
        "secret-from-login",
        "claude-brand-new",
        &HashMap::new(),
    )
    .unwrap();

    let names = client.list_model_names().await.unwrap();
    let request = server.await.unwrap();
    assert_eq!(names, vec!["claude-brand-new"]);
    assert!(request.starts_with("GET /v1/models HTTP/1.1"));
}

#[tokio::test]
async fn anthropic_streamed_tool_call_has_one_complete_argument_object() {
    const SSE: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-new\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":4,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"lookup\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"ci\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"ty\\\":\\\"Paris\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    let (url, server) = serve_once(SSE).await;
    let client =
        LlmClient::with_provider("anthropic", &url, "secret", "claude-new", &HashMap::new())
            .unwrap();
    let mut stream = client
        .chat_stream(&[Message::user("look up Paris")], None)
        .await
        .unwrap();
    let mut aggregate = DeltaAggregator::default();
    while let Some(delta) = stream.next().await {
        aggregate.push(&delta.unwrap());
    }
    let message = aggregate.into_message();
    let calls = message.tool_calls.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.name, "lookup");
    assert_eq!(calls[0].function.arguments, "{\"city\":\"Paris\"}");
    assert!(
        server
            .await
            .unwrap()
            .starts_with("POST /v1/messages HTTP/1.1")
    );
}
