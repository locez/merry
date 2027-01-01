use crate::{GeminiProviderConfig, GeminiProviderError as Err, e_api, e_proto, e_req, gemini_url};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::{
    MediaKind, MimeType, ToolCallResultStatus, ToolName, media::validate_remote_http_url,
};
use merry_llm::{
    FinishDetail, FinishReason, ModelContentPart, ModelEvent, ModelInputItem as Item, ModelMedia,
    ModelMediaSource as Src, ModelMessageRole as Role, ModelOutput, ModelOutputProgress,
    ModelRequest, ModelResponse, ModelResponseFormat as Fmt, ModelToolCall, ModelToolCallId,
    ModelToolResultContent, OutputProgressTracker, ProviderErrorKind as Kind, ReasoningReplayBlock,
    StreamOutputKind as SK, ToolArguments, ToolChoice, Usage, provider_support as ps,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Instant,
};

const BRIDGE: &str = "Continue from the session context above.";
const DROP_KEYS: &str = "$schema $id $comment $defs definitions $vocabulary $ref \
    additionalProperties default examples title exclusiveMinimum exclusiveMaximum \
    propertyNames patternProperties";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireReq<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Value>,
    contents: Vec<Content<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<Value>,
}
#[derive(Serialize)]
struct Content<'a> {
    role: &'static str,
    parts: Vec<Part<'a>>,
}
#[derive(Serialize)]
#[serde(untagged)]
enum Part<'a> {
    Inline {
        #[serde(rename = "inlineData")]
        inline_data: Inline<'a>,
    },
    Resp {
        #[serde(rename = "functionResponse")]
        resp: FnResp<'a>,
    },
    Raw(Value),
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inline<'a> {
    mime_type: &'a str,
    data: String,
}
#[derive(Serialize)]
struct FnResp<'a> {
    id: &'a str,
    name: &'a str,
    response: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parts: Vec<Part<'a>>,
}

pub(crate) fn render_gemini_request(
    cfg: &GeminiProviderConfig,
    req: &ModelRequest,
    sigs: &Mutex<ThoughtSignatureCache>,
) -> Result<(Vec<u8>, bool), Err> {
    let lead = req.leading_system_item_count();
    let stable = req.stable_prefix_item_count().min(lead);
    let mut sys = Vec::new();
    for sl in [&req.input()[..stable], &req.input()[stable..lead]] {
        let ts: Vec<_> = sl
            .iter()
            .filter_map(|i| match i {
                Item::Message(m) => Some(m.content().as_text()),
                _ => None,
            })
            .collect();
        if !ts.is_empty() {
            sys.push(json!({ "text": ts.join("\n\n") }));
        }
    }
    let mut has_files = false;
    let contents = render_contents(cfg.base_url(), &req.input()[lead..], sigs, &mut has_files)?;
    if contents.is_empty() {
        return Err(e_req("Gemini request has no messages"));
    }
    let mut decls = Vec::with_capacity(req.tools().len());
    for t in req.tools() {
        let mut root = serde_json::to_value(t.input_schema().as_schema()).map_err(e_req)?;
        let defs = root.get("$defs").or_else(|| root.get("definitions"));
        let defs = defs.and_then(Value::as_object).cloned().unwrap_or_default();
        clean_node(&mut root, &defs, 0);
        let mut d = json!({ "name": t.name().as_str(), "description": t.description() });
        if root.as_object().is_some_and(|o| !o.is_empty()) {
            d["parameters"] = root;
        }
        decls.push(d);
    }
    let no_tools = !decls.is_empty() && req.generation().tool_choice() == ToolChoice::None;
    let wire = WireReq {
        system_instruction: (!sys.is_empty()).then(|| json!({ "parts": sys })),
        contents,
        tools: (!decls.is_empty()).then(|| json!([{ "functionDeclarations": decls }])),
        tool_config: no_tools.then(|| json!({ "functionCallingConfig": { "mode": "NONE" } })),
        generation_config: render_gen_cfg(cfg, req)?,
    };
    let body = if cfg.extra_body().is_empty() {
        serde_json::to_vec(&wire)
    } else {
        let mut v = serde_json::to_value(&wire).map_err(e_req)?;
        cfg.extra_body().apply_to(&mut v);
        serde_json::to_vec(&v)
    }
    .map_err(|e| e_req(format!("encode Gemini request: {e}")))?;
    Ok((body, has_files))
}

fn render_contents<'a>(
    base: &str,
    input: &'a [Item],
    sigs: &Mutex<ThoughtSignatureCache>,
    has_files: &mut bool,
) -> Result<Vec<Content<'a>>, Err> {
    let (mut names, mut replay_sigs, mut out) =
        (HashMap::new(), HashMap::new(), Vec::<Content<'a>>::new());
    for item in input {
        let (role, parts) = match item {
            Item::Reasoning(r) => {
                for b in r.replay_blocks() {
                    if let ReasoningReplayBlock::ToolCallSignature { call_id, signature } = b {
                        replay_sigs.insert(call_id.as_str(), signature.as_str());
                    }
                }
                continue;
            }
            Item::Message(m) => {
                let role = if matches!(m.role(), Role::Assistant) {
                    "model"
                } else {
                    "user"
                };
                let src = m.content().parts();
                let mut ps = Vec::with_capacity(src.len());
                for (i, p) in src.iter().enumerate() {
                    if let ModelContentPart::Media { media } = p
                        && role == "user"
                    {
                        let tag = media_label_tag(media);
                        let prev = i.checked_sub(1).and_then(|j| src.get(j));
                        if !matches!(prev, Some(ModelContentPart::Text { text }) if text == &tag) {
                            ps.push(Part::Raw(json!({ "text": tag })));
                        }
                    }
                    ps.push(match p {
                        ModelContentPart::Text { text } => Part::Raw(json!({ "text": text })),
                        ModelContentPart::Media { media } => render_media(base, media, has_files)?,
                    });
                }
                (role, ps)
            }
            Item::ToolCall(c) => {
                let (id, name) = (c.id().as_str(), c.name().as_str());
                names.insert(id, name);
                let args = c.arguments().as_object();
                let mut p = json!({ "functionCall": { "id": id, "name": name, "args": args } });
                if let Some(sig) = replay_sigs.get(id) {
                    p["thoughtSignature"] = (*sig).into();
                } else if let Some(sig) = sigs.lock().ok().and_then(|s| s.get(id)) {
                    p["thoughtSignature"] = sig.into();
                }
                ("model", vec![Part::Raw(p)])
            }
            Item::ToolResult(r) => {
                let id = r.call_id().as_str();
                let miss = || e_req(format!("unknown call_id {id}"));
                let name = *names.get(id).ok_or_else(miss)?;
                let response = match (r.status(), r.content()) {
                    (ToolCallResultStatus::Failed, c) => json!({ "error": c.as_str() }),
                    (_, ModelToolResultContent::Json(raw)) => match serde_json::from_str(raw) {
                        Ok(o @ Value::Object(_)) => o,
                        Ok(v) => json!({ "output": v }),
                        Err(_) => json!({ "output": raw }),
                    },
                    (_, c) => json!({ "output": c.as_str() }),
                };
                let (mut parts, mut labels) = (Vec::with_capacity(r.media().len()), Vec::new());
                for m in r.media() {
                    labels.push(media_label_tag(m));
                    parts.push(render_media(base, m, has_files)?);
                }
                let resp = FnResp {
                    id,
                    name,
                    response,
                    parts,
                };
                let mut cp = vec![Part::Resp { resp }];
                if !labels.is_empty() {
                    let text = format!("Attached media for {id}: {}", labels.join(", "));
                    cp.push(Part::Raw(json!({ "text": text })));
                }
                ("user", cp)
            }
        };
        if parts.is_empty() {
            continue;
        }
        if out.is_empty() && role != "user" {
            let bp = vec![Part::Raw(json!({ "text": BRIDGE }))];
            out.push(Content {
                role: "user",
                parts: bp,
            });
        }
        if let Some(last) = out.last_mut()
            && last.role == role
        {
            last.parts.extend(parts);
        } else {
            out.push(Content { role, parts });
        }
    }
    Ok(out)
}

fn media_label_tag(m: &ModelMedia) -> String {
    let t = if m.kind == MediaKind::Image {
        "image"
    } else {
        "media"
    };
    format!("<{t} name={}>", m.label)
}

fn render_media<'a>(base: &str, m: &'a ModelMedia, has_files: &mut bool) -> Result<Part<'a>, Err> {
    let mime_type = m.mime_type.as_str();
    match &m.source {
        Src::InlineBytes { bytes } => {
            let data = STANDARD.encode(bytes);
            Ok(Part::Inline {
                inline_data: Inline { mime_type, data },
            })
        }
        Src::ProviderFile {
            file_id, file_uri, ..
        } => {
            *has_files = true;
            let uri = if let Some(u) = file_uri.as_deref() {
                validate_remote_http_url(u).map_err(e_req)?;
                u.to_owned()
            } else {
                let seg = file_id.strip_prefix("files/").unwrap_or(file_id);
                ps::validate_file_id_segment(seg).map_err(e_req)?;
                gemini_url(base, false, &["files", seg])?.to_string()
            };
            let fd = json!({ "fileData": { "mimeType": mime_type, "fileUri": uri } });
            Ok(Part::Raw(fd))
        }
        Src::RemoteUrl { .. } => Err(e_req("Gemini does not support remote_url media")),
    }
}

fn render_gen_cfg(cfg: &GeminiProviderConfig, req: &ModelRequest) -> Result<Option<Value>, Err> {
    let mut m = Map::new();
    if let Some(n) = req.generation().max_output_tokens() {
        m.insert("maxOutputTokens".into(), n.into());
    }
    if let Some(fmt) = req.response_format() {
        m.insert("responseMimeType".into(), "application/json".into());
        if let Fmt::StructuredOutput(f) = fmt {
            let s = serde_json::to_value(f.schema()).map_err(e_req)?;
            m.insert("responseJsonSchema".into(), s);
        }
    }
    if let Some(om) = req.generation().output_modalities() {
        let ms = [(om.text, "TEXT"), (om.image, "IMAGE"), (om.audio, "AUDIO")];
        let mods: Vec<_> = ms
            .into_iter()
            .filter_map(|(on, s)| on.then_some(s))
            .collect();
        if !mods.is_empty() {
            m.insert("responseModalities".into(), json!(mods));
        }
    }
    let budget_tc = |b: u32| match b {
        0 => json!({ "thinkingBudget": 0 }),
        b => json!({ "includeThoughts": true, "thinkingBudget": b }),
    };
    let tc = cfg.thinking_budget().map(budget_tc).or_else(|| {
        let eff = req.generation().reasoning_effort()?.as_str().trim();
        let lvl = |l: &str| json!({ "includeThoughts": true, "thinkingLevel": l });
        match (
            is_gemini_3(req.model().as_str()),
            eff.to_ascii_lowercase().as_str(),
        ) {
            (true, "minimal") => Some(lvl("MINIMAL")),
            (true, "low") => Some(lvl("LOW")),
            (true, "medium") => Some(lvl("MEDIUM")),
            (true, "high" | "max" | "xhigh" | "ultra") => Some(lvl("HIGH")),
            (_, "none" | "off") => Some(budget_tc(0)),
            (_, "minimal" | "low") => Some(budget_tc(1_024)),
            (_, "medium") => Some(budget_tc(8_192)),
            (_, "high" | "max" | "xhigh" | "ultra") => Some(budget_tc(24_576)),
            (_, s) => s.parse().ok().map(budget_tc),
        }
    });
    if let Some(tc) = tc {
        m.insert("thinkingConfig".into(), tc);
    }
    Ok((!m.is_empty()).then_some(Value::Object(m)))
}

fn is_gemini_3(model: &str) -> bool {
    let id = model.strip_prefix("models/").unwrap_or(model).as_bytes();
    id.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"gemini-3"))
        && id.get(8).is_none_or(|b| matches!(b, b'-' | b'.'))
}

fn clean_node(node: &mut Value, defs: &Map<String, Value>, depth: usize) {
    if depth >= 32 {
        return;
    }
    if let Some(r) = node["$ref"].as_str() {
        let k = r
            .strip_prefix("#/$defs/")
            .or_else(|| r.strip_prefix("#/definitions/"));
        if let Some(t) = k.and_then(|k| defs.get(k)) {
            *node = t.clone();
            return clean_node(node, defs, depth + 1);
        }
    }
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    if let Some(c) = obj.remove("const") {
        obj.insert("enum".into(), json!([c]));
    }
    if let Some(Value::Array(ts)) = obj.get("type").cloned() {
        let non: Vec<_> = ts
            .iter()
            .filter_map(Value::as_str)
            .filter(|t| *t != "null")
            .collect();
        if non.len() == 1 && ts.iter().any(|t| t.as_str() == Some("null")) {
            obj.insert("type".into(), non[0].into());
            obj.insert("nullable".into(), true.into());
        }
    }
    let is_null = |v: &Value| v["type"].as_str() == Some("null");
    for k in ["anyOf", "oneOf"] {
        if let Some(Value::Array(bs)) = obj.get(k)
            && let [a, b] = bs.as_slice()
            && is_null(a) != is_null(b)
        {
            *node = if is_null(a) { b.clone() } else { a.clone() };
            clean_node(node, defs, depth + 1);
            if let Some(m) = node.as_object_mut() {
                m.insert("nullable".into(), true.into());
            }
            return;
        }
    }
    obj.retain(|k, _| !DROP_KEYS.split(' ').any(|d| d == k));
    for (k, v) in obj.iter_mut() {
        match (k.as_str(), v) {
            ("properties", Value::Object(p)) => {
                p.values_mut().for_each(|x| clean_node(x, defs, depth + 1));
            }
            ("items", x) => clean_node(x, defs, depth + 1),
            ("anyOf" | "oneOf" | "allOf", Value::Array(a)) => {
                a.iter_mut().for_each(|x| clean_node(x, defs, depth + 1));
            }
            _ => {}
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ThoughtSignatureCache(VecDeque<(String, String)>);

impl ThoughtSignatureCache {
    pub(crate) fn insert(&mut self, id: String, sig: String) {
        if let Some((_, v)) = self.0.iter_mut().find(|(k, _)| k == &id) {
            *v = sig;
            return;
        }
        if self.0.len() >= 512 {
            self.0.pop_front();
        }
        self.0.push_back((id, sig));
    }
    pub(crate) fn get(&self, id: &str) -> Option<String> {
        self.0
            .iter()
            .rev()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.clone())
    }
}

#[derive(Debug, Default)]
pub(crate) struct GeminiStreamOutcome {
    text: String,
    media: Vec<ModelMedia>,
    calls: Vec<ModelToolCall>,
    replay_blocks: Vec<ReasoningReplayBlock>,
    finish: Option<(FinishReason, Option<FinishDetail>)>,
    usage: Option<Usage>,
}

impl GeminiStreamOutcome {
    pub(crate) fn take_response(&mut self) -> Result<ModelResponse, Err> {
        let (mut reason, detail) = self.finish.ok_or_else(eof_err)?;
        if reason == FinishReason::Stop && !self.calls.is_empty() {
            reason = FinishReason::ToolCalls;
        }
        let mut out = Vec::new();
        if !self.text.is_empty() {
            out.push(ModelOutput::text(&self.text));
        }
        out.extend(self.media.drain(..).map(ModelOutput::media));
        out.extend(self.calls.drain(..).map(ModelOutput::tool_call));
        Ok(ModelResponse::new(out, reason, self.usage)
            .with_finish_detail(detail)
            .with_reasoning_replay(std::mem::take(&mut self.replay_blocks)))
    }
}

pub(crate) struct GeminiStreamParser {
    outcome: Arc<Mutex<GeminiStreamOutcome>>,
    sigs: Arc<Mutex<ThoughtSignatureCache>>,
    next_seq: u64,
    progress: OutputProgressTracker,
}

impl GeminiStreamParser {
    pub(crate) fn new(
        outcome: Arc<Mutex<GeminiStreamOutcome>>,
        sigs: Arc<Mutex<ThoughtSignatureCache>>,
    ) -> Self {
        Self {
            outcome,
            sigs,
            next_seq: 1,
            progress: OutputProgressTracker::default(),
        }
    }

    fn handle_chunk(&mut self, v: Value, at: Instant) -> Result<Vec<ModelEvent>, Err> {
        if !v["error"].is_null() {
            return Err(classify_err(&v["error"], &v));
        }
        let mut events = Vec::new();
        let mut out = self.outcome.lock().map_err(|_| e_proto("lock poisoned"))?;
        if !v["usageMetadata"].is_null() {
            out.usage = Some(parse_usage(&v["usageMetadata"]));
        }
        let cand = &v["candidates"][0];
        if cand.is_null() {
            if v["promptFeedback"]["blockReason"].as_str().is_some() {
                out.finish = Some((FinishReason::Blocked, Some(FinishDetail::ContentFilter)));
            }
            return Ok(events);
        }
        for part in cand["content"]["parts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
        {
            if let Some(t) = part["text"].as_str().filter(|t| !t.is_empty()) {
                if part["thought"].as_bool().unwrap_or(false) {
                    self.progress.mark_incomplete_reasoning();
                    self.progress.observe(SK::Reasoning, t, at);
                    events.push(ModelEvent::ReasoningTextDelta { delta: t.into() });
                } else {
                    self.progress.observe(SK::Content, t, at);
                    out.text.push_str(t);
                    events.push(ModelEvent::OutputTextDelta { delta: t.into() });
                }
            }
            if let Some(inline) = part.get("inlineData").filter(|v| !v.is_null()) {
                let (Some(mime_str), Some(encoded)) =
                    (inline["mimeType"].as_str(), inline["data"].as_str())
                else {
                    return Err(e_proto("inlineData missing mimeType or data"));
                };
                let max_bytes = crate::MAX_INLINE_BYTES as usize;
                let bytes = (encoded.len() <= max_bytes.div_ceil(3) * 4)
                    .then(|| STANDARD.decode(encoded).map_err(e_proto))
                    .transpose()?
                    .filter(|decoded| decoded.len() <= max_bytes)
                    .ok_or_else(|| e_proto("Gemini inlineData exceeds 20 MiB"))?;
                let mime = MimeType::new(mime_str).map_err(e_proto)?;
                let idx = out.media.len() + 1;
                let label = format!("generated-{idx}.{}", mime.file_extension());
                let media = ModelMedia::inline_bytes(mime, &label, bytes).map_err(e_proto)?;
                out.media.push(media.clone());
                events.push(ModelEvent::OutputMedia { media });
            }
            let fc = &part["functionCall"];
            if fc.is_null() {
                continue;
            }
            let cid = match fc["id"].as_str().filter(|s| !s.trim().is_empty()) {
                Some(s) => s.to_owned(),
                None => {
                    let n = self.next_seq;
                    self.next_seq += 1;
                    format!("gemini_call_{n}")
                }
            };
            let id = ModelToolCallId::new(&cid).map_err(e_proto)?;
            let name = ToolName::new(fc["name"].as_str().unwrap_or("")).map_err(e_proto)?;
            let val = match fc.get("args") {
                Some(a) if !a.is_null() => a.clone(),
                _ => Value::Object(Map::new()),
            };
            let args_s = serde_json::to_string(&val).unwrap_or_default();
            let args =
                ToolArguments::try_from(val).map_err(|e| Err::InvalidToolCall(e.to_string()))?;
            self.progress.observe(SK::Content, name.as_str(), at);
            self.progress.observe(SK::Content, &args_s, at);
            if let Some(sig) = part["thoughtSignature"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            {
                if let Ok(mut c) = self.sigs.lock() {
                    c.insert(cid, sig.into());
                }
                out.replay_blocks
                    .push(ReasoningReplayBlock::ToolCallSignature {
                        call_id: id.clone(),
                        signature: sig.into(),
                    });
            }
            let call = ModelToolCall::new(id, name, args);
            out.calls.push(call.clone());
            events.push(ModelEvent::ToolCallRequested { call });
        }
        if let Some(r) = cand["finishReason"].as_str().filter(|r| !r.is_empty()) {
            out.finish = Some(map_finish(r)?);
        }
        Ok(events)
    }
}

impl ps::SseLineParser for GeminiStreamParser {
    type Error = Err;

    fn parse_sse_line_at(&mut self, raw: &str, at: Instant) -> Result<Vec<ModelEvent>, Err> {
        let line = raw.trim_end_matches(['\r', '\n']);
        if line.is_empty() || line.starts_with(':') {
            return Ok(vec![]);
        }
        let (f, v) = line
            .split_once(':')
            .ok_or_else(|| e_proto("bad SSE line"))?;
        if f != "data" {
            let ok = matches!(f, "event" | "id" | "retry");
            return ok.then(Vec::new).ok_or_else(|| e_proto("bad SSE field"));
        }
        let data = v.strip_prefix(' ').unwrap_or(v);
        if data.is_empty() {
            return Ok(vec![]);
        }
        let val: Value = serde_json::from_str(data).map_err(|e| e_proto(format!("SSE: {e}")))?;
        self.handle_chunk(val, at)
    }
    fn output_progress(&self) -> Option<ModelOutputProgress> {
        self.progress.snapshot()
    }
    fn finish(&self) -> Result<(), Err> {
        let ok = self.outcome.lock().ok().is_some_and(|o| o.finish.is_some());
        ok.then_some(()).ok_or_else(eof_err)
    }
    fn invalid_utf8_error(e: std::str::Utf8Error) -> Err {
        e_proto(format!("non-UTF8 SSE: {e}"))
    }
}

fn eof_err() -> Err {
    e_api(
        Kind::Unavailable,
        "Gemini stream ended before finishReason",
        None,
    )
}

fn map_finish(r: &str) -> Result<(FinishReason, Option<FinishDetail>), Err> {
    match r {
        "STOP" => Ok((FinishReason::Stop, None)),
        "MAX_TOKENS" => Ok((FinishReason::Length, Some(FinishDetail::MaxOutputTokens))),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
        | "LANGUAGE" => Ok((FinishReason::Blocked, Some(FinishDetail::ContentFilter))),
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => {
            Err(Err::InvalidToolCall(format!("Gemini finishReason {r}")))
        }
        _ => Ok((FinishReason::Error, None)),
    }
}

fn parse_usage(u: &Value) -> Usage {
    let inp = u["promptTokenCount"].as_u64().unwrap_or(0);
    let th = u["thoughtsTokenCount"].as_u64().unwrap_or(0);
    let out = u["candidatesTokenCount"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(th);
    let cached = u["cachedContentTokenCount"].as_u64().filter(|&n| n > 0);
    let tot = u["totalTokenCount"]
        .as_u64()
        .unwrap_or_else(|| inp.saturating_add(out));
    Usage::with_details(inp, cached, out, (th > 0).then_some(th), tot)
}

fn classify_err(e: &Value, root: &Value) -> Err {
    let code = e["code"].as_u64().and_then(|c| u16::try_from(c).ok());
    let st = e["status"].as_str();
    let kind = match (code, st) {
        (Some(c), _) => ps::classify_http_status_code(c),
        (None, Some("RESOURCE_EXHAUSTED")) => Kind::RateLimited,
        (None, Some("UNAUTHENTICATED" | "PERMISSION_DENIED")) => Kind::Authentication,
        (None, Some("UNAVAILABLE" | "DEADLINE_EXCEEDED" | "INTERNAL")) => Kind::Unavailable,
        _ => Kind::Other,
    };
    let mut msg = format!("Gemini stream error ({})", st.unwrap_or("unknown"));
    if let Some(d) = e["message"]
        .as_str()
        .and_then(ps::bounded_provider_error_message)
    {
        msg.push_str(&format!(": {d}"));
    }
    let retry = if kind == Kind::RateLimited {
        ps::extract_retry_after_from_json_value(root)
    } else {
        None
    };
    e_api(kind, msg, retry)
}
