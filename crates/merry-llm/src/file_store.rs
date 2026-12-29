//! Provider-scoped remote file upload boundary (`ModelFileStore`).

use crate::{ModelError, ModelProviderFuture};
use merry_core::{MediaKind, MimeType};
use serde::{Deserialize, Serialize};
use std::{fmt::Debug, path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderFileUploadSource {
    FilePath(PathBuf),
    Bytes(Arc<[u8]>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFileUploadRequest {
    pub mime_type: MimeType,
    pub filename: Option<String>,
    pub byte_len: u64,
    pub sha256: String,
    pub source: ProviderFileUploadSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderFileHandle {
    pub provider_scope: String,
    pub file_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_uri: Option<String>,
    pub mime_type: MimeType,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_epoch_ms: Option<u64>,
}

impl ProviderFileHandle {
    #[must_use]
    pub const fn is_expired_at(&self, now_epoch_ms: u64) -> bool {
        matches!(self.expires_at_epoch_ms, Some(exp) if now_epoch_ms >= exp)
    }
}

/// Minimal provider-owned file upload interface for upload-once media delivery.
pub trait ModelFileStore: Send + Sync + Debug {
    fn provider_scope(&self) -> String;
    fn supports_media(&self, kind: MediaKind, mime_type: &MimeType) -> bool;
    fn upload_file<'a>(
        &'a self,
        request: ProviderFileUploadRequest,
        cancel: CancellationToken,
    ) -> ModelProviderFuture<'a, Result<ProviderFileHandle, ModelError>>;
}
