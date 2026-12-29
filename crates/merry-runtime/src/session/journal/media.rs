//! Lazy content-addressed sidecar media storage (`media/<sha256>.<ext>` + legacy `images/<sha256>.png`).

use super::wire::JournalImageRef;
use crate::{
    MediaBlobStore, SessionBlobKey, SessionStore, SessionStoreError, StoredMediaRef,
    session::persistence::invalid_document,
};
use merry_core::{MediaKind, MediaSummary, MimeType, SessionId, media::is_valid_sha256};
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct JournalMediaFile {
    pub(crate) key: SessionBlobKey,
    pub(crate) bytes: Option<Arc<[u8]>>,
}

pub(crate) async fn upload_journal_media(
    store: &dyn SessionStore,
    fallback_blobs: Option<&dyn MediaBlobStore>,
    session_id: &SessionId,
    files: &[JournalMediaFile],
) -> Result<(), SessionStoreError> {
    for f in files {
        if let Some(bytes) = f.bytes.as_deref() {
            store.put_blob(session_id, &f.key, bytes).await?;
        } else if let Some(blobs) = fallback_blobs
            && let Some(bytes) = blobs.get_bytes(session_id, &f.key).await?
        {
            store.put_blob(session_id, &f.key, &bytes).await?;
        }
    }
    Ok(())
}

pub(super) fn collect_media_files(media: &[StoredMediaRef], files: &mut Vec<JournalMediaFile>) {
    for m in media {
        if let Some(k) = &m.blob_key
            && let Ok(key) = SessionBlobKey::new(k.clone())
            && !files.iter().any(|f| f.key == key)
        {
            files.push(JournalMediaFile {
                key,
                bytes: m.inline_bytes.clone(),
            });
        }
    }
}

pub(super) fn replay_media_refs(
    legacy_images: Vec<JournalImageRef>,
    media: Vec<StoredMediaRef>,
) -> Result<Vec<StoredMediaRef>, SessionStoreError> {
    let mut out = Vec::with_capacity(legacy_images.len() + media.len());
    let png = MimeType::new("image/png").expect("static png mime");
    for img in legacy_images {
        if img.id.len() != 64 || !img.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid_document("session journal image id is invalid"));
        }
        out.push(StoredMediaRef {
            summary: MediaSummary {
                artifact_id: None,
                kind: MediaKind::Image,
                mime_type: png.clone(),
                label: img.label,
                byte_len: 0,
                sha256: img.id.to_ascii_lowercase(),
                filename: None,
                width: Some(img.width),
                height: Some(img.height),
                duration_ms: None,
                page_count: None,
            },
            blob_key: Some(format!("images/{}.png", img.id)),
            remote_url: None,
            inline_bytes: None,
        });
    }
    for m in media {
        if !is_valid_sha256(&m.summary.sha256) {
            return Err(invalid_document("session journal media sha256 is invalid"));
        }
        let _ = m.blob_key_parsed()?;
        out.push(m);
    }
    Ok(out)
}
