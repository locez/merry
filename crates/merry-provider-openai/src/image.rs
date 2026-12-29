use crate::OpenAiProviderError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::{MediaKind, MimeType};
use merry_llm::{ModelMedia, ProviderExtraBody};
use std::borrow::Cow;

pub(crate) fn is_openai_image_mime(m: &MimeType) -> bool {
    matches!(
        m.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

pub(crate) fn data_url(m: &MimeType, b: &[u8]) -> String {
    format!("data:{};base64,{}", m.as_str(), STANDARD.encode(b))
}

pub(crate) fn media_filename(m: &ModelMedia) -> Cow<'_, str> {
    let f = m
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    f.map_or_else(
        || Cow::Owned(format!("attachment.{}", m.mime_type.file_extension())),
        Cow::Borrowed,
    )
}

const MAX_OUTPUT_MEDIA_BYTES: usize = 20 << 20;
type MediaResult<T = ()> = Result<T, OpenAiProviderError>;

fn protocol_error(error: impl std::fmt::Display) -> OpenAiProviderError {
    OpenAiProviderError::protocol(error.to_string())
}

pub(crate) fn push_b64_chunk(staging: &mut Vec<u8>, out: &mut Vec<u8>, chunk: &str) -> MediaResult {
    if !chunk.is_ascii() {
        return Err(protocol_error("base64 payload contains non-ASCII bytes"));
    }
    let remaining = MAX_OUTPUT_MEDIA_BYTES.saturating_sub(out.len());
    let over = || protocol_error("output media exceeds 20 MiB");
    if staging.len().saturating_add(chunk.len()) > remaining.div_ceil(3) * 4 {
        return Err(over());
    }
    staging.extend_from_slice(chunk.as_bytes());
    let aligned = staging.len() & !3;
    let bytes = STANDARD
        .decode(&staging[..aligned])
        .map_err(protocol_error)?;
    if bytes.len() > remaining {
        return Err(over());
    }
    out.extend_from_slice(&bytes);
    staging.drain(..aligned);
    Ok(())
}

fn sniff_audio_format(bytes: &[u8]) -> &'static str {
    if bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        return "wav";
    }
    if bytes.starts_with(b"ID3") || matches!(bytes, [0xff, b, ..] if b & 0xe0 == 0xe0) {
        return "mp3";
    }
    match bytes.get(..4) {
        Some(b"OggS") => "ogg",
        Some(b"fLaC") => "flac",
        _ => "pcm16",
    }
}

pub(crate) fn finish_output_media(
    format_hint: Option<&str>,
    kind: MediaKind,
    index: usize,
    mut bytes: Vec<u8>,
    encoded: &str,
) -> MediaResult<ModelMedia> {
    let mut staging = Vec::new();
    push_b64_chunk(&mut staging, &mut bytes, encoded)?;
    if !staging.is_empty() {
        return Err(protocol_error("invalid base64 length"));
    }
    let raw = format_hint.unwrap_or_else(|| match kind {
        MediaKind::Audio => sniff_audio_format(&bytes),
        _ => "png",
    });
    let norm = match raw.to_ascii_lowercase().as_str() {
        "pcm16" => "audio/pcm",
        "opus" => "audio/ogg",
        _ => raw,
    };
    let mime = MimeType::from_extension(norm)
        .or_else(|| MimeType::new(norm).ok())
        .filter(|mime| mime.media_kind() == kind)
        .ok_or_else(|| protocol_error(format!("unsupported output format `{raw}`")))?;
    let label = format!("generated-{index}.{}", mime.file_extension());
    ModelMedia::inline_bytes(mime, &label, bytes).map_err(protocol_error)
}

pub(crate) fn serialize_json_body<T: serde::Serialize>(
    wire: &T,
    extra: &ProviderExtraBody,
    label: &str,
) -> Result<Vec<u8>, OpenAiProviderError> {
    let err = |e| OpenAiProviderError::invalid_request(format!("serialize {label}: {e}"));
    if extra.is_empty() {
        return serde_json::to_vec(wire).map_err(err);
    }
    let mut v = serde_json::to_value(wire).map_err(err)?;
    extra.apply_to(&mut v);
    serde_json::to_vec(&v).map_err(err)
}
