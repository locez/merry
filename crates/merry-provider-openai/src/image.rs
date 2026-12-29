use crate::OpenAiProviderError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::MimeType;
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
