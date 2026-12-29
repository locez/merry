//! Provider-neutral ordered model content.

use crate::ModelError;
use merry_core::{
    MediaKind, MimeType,
    media::{
        is_valid_sha256, probe_image_dimensions, validate_media_magic_bytes,
        validate_remote_http_url,
    },
};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, sync::Arc};

/// Computes a lowercase 64-character hexadecimal SHA-256 digest.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Delivery source for one provider-neutral [`ModelMedia`] item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelMediaSource {
    InlineBytes {
        #[schemars(with = "Vec<u8>")]
        bytes: Arc<[u8]>,
    },
    ProviderFile {
        file_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_uri: Option<String>,
        provider_scope: String,
    },
    RemoteUrl {
        url: String,
    },
}

/// Validated multimodal media payload visible to a model provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelMedia {
    pub kind: MediaKind,
    pub mime_type: MimeType,
    pub label: String,
    pub sha256: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<u32>,
    pub source: ModelMediaSource,
}

impl ModelMedia {
    fn new_src(
        mime_type: MimeType,
        label: &str,
        sha256: String,
        byte_len: u64,
        source: ModelMediaSource,
    ) -> Result<Self, ModelError> {
        let m = Self {
            kind: mime_type.media_kind(),
            mime_type,
            label: label.to_owned(),
            sha256,
            byte_len,
            filename: None,
            width: None,
            height: None,
            duration_ms: None,
            page_count: None,
            source,
        };
        m.validate().map(|()| m)
    }

    fn from_bytes_dims(
        mime: MimeType,
        label: &str,
        bytes: Arc<[u8]>,
        dims: Option<(u32, u32)>,
    ) -> Result<Self, ModelError> {
        let (sha, len) = (sha256_hex(&bytes), bytes.len() as u64);
        let src = ModelMediaSource::InlineBytes { bytes };
        let mut m = Self::new_src(mime, label, sha, len, src)?;
        if let Some((w, h)) = dims {
            (m.width, m.height) = (Some(w), Some(h));
            m.validate()?;
        }
        Ok(m)
    }

    pub fn inline_bytes(
        mime: MimeType,
        label: &str,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<Self, ModelError> {
        let b = bytes.into();
        let dims = probe_image_dimensions(&mime, &b);
        Self::from_bytes_dims(mime, label, b, dims)
    }

    pub fn png(
        label: &str,
        png_bytes: impl Into<Arc<[u8]>>,
        w: u32,
        h: u32,
    ) -> Result<Self, ModelError> {
        let mime = MimeType::new("image/png").expect("static mime");
        Self::from_bytes_dims(mime, label, png_bytes.into(), Some((w, h)))
    }

    pub fn provider_file(
        mime: MimeType,
        label: &str,
        sha256: String,
        byte_len: u64,
        file_id: String,
        file_uri: Option<String>,
        provider_scope: String,
    ) -> Result<Self, ModelError> {
        let src = ModelMediaSource::ProviderFile {
            file_id,
            file_uri,
            provider_scope,
        };
        Self::new_src(mime, label, sha256, byte_len, src)
    }

    pub fn remote_url(mime: MimeType, label: &str, url: String) -> Result<Self, ModelError> {
        let sha = sha256_hex(url.as_bytes());
        Self::new_src(mime, label, sha, 0, ModelMediaSource::RemoteUrl { url })
    }

    pub fn from_summary(
        s: &merry_core::MediaSummary,
        source: ModelMediaSource,
    ) -> Result<Self, ModelError> {
        let m = Self {
            kind: s.kind,
            mime_type: s.mime_type.clone(),
            label: s.label.clone(),
            sha256: s.sha256.clone(),
            byte_len: s.byte_len,
            filename: s.filename.clone(),
            width: s.width.filter(|_| s.height.is_some()),
            height: s.height.filter(|_| s.width.is_some()),
            duration_ms: s.duration_ms,
            page_count: s.page_count,
            source,
        };
        m.validate().map(|()| m)
    }

    pub(crate) fn validate(&self) -> Result<(), ModelError> {
        validate_text("ModelMedia label", &self.label)?;
        if self.label.chars().any(char::is_control)
            || !is_valid_sha256(&self.sha256)
            || self.width == Some(0)
            || self.height == Some(0)
        {
            return Err(ModelError::invalid_request(
                "ModelMedia metadata is invalid",
            ));
        }
        match &self.source {
            ModelMediaSource::InlineBytes { bytes } => {
                validate_media_magic_bytes(&self.mime_type, bytes)
                    .map_err(|e| ModelError::invalid_request(e.to_string()))
            }
            ModelMediaSource::ProviderFile {
                file_id,
                provider_scope,
                ..
            } => {
                validate_text("ModelMedia file_id", file_id)?;
                validate_text("ModelMedia provider_scope", provider_scope)
            }
            ModelMediaSource::RemoteUrl { url } => validate_remote_http_url(url)
                .map_err(|e| ModelError::invalid_request(e.to_string())),
        }
    }
}

/// One ordered provider-neutral model content part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelContentPart {
    /// A text segment.
    Text { text: String },
    /// A validated multimodal media item.
    Media { media: ModelMedia },
}

/// Provider-neutral model input content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContent {
    parts: Vec<ModelContentPart>,
    text_projection: String,
}

impl ModelContent {
    /// Creates validated text content.
    pub fn text(text: &str) -> Result<Self, ModelError> {
        validate_text("ModelContent text", text)?;
        Ok(Self {
            parts: vec![ModelContentPart::Text {
                text: text.to_owned(),
            }],
            text_projection: text.to_owned(),
        })
    }

    /// Creates ordered user content with labeled media frames before optional user text.
    pub fn user_with_media(text: &str, media: Vec<ModelMedia>) -> Result<Self, ModelError> {
        if media.is_empty() {
            return Self::text(text);
        }
        let mut parts = Vec::with_capacity(media.len().saturating_mul(3).saturating_add(1));
        for item in media {
            let tag = if item.kind == MediaKind::Image {
                "image"
            } else {
                "media"
            };
            parts.push(ModelContentPart::Text {
                text: format!("<{tag} name={}>", item.label),
            });
            parts.push(ModelContentPart::Media { media: item });
            parts.push(ModelContentPart::Text {
                text: format!("</{tag}>"),
            });
        }
        if !text.trim().is_empty() {
            parts.push(ModelContentPart::Text {
                text: text.to_owned(),
            });
        }
        Self::from_parts(parts)
    }

    /// Creates multimodal content directly from ordered parts (allows media-only content).
    pub fn from_parts(parts: Vec<ModelContentPart>) -> Result<Self, ModelError> {
        if parts.is_empty() {
            return Err(ModelError::invalid_request(
                "ModelContent parts must not be empty",
            ));
        }
        let mut text_projection = String::new();
        let mut has_media = false;
        for part in &parts {
            match part {
                ModelContentPart::Text { text } => {
                    validate_text("ModelContent text part", text)?;
                    text_projection.push_str(text);
                }
                ModelContentPart::Media { media } => {
                    media.validate()?;
                    has_media = true;
                }
            }
        }
        if !has_media {
            return Err(ModelError::invalid_request(
                "ModelContent parts must contain at least one media item",
            ));
        }
        Ok(Self {
            parts,
            text_projection,
        })
    }

    /// Ordered text and media parts.
    #[must_use]
    pub fn parts(&self) -> &[ModelContentPart] {
        &self.parts
    }

    /// Iterates over media items in model-visible order.
    pub fn media(&self) -> impl Iterator<Item = &ModelMedia> {
        self.parts.iter().filter_map(|part| match part {
            ModelContentPart::Media { media } => Some(media),
            ModelContentPart::Text { .. } => None,
        })
    }

    /// Whether this content contains any media parts.
    #[must_use]
    pub fn has_media(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, ModelContentPart::Media { .. }))
    }

    /// Returns the text-only projection used by existing context consumers.
    #[must_use]
    pub fn as_text(&self) -> &str {
        &self.text_projection
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ModelContentRef<'a> {
    Text { text: &'a str },
    Parts { parts: &'a [ModelContentPart] },
}

impl Serialize for ModelContent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.has_media() {
            ModelContentRef::Parts {
                parts: self.parts(),
            }
            .serialize(serializer)
        } else {
            ModelContentRef::Text {
                text: self.as_text(),
            }
            .serialize(serializer)
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ModelContentWire {
    Text { text: String },
    Parts { parts: Vec<ModelContentPart> },
}

impl<'de> Deserialize<'de> for ModelContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match ModelContentWire::deserialize(deserializer)? {
            ModelContentWire::Text { text } => Self::text(&text).map_err(de::Error::custom),
            ModelContentWire::Parts { parts } => Self::from_parts(parts).map_err(de::Error::custom),
        }
    }
}

impl JsonSchema for ModelContent {
    fn schema_name() -> Cow<'static, str> {
        "ModelContent".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::ModelContent").into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        ModelContentWire::json_schema(generator)
    }
}

pub(crate) fn validate_text(kind: &'static str, value: &str) -> Result<(), ModelError> {
    if value.trim().is_empty() {
        return Err(ModelError::invalid_request(format!(
            "{kind} must not be blank"
        )));
    }

    Ok(())
}
