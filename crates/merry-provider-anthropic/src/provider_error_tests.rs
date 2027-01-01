use crate::{AnthropicProvider, AnthropicProviderConfig, parse::AnthropicStreamParser};
use merry_llm::{
    GenerationConfig, ModelContent, ModelError, ModelMessage, ModelMessageRole, ModelName,
    ModelProvider, ModelRequest, ModelStreamContext, ProviderErrorKind,
};
use std::time::Instant;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn http_error_kind(status: &'static str, body: &'static [u8]) -> ProviderErrorKind {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut req = Vec::new();
        let mut buf = [0_u8; 1024];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut buf).await.expect("read");
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.expect("headers");
        socket.write_all(body).await.expect("body");
    });

    let provider = AnthropicProvider::new(
        AnthropicProviderConfig::new("sk-ant-test")
            .expect("config")
            .with_base_url(&format!("http://{address}"))
            .expect("base url"),
    )
    .expect("provider");
    let request = ModelRequest::new(
        ModelName::new("claude-test").expect("model"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("hello").expect("text"),
            )
            .expect("msg"),
        ],
        vec![],
        GenerationConfig::default(),
    )
    .expect("req");
    let err = provider
        .stream_model(request, ModelStreamContext::default())
        .await
        .err()
        .expect("must fail");
    server.await.expect("server");
    err.kind()
}

#[tokio::test]
async fn anthropic_classify_context_length_exceeded() {
    for (body, expected) in [
        (
            br#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#.as_slice(),
            ProviderErrorKind::ContextLengthExceeded,
        ),
        (
            br#"{"error":{"type":"invalid_request_error","message":"input contains too many tokens for model"}}"#,
            ProviderErrorKind::ContextLengthExceeded,
        ),
        (
            br#"{"error":{"type":"invalid_request_error","message":"messages.0.content: missing text"}}"#,
            ProviderErrorKind::InvalidRequest,
        ),
    ] {
        assert_eq!(
            http_error_kind("400 Bad Request", body).await,
            expected,
            "body={}",
            String::from_utf8_lossy(body)
        );
    }

    for (line, expected) in [
        (
            r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 > 200000"}}"#,
            ProviderErrorKind::ContextLengthExceeded,
        ),
        (
            r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"too many tokens in request"}}"#,
            ProviderErrorKind::ContextLengthExceeded,
        ),
        (
            r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"bad field"}}"#,
            ProviderErrorKind::InvalidRequest,
        ),
    ] {
        let mut parser = AnthropicStreamParser::new();
        let err: ModelError = parser
            .parse_sse_line_at(line, Instant::now())
            .expect_err("stream error must fail")
            .into();
        assert_eq!(err.kind(), expected, "line={line}");
    }
}
