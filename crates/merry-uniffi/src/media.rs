//! Unconditional UniFFI multimodal media records and conversions to `merry::media`.

use crate::error::{self, MerryFfiError};
use merry::{
    TaskInput,
    media::{ArtifactId, MediaKind, MediaSummary, MimeType, UserMediaInput, UserMessageInput},
};
use std::path::Path;

/// Provider-neutral coarse media kind matching `merry::media::MediaKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MediaKindRecord {
    Image,
    Audio,
    Video,
    Document,
    Binary,
}

impl From<MediaKind> for MediaKindRecord {
    fn from(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Image => Self::Image,
            MediaKind::Audio => Self::Audio,
            MediaKind::Video => Self::Video,
            MediaKind::Document => Self::Document,
            MediaKind::Binary => Self::Binary,
        }
    }
}

/// Source payload for one user- or tool-supplied multimodal media attachment.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MediaSourceRecord {
    FilePath { path: String },
    Bytes { data: Vec<u8> },
    RemoteUrl { url: String },
    ArtifactRef { artifact_id: String },
}

/// One multimodal media attachment submitted across UniFFI.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MediaAttachmentRecord {
    pub source: MediaSourceRecord,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub label: Option<String>,
}

/// Flat durable summary of one ingested session media artifact.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MediaArtifactInfo {
    pub artifact_id: Option<String>,
    pub kind: MediaKindRecord,
    pub mime_type: String,
    pub label: String,
    pub byte_len: u64,
    pub sha256: String,
    pub filename: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub page_count: Option<u32>,
}

impl From<MediaSummary> for MediaArtifactInfo {
    fn from(s: MediaSummary) -> Self {
        Self {
            artifact_id: s.artifact_id.map(|id| id.as_str().to_owned()),
            kind: s.kind.into(),
            mime_type: s.mime_type.as_str().to_owned(),
            label: s.label,
            byte_len: s.byte_len,
            sha256: s.sha256,
            filename: s.filename,
            width: s.width,
            height: s.height,
            duration_ms: s.duration_ms,
            page_count: s.page_count,
        }
    }
}

pub(crate) fn parse_artifact_id(v: &str) -> Result<ArtifactId, MerryFfiError> {
    ArtifactId::new(v).map_err(|e| error::config_error(format!("invalid artifact_id: {e}")))
}

fn parse_mime(v: &str) -> Result<MimeType, MerryFfiError> {
    MimeType::new(v).map_err(|e| error::config_error(format!("invalid media_type: {e}")))
}

fn clean_text(s: &str) -> bool {
    !s.trim().is_empty() && !s.chars().any(char::is_control)
}

impl MediaAttachmentRecord {
    pub(crate) fn into_merry(self, idx: usize) -> Result<UserMediaInput, MerryFfiError> {
        let filename = self.filename;
        if filename.as_deref().is_some_and(|n| !clean_text(n)) {
            return Err(error::config_error(
                "media filename must be non-blank and control-free",
            ));
        }
        let default_label = || match &self.source {
            MediaSourceRecord::FilePath { path } => Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| clean_text(n))
                .map(str::to_owned),
            MediaSourceRecord::ArtifactRef { artifact_id } if !artifact_id.trim().is_empty() => {
                Some(format!("[Artifact {artifact_id}]"))
            }
            _ => None,
        };
        let label = self
            .label
            .or_else(|| filename.clone())
            .or_else(default_label)
            .unwrap_or_else(|| format!("[Media #{}]", idx + 1));
        let mt = self.media_type.as_deref();
        let req_mime = |k| {
            parse_mime(
                mt.ok_or_else(|| error::config_error(format!("media_type required for {k}")))?,
            )
        };
        let mut input = match self.source {
            MediaSourceRecord::FilePath { path } if path.trim().is_empty() => {
                return Err(error::config_error("media file path must not be empty"));
            }
            MediaSourceRecord::FilePath { path } => {
                UserMediaInput::from_file_path(&label, path, mt.map(parse_mime).transpose()?)
            }
            MediaSourceRecord::Bytes { data } => {
                UserMediaInput::from_bytes(&label, req_mime("bytes")?, data)
            }
            MediaSourceRecord::RemoteUrl { url } => {
                UserMediaInput::from_remote_url(&label, req_mime("URL")?, url)
            }
            MediaSourceRecord::ArtifactRef { artifact_id } => {
                let mime = mt.map_or_else(
                    || Ok(MimeType::new("application/octet-stream").expect("static")),
                    parse_mime,
                )?;
                UserMediaInput::from_artifact(&label, mime, parse_artifact_id(&artifact_id)?)
            }
        }
        .map_err(|e| error::from_agent_error(e.into()))?;
        if filename.is_some() {
            input.filename = filename;
        }
        Ok(input)
    }
}

pub(crate) fn attachments_to_merry(
    xs: Vec<MediaAttachmentRecord>,
) -> Result<Vec<UserMediaInput>, MerryFfiError> {
    xs.into_iter()
        .enumerate()
        .map(|(i, x)| x.into_merry(i))
        .collect()
}

pub(crate) fn attachments_to_task_input(
    text: String,
    xs: Vec<MediaAttachmentRecord>,
) -> Result<TaskInput, MerryFfiError> {
    if xs.is_empty() {
        return Ok(TaskInput::Text(text));
    }
    let media = attachments_to_merry(xs)?;
    UserMessageInput::new(&text, media)
        .map(TaskInput::Message)
        .map_err(|e| error::from_agent_error(e.into()))
}
