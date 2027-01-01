use super::model_request;
use crate::provider::request::{
    build_and_trace_openai_http_request, build_openai_http_request, trace_openai_request_metadata,
};
use crate::{OpenAiProtocol, OpenAiProvider, OpenAiProviderConfig, OpenAiServiceTier};
use merry_core::SessionId;
use merry_llm::{GenerationConfig, ModelContent, ModelMessage, ModelMessageRole, ModelName};
use merry_llm::{ModelProvider, ModelRequest, ModelStreamContext};
use std::{
    fmt,
    sync::{Arc, Mutex},
};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    metadata::{LevelFilter, Metadata},
    span::{Attributes, Id, Record},
};

#[derive(Debug, Clone)]
struct CapturedTraceFields(Arc<Mutex<Vec<String>>>);

impl CapturedTraceFields {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    fn joined(&self) -> String {
        self.0
            .lock()
            .expect("trace buffer should not be poisoned")
            .join(" ")
    }
}

struct CapturingSubscriber {
    fields: CapturedTraceFields,
}

impl CapturingSubscriber {
    fn new(fields: CapturedTraceFields) -> Self {
        Self { fields }
    }
}

impl Subscriber for CapturingSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::DEBUG
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let metadata = span.metadata();
        self.fields
            .0
            .lock()
            .expect("trace buffer should not be poisoned")
            .push(format!("span={:?}", metadata.name()));
        let mut visitor = TraceFieldVisitor::default();
        span.record(&mut visitor);
        self.fields
            .0
            .lock()
            .expect("trace buffer should not be poisoned")
            .extend(visitor.fields);
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, values: &Record<'_>) {
        let mut visitor = TraceFieldVisitor::default();
        values.record(&mut visitor);
        self.fields
            .0
            .lock()
            .expect("trace buffer should not be poisoned")
            .extend(visitor.fields);
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = TraceFieldVisitor::default();
        event.record(&mut visitor);
        self.fields
            .0
            .lock()
            .expect("trace buffer should not be poisoned")
            .extend(visitor.fields);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[derive(Default)]
struct TraceFieldVisitor {
    fields: Vec<String>,
}

impl Visit for TraceFieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.fields.push(format!("{}={value:?}", field.name()));
    }
}

fn capture_trace_fields<F>(operation: F) -> String
where
    F: FnOnce(),
{
    let fields = CapturedTraceFields::new();
    let subscriber = CapturingSubscriber::new(fields.clone());
    tracing::subscriber::with_default(subscriber, operation);
    fields.joined()
}

fn capture_stream_model_span_fields(config: OpenAiProviderConfig, request: ModelRequest) -> String {
    capture_trace_fields(|| {
        let provider = crate::provider::OpenAiProvider::new(config).expect("valid provider");
        let stream = provider.stream_model(request, ModelStreamContext::default());
        drop(stream);
    })
}

fn trace_rendered_request_fields(config: &OpenAiProviderConfig, request: &ModelRequest) -> String {
    capture_trace_fields(|| {
        let context = ModelStreamContext::default();
        let span = tracing::debug_span!(
            "test.provider.request",
            endpoint_path = tracing::field::Empty
        );
        let http_request = build_and_trace_openai_http_request(
            config,
            "sk-render-secret",
            request,
            &context,
            &span,
        )
        .expect("request should build and trace");
        drop(http_request);
    })
}

#[test]
fn builds_responses_http_request_without_network() {
    let config = OpenAiProviderConfig::new("sk-test")
        .expect("valid config")
        .with_base_url("https://api.example.test/v1/")
        .expect("valid base url")
        .with_organization("org-test")
        .expect("valid organization")
        .with_project("proj-test")
        .expect("valid project");

    let context = ModelStreamContext::default();
    let request = build_openai_http_request(&config, "sk-test", &model_request(), &context)
        .expect("request should build");

    assert_eq!(
        request.endpoint.as_str(),
        "https://api.example.test/v1/responses"
    );
    assert_eq!(request.header("Authorization"), Some("Bearer sk-test"));
    assert_eq!(request.header("Accept"), Some("text/event-stream"));
    assert_eq!(
        request.header("User-Agent"),
        Some(concat!("merry/", env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(request.header("OpenAI-Organization"), Some("org-test"));
    assert_eq!(request.header("OpenAI-Project"), Some("proj-test"));
    assert_eq!(request.header("OpenAI-Service-Tier"), None);
    let body = request.body_json();
    assert_eq!(body["model"], "debug-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["parallel_tool_calls"], false);
}

#[test]
fn builds_responses_http_request_with_prompt_cache_key_from_stream_context() {
    let config = OpenAiProviderConfig::new("sk-test").expect("valid config");
    let context = ModelStreamContext::default()
        .with_prompt_cache_key(SessionId::new("cache-session").expect("valid session id"));

    let request = build_openai_http_request(&config, "sk-test", &model_request(), &context)
        .expect("request should build");

    assert_eq!(request.body_json()["prompt_cache_key"], "cache-session");
}

#[test]
fn builds_chat_completions_http_request_without_responses_state() {
    let config = OpenAiProviderConfig::new("sk-test")
        .expect("valid config")
        .with_base_url("https://api.example.test/v1")
        .expect("valid base url")
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .expect("chat completions allowed");
    let request = build_openai_http_request(
        &config,
        "sk-test",
        &model_request(),
        &ModelStreamContext::default(),
    )
    .expect("request should build");

    assert_eq!(
        request.endpoint.as_str(),
        "https://api.example.test/v1/chat/completions"
    );
    let body = request.body_json();
    assert_eq!(body["model"], "debug-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert!(body.get("store").is_none());
    assert!(body.get("prompt_cache_key").is_none());
}

#[test]
fn responses_http_request_sets_tier_header_chat_omits_and_trait_switches_tier() {
    let (req, ctx) = (model_request(), ModelStreamContext::default());
    let base = || OpenAiProviderConfig::new("sk-test").unwrap();
    let r = base()
        .with_service_tier(Some(OpenAiServiceTier::Ultrafast))
        .unwrap();
    let rh = build_openai_http_request(&r, "sk-test", &req, &ctx).unwrap();
    assert_eq!(rh.body_json()["service_tier"], "ultrafast");
    assert_eq!(rh.header("OpenAI-Service-Tier"), Some("ultrafast"));

    let c = base()
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .unwrap();
    let c = c.with_service_tier(Some(OpenAiServiceTier::Fast)).unwrap();
    let ch = build_openai_http_request(&c, "sk-test", &req, &ctx).unwrap();
    assert_eq!(ch.body_json()["service_tier"], "fast");
    assert_eq!(ch.header("OpenAI-Service-Tier"), None);

    let p = OpenAiProvider::new(base()).unwrap();
    assert_eq!(p.tier_spec(), Some(OpenAiProtocol::Responses.tier_spec()));
    assert_eq!(p.active_tier(), None);
    let fast = p.with_tier(Some("fast")).unwrap();
    assert_eq!(fast.active_tier(), Some("fast"));
    assert_eq!(fast.with_tier(None).unwrap().active_tier(), None);
    let err = p.with_tier(Some("standard")).err().unwrap();
    assert_eq!(err.kind(), merry_llm::ProviderErrorKind::InvalidRequest);
}

#[test]
fn provider_trace_metadata_does_not_include_api_key_or_prompt_text() {
    let config = OpenAiProviderConfig::new("sk-secret-trace-key")
        .expect("valid config")
        .with_provider_name("openai-test")
        .expect("valid provider name");
    let request = ModelRequest::new(
        ModelName::new("trace-model").expect("valid model name"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("do not log this prompt text").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::new(Some(128), false).expect("valid generation config"),
    )
    .expect("valid request");

    let fields = capture_trace_fields(|| {
        trace_openai_request_metadata(&config, &request, "/v1/responses");
    });

    assert!(fields.contains("event=\"runtime.provider.request\""));
    assert!(fields.contains("provider_name=\"openai-test\""));
    assert!(fields.contains("model=\"trace-model\""));
    assert!(fields.contains("message_count=1"));
    assert!(fields.contains("tool_count=0"));
    assert!(fields.contains("continuation_count=0"));
    assert!(fields.contains("max_output_tokens=128"));
    assert!(fields.contains("allow_parallel_tool_calls=false"));
    assert!(fields.contains("endpoint_path=\"/v1/responses\""));
    assert!(!fields.contains("sk-secret-trace-key"));
    assert!(!fields.contains("do not log this prompt text"));
}

#[test]
fn provider_render_path_traces_request_metadata_without_api_key_or_prompt_text() {
    let config = OpenAiProviderConfig::new("sk-render-secret")
        .expect("valid config")
        .with_provider_name("openai-render-test")
        .expect("valid provider name")
        .with_base_url("https://api.example.test/v1")
        .expect("valid base url");
    let request = ModelRequest::new(
        ModelName::new("render-model").expect("valid model name"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("render prompt must not be logged").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::new(Some(32), false).expect("valid generation config"),
    )
    .expect("valid request");

    let fields = trace_rendered_request_fields(&config, &request);

    assert!(fields.contains("event=\"runtime.provider.request\""));
    assert!(fields.contains("provider_name=\"openai-render-test\""));
    assert!(fields.contains("model=\"render-model\""));
    assert!(fields.contains("message_count=1"));
    assert!(fields.contains("tool_count=0"));
    assert!(fields.contains("continuation_count=0"));
    assert!(fields.contains("max_output_tokens=32"));
    assert!(fields.contains("allow_parallel_tool_calls=false"));
    assert!(fields.contains("endpoint_path=\"/v1/responses\""));
    assert!(!fields.contains("sk-render-secret"));
    assert!(!fields.contains("render prompt must not be logged"));
}

#[test]
fn provider_stream_span_uses_runtime_request_metadata_fields_without_prompt_text() {
    let config = OpenAiProviderConfig::new("sk-span-secret")
        .expect("valid config")
        .with_provider_name("openai-span-test")
        .expect("valid provider name");
    let request = ModelRequest::new(
        ModelName::new("span-model").expect("valid model name"),
        vec![
            ModelMessage::new(
                ModelMessageRole::User,
                ModelContent::text("span prompt must not be logged").expect("valid content"),
            )
            .expect("valid message"),
        ],
        Vec::new(),
        GenerationConfig::new(Some(64), false).expect("valid generation config"),
    )
    .expect("valid request");

    let fields = capture_stream_model_span_fields(config, request);

    assert!(fields.contains("span=\"runtime.provider.stream\""));
    assert!(fields.contains("event=\"runtime.provider.stream\""));
    assert!(fields.contains("provider_name=\"openai-span-test\""));
    assert!(fields.contains("model=\"span-model\""));
    assert!(fields.contains("message_count=1"));
    assert!(fields.contains("tool_count=0"));
    assert!(fields.contains("continuation_count=0"));
    assert!(fields.contains("max_output_tokens="));
    assert!(fields.contains("allow_parallel_tool_calls=false"));
    assert!(!fields.contains("openai.stream_model"));
    assert!(!fields.contains("sk-span-secret"));
    assert!(!fields.contains("span prompt must not be logged"));
}

#[test]
fn chat_completions_reasoning_replay_defaults_by_protocol_and_host() {
    use merry_llm::ReasoningInputReplay;

    let deepseek_proto_first = OpenAiProviderConfig::new("sk-deepseek")
        .expect("valid config")
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .expect("valid protocol")
        .with_base_url("https://api.deepseek.com/v1")
        .expect("valid base url");
    assert!(
        deepseek_proto_first
            .capabilities()
            .replays_reasoning_input()
    );
    assert_eq!(
        deepseek_proto_first.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::PlainText
    );

    let deepseek_url_first = OpenAiProviderConfig::new("sk-deepseek")
        .expect("valid config")
        .with_base_url("https://api.deepseek.com/v1")
        .expect("valid base url")
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .expect("valid protocol");
    assert_eq!(
        deepseek_url_first.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::PlainText
    );

    let official_chat = OpenAiProviderConfig::new("sk-openai")
        .expect("valid config")
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .expect("valid protocol");
    assert!(!official_chat.capabilities().replays_reasoning_input());
    assert_eq!(
        official_chat.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::None
    );

    let official_responses = OpenAiProviderConfig::new("sk-openai").expect("valid config");
    assert!(official_responses.capabilities().replays_reasoning_input());
    assert_eq!(
        official_responses.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::ReplayBlocksOnly
    );

    let responses = OpenAiProviderConfig::new("sk-deepseek")
        .expect("valid config")
        .with_base_url("https://api.deepseek.com/v1")
        .expect("valid base url")
        .with_protocol(OpenAiProtocol::Responses)
        .expect("valid protocol");
    assert_eq!(
        responses.capabilities().reasoning_input_replay(),
        ReasoningInputReplay::ReplayBlocksOnly
    );

    let request = ModelRequest::new_with_input_and_stable_prefix(
        ModelName::new("deepseek-reasoner").expect("valid model"),
        vec![
            merry_llm::ModelInputItem::Reasoning(
                merry_llm::ModelReasoning::new("think first").expect("valid reasoning"),
            ),
            merry_llm::ModelInputItem::Message(
                ModelMessage::new(
                    ModelMessageRole::Assistant,
                    ModelContent::text("done").expect("valid content"),
                )
                .expect("valid message"),
            ),
        ],
        Vec::new(),
        GenerationConfig::default(),
        0,
    )
    .expect("valid request");
    let context = ModelStreamContext::default();

    let deepseek_http =
        build_openai_http_request(&deepseek_url_first, "sk-deepseek", &request, &context)
            .expect("renders");
    assert_eq!(
        deepseek_http.body_json()["messages"][0]["reasoning_content"],
        "think first"
    );

    let official_http = build_openai_http_request(&official_chat, "sk-openai", &request, &context)
        .expect("renders");
    assert!(
        official_http.body_json()["messages"][0]
            .get("reasoning_content")
            .is_none()
    );

    let blocks_only_chat = official_chat.clone().with_capabilities(
        official_chat
            .capabilities()
            .clone()
            .with_reasoning_input_replay(ReasoningInputReplay::ReplayBlocksOnly),
    );
    let blocks_only_http =
        build_openai_http_request(&blocks_only_chat, "sk-openai", &request, &context)
            .expect("renders");
    assert!(
        blocks_only_http.body_json()["messages"][0]
            .get("reasoning_content")
            .is_none()
    );
}

#[test]
fn openai_custom_headers_and_extra_body_merge_and_replace() {
    use merry_llm::{
        ModelResponseFormat, ModelStructuredOutputFormat, ProviderExtraBody, ProviderHeaders,
        ReasoningEffort,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    let headers = ProviderHeaders::new([
        ("x-opencode-session", "${session_id}"),
        ("User-Agent", "custom-agent/2.0"),
        ("Authorization", "Bearer gateway-override"),
    ])
    .unwrap();
    let extra_body = ProviderExtraBody::new(BTreeMap::from([
        ("store".into(), json!(true)),
        ("parallel_tool_calls".into(), json!(false)),
        ("text".into(), json!({ "verbosity": "low" })),
        ("reasoning".into(), json!({ "summary": "detailed" })),
    ]))
    .unwrap();
    let config = OpenAiProviderConfig::new("sk-orig")
        .unwrap()
        .with_headers(headers)
        .unwrap()
        .with_extra_body(extra_body)
        .unwrap();
    assert!(!format!("{config:?}").contains("gateway-override"));

    let format = ModelStructuredOutputFormat::new(
        "review",
        schemars::Schema::try_from(json!({ "type": "object" })).unwrap(),
    )
    .unwrap();
    let request = ModelRequest::new_with_input_and_stable_prefix_and_response_format(
        ModelName::new("gpt-5").unwrap(),
        vec![merry_llm::ModelInputItem::Message(
            ModelMessage::new(ModelMessageRole::User, ModelContent::text("hi").unwrap()).unwrap(),
        )],
        Vec::new(),
        GenerationConfig::new(Some(512), true)
            .unwrap()
            .with_reasoning_effort(Some(ReasoningEffort::new("high").unwrap())),
        0,
        Some(ModelResponseFormat::StructuredOutput(format)),
    )
    .unwrap();

    let ctx = ModelStreamContext::default().with_session_id(SessionId::new("sess-42").unwrap());
    let rendered = build_openai_http_request(&config, "sk-orig", &request, &ctx).unwrap();
    assert_eq!(rendered.header("x-opencode-session"), Some("sess-42"));
    assert_eq!(rendered.header("User-Agent"), Some("custom-agent/2.0"));
    assert_eq!(
        rendered.header("Authorization"),
        Some("Bearer gateway-override")
    );
    assert_eq!(
        rendered
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("user-agent"))
            .count(),
        1
    );
    let body = rendered.body_json();
    assert_eq!(body["store"], json!(true));
    assert_eq!(body["parallel_tool_calls"], json!(false));
    assert_eq!(body["text"]["verbosity"], json!("low"));
    assert_eq!(body["text"]["format"]["name"], json!("review"));
    assert_eq!(body["reasoning"]["effort"], json!("high"));
    assert_eq!(body["reasoning"]["summary"], json!("detailed"));

    let chat_cfg = config
        .with_protocol(OpenAiProtocol::ChatCompletions)
        .unwrap();
    let chat = build_openai_http_request(
        &chat_cfg,
        "sk-orig",
        &model_request(),
        &ModelStreamContext::default(),
    )
    .unwrap();
    assert_eq!(chat.header("x-opencode-session"), None);
    assert_eq!(chat.body_json()["parallel_tool_calls"], json!(false));
}
