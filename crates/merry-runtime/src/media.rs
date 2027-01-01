//! Pluggable multimodal media storage, adaptation, upload-once cache, and `MediaHandle`.

use crate::{
    InMemorySessionStore, RuntimeError, SessionBlobKey, SessionStore, SessionStoreError,
    UserMediaInput, UserMediaSource, UserMessageInput, runtime::RuntimeInner,
    session::TranscriptItemSnapshot, step::ResolvedStepMedia,
};
use merry_core::{
    ArtifactId, MediaKind, MediaSummary, SessionId,
    media::{is_valid_sha256, validate_media_magic_bytes},
};
use merry_llm::{
    MediaCapabilities, ModelError, ModelFileStore, ModelMedia, ModelMediaSource, ProviderErrorKind,
    ProviderFileHandle, ProviderFileUploadRequest, ProviderFileUploadSource, sha256_hex,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::{Debug, Write},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt, sync::Mutex};
use tokio_util::sync::CancellationToken;

/// Boxed async future used across pluggable media trait boundaries.
pub type MediaStoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Fut<'a, T> = MediaStoreFuture<'a, T>;
type BRes<T = ()> = Result<T, SessionStoreError>;
type MRes<T = ()> = Result<T, RuntimeError>;
type CacheMap = BTreeMap<String, ProviderFileHandle>;

const CACHE_KEY: &str = "cache/provider_files.json";
const FILES_API_IMAGE_MAX_SIDE: u32 = 4_096;
const FILES_API_IMAGE_MAX_BYTES: u64 = 15 * 1024 * 1024;

fn merr(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidUserImageInput {
        reason: reason.into(),
    }
}

/// Lightweight content-addressed media reference persisted in session journals (no raw bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredMediaRef {
    pub summary: MediaSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    #[serde(skip)]
    pub inline_bytes: Option<Arc<[u8]>>,
}

impl StoredMediaRef {
    #[must_use]
    pub fn summary(&self) -> MediaSummary {
        self.summary.clone()
    }
    pub fn blob_key_parsed(&self) -> BRes<Option<SessionBlobKey>> {
        self.blob_key
            .as_deref()
            .map(SessionBlobKey::new)
            .transpose()
    }
    fn new(i: &UserMediaInput, sha256: String, byte_len: u64) -> Self {
        let summary = MediaSummary {
            artifact_id: None,
            kind: i.kind(),
            mime_type: i.mime_type.clone(),
            label: i.label.clone(),
            byte_len,
            sha256,
            filename: i.filename.clone(),
            width: i.width,
            height: i.height,
            duration_ms: i.duration_ms,
            page_count: i.page_count,
        };
        Self {
            summary,
            blob_key: None,
            remote_url: None,
            inline_bytes: None,
        }
    }
    pub(crate) fn from_user_media_sync(
        i: &UserMediaInput,
        arts: &BTreeMap<ArtifactId, Self>,
    ) -> MRes<Self> {
        match &i.source {
            UserMediaSource::Bytes(b) => {
                let sha = sha256_hex(b);
                let mut r = Self::new(i, sha.clone(), b.len() as u64);
                r.blob_key = Some(format!("media/{sha}.{}", i.mime_type.file_extension()));
                r.inline_bytes = Some(Arc::clone(b));
                Ok(r)
            }
            UserMediaSource::RemoteUrl(url) => {
                let mut r = Self::new(i, sha256_hex(url.as_bytes()), 0);
                r.remote_url = Some(url.clone());
                Ok(r)
            }
            UserMediaSource::Artifact(id) => {
                let mut f = arts
                    .get(id)
                    .cloned()
                    .ok_or_else(|| merr(format!("media artifact {id} not found")))?;
                f.summary.label.clone_from(&i.label);
                Ok(f)
            }
            UserMediaSource::FilePath(_) => Err(merr("file path media requires async ingestion")),
        }
    }
}

/// Trait 2: Pluggable content-addressed binary media blob store.
pub trait MediaBlobStore: Send + Sync + Debug {
    fn put_bytes<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
        b: &'a [u8],
    ) -> Fut<'a, BRes>;
    fn get_bytes<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
    ) -> Fut<'a, BRes<Option<Vec<u8>>>>;
    fn delete<'a>(&'a self, id: &'a SessionId, k: &'a SessionBlobKey) -> Fut<'a, BRes>;

    fn put_from_path<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
        src: &'a Path,
    ) -> Fut<'a, BRes<u64>> {
        Box::pin(async move {
            let b = tokio::fs::read(src)
                .await
                .map_err(|source| SessionStoreError::Io {
                    path: src.into(),
                    source,
                })?;
            self.put_bytes(id, k, &b).await?;
            Ok(b.len() as u64)
        })
    }
    fn local_path(&self, _id: &SessionId, _k: &SessionBlobKey) -> Option<PathBuf> {
        None
    }
    fn export_to_path<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
        dest: &'a Path,
    ) -> Fut<'a, BRes> {
        Box::pin(async move {
            let miss = || SessionStoreError::InvalidDocument {
                path: Some(dest.into()),
                reason: "media blob not found",
            };
            let b = self.get_bytes(id, k).await?.ok_or_else(miss)?;
            tokio::fs::write(dest, b)
                .await
                .map_err(|source| SessionStoreError::Io {
                    path: dest.into(),
                    source,
                })
        })
    }
}

#[derive(Debug)]
struct StoreBlobs(Arc<dyn SessionStore>);
impl MediaBlobStore for StoreBlobs {
    fn put_bytes<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
        b: &'a [u8],
    ) -> Fut<'a, BRes> {
        self.0.put_blob(id, k, b)
    }
    fn get_bytes<'a>(
        &'a self,
        id: &'a SessionId,
        k: &'a SessionBlobKey,
    ) -> Fut<'a, BRes<Option<Vec<u8>>>> {
        self.0.get_blob(id, k)
    }
    fn delete<'a>(&'a self, id: &'a SessionId, k: &'a SessionBlobKey) -> Fut<'a, BRes> {
        self.0.delete_blob(id, k)
    }
}

pub(crate) fn default_media_blob_store(
    store: Option<&Arc<dyn SessionStore>>,
) -> Arc<dyn MediaBlobStore> {
    if let Some(s) = store {
        if let Some(b) = s.media_blobs() {
            return b;
        }
        if s.supports_blobs() {
            return Arc::new(StoreBlobs(Arc::clone(s)));
        }
    }
    Arc::new(StoreBlobs(Arc::new(InMemorySessionStore::default())))
}

/// Output of [`MediaProcessor::adapt_for_model`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdaptedMedia {
    Deliver(Vec<ModelMedia>),
    DeliverWithNote {
        media: Vec<ModelMedia>,
        note: String,
    },
    DemoteToArtifact {
        note: String,
    },
}

/// On-demand byte/path loader passed into [`MediaProcessor::adapt_for_model`].
pub trait MediaBytesLoader: Send + Sync {
    fn load_bytes<'a>(&'a self, m: &'a StoredMediaRef) -> Fut<'a, MRes<Arc<[u8]>>>;
    fn local_path(&self, m: &StoredMediaRef) -> Option<PathBuf>;
    fn get_cache_bytes<'a>(&'a self, _key: &'a str) -> Fut<'a, MRes<Option<Vec<u8>>>> {
        Box::pin(async { Ok(None) })
    }
    fn put_cache_bytes<'a>(&'a self, _key: &'a str, _bytes: &'a [u8]) -> Fut<'a, MRes> {
        Box::pin(async { Ok(()) })
    }
}

/// Trait 3: Pluggable media validation and model-capability adaptation hook.
pub trait MediaProcessor: Send + Sync {
    fn on_ingest(&self, m: &StoredMediaRef, bytes: Option<&[u8]>) -> MRes {
        if !is_valid_sha256(&m.summary.sha256) {
            return Err(merr("invalid media sha256"));
        }
        if let Some(b) = bytes {
            validate_media_magic_bytes(&m.summary.mime_type, b).map_err(|e| merr(e.to_string()))?;
        }
        Ok(())
    }
    fn adapt_for_model<'a>(
        &'a self,
        m: &'a StoredMediaRef,
        l: &'a dyn MediaBytesLoader,
        caps: &'a MediaCapabilities,
        cancel: CancellationToken,
    ) -> Fut<'a, MRes<AdaptedMedia>>;
}

fn is_native(m: &StoredMediaRef, caps: &MediaCapabilities) -> bool {
    caps.input_modalities
        .supports_mime_type(&m.summary.mime_type)
        || (caps.input_modalities.is_empty() && m.summary.kind == MediaKind::Image)
}

enum MediaDemoteReason<'a> {
    UnsupportedByModel,
    OmittedForBudget(&'a str),
}

fn media_note(m: &StoredMediaRef, reason: MediaDemoteReason<'_>) -> String {
    let desc = crate::session::format_media_descriptor(&m.summary);
    match reason {
        MediaDemoteReason::UnsupportedByModel => format!(
            "[media {desc}: not directly supported by model; do not re-read as binary media — use artifact_id only with a compatible tool or ask the user for a description]"
        ),
        MediaDemoteReason::OmittedForBudget(why) => format!(
            "[media {desc}: omitted from active request ({why}); stored as artifact_id for later inspection]"
        ),
    }
}

/// Default [`MediaProcessor`] delivering natively supported media and auto-demoting unsupported media.
#[derive(Debug, Default)]
pub struct DefaultMediaProcessor;

impl MediaProcessor for DefaultMediaProcessor {
    fn adapt_for_model<'a>(
        &'a self,
        m: &'a StoredMediaRef,
        l: &'a dyn MediaBytesLoader,
        caps: &'a MediaCapabilities,
        _: CancellationToken,
    ) -> Fut<'a, MRes<AdaptedMedia>> {
        Box::pin(async move {
            let native = is_native(m, caps);
            let demote = || AdaptedMedia::DemoteToArtifact {
                note: media_note(m, MediaDemoteReason::UnsupportedByModel),
            };
            let src = match &m.remote_url {
                Some(url) if native && caps.supports_remote_urls => {
                    ModelMediaSource::RemoteUrl { url: url.clone() }
                }
                Some(_) => return Ok(demote()),
                None if !native => return Ok(demote()),
                None => ModelMediaSource::InlineBytes {
                    bytes: l.load_bytes(m).await?,
                },
            };
            let out = ModelMedia::from_summary(&m.summary, src).map_err(|e| merr(e.to_string()))?;
            Ok(AdaptedMedia::Deliver(vec![out]))
        })
    }
}

/// Trait 4: Pluggable provider remote file upload cache keyed by `(provider_scope, sha256)`.
pub trait ProviderFileCache: Send + Sync {
    fn get<'a>(
        &'a self,
        scope: &'a str,
        sha: &'a str,
        now_ms: u64,
    ) -> Fut<'a, Option<ProviderFileHandle>>;
    fn put<'a>(&'a self, sha: &'a str, handle: ProviderFileHandle) -> Fut<'a, MRes>;
    fn invalidate<'a>(&'a self, scope: &'a str, sha: &'a str) -> Fut<'a, MRes>;
    fn invalidate_many<'a>(&'a self, entries: &'a [(String, String)]) -> Fut<'a, MRes> {
        Box::pin(async move {
            for (scope, sha) in entries {
                self.invalidate(scope, sha).await?;
            }
            Ok(())
        })
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Default [`ProviderFileCache`] backed by in-memory map + session sidecar `cache/provider_files.json`.
pub struct DefaultProviderFileCache {
    session_id: SessionId,
    blobs: Arc<dyn MediaBlobStore>,
    state: Mutex<(bool, CacheMap)>,
}

impl DefaultProviderFileCache {
    pub fn new(session_id: SessionId, blobs: Arc<dyn MediaBlobStore>) -> Self {
        Self {
            session_id,
            blobs,
            state: Mutex::new((false, BTreeMap::new())),
        }
    }
    async fn lock_loaded(&self) -> tokio::sync::MutexGuard<'_, (bool, CacheMap)> {
        let mut st = self.state.lock().await;
        if !st.0 {
            st.0 = true;
            let k = SessionBlobKey::new(CACHE_KEY).expect("static key");
            if let Ok(Some(b)) = self.blobs.get_bytes(&self.session_id, &k).await
                && let Ok(mut map) = serde_json::from_slice::<CacheMap>(&b)
            {
                map.retain(|_, h| !h.is_expired_at(now_epoch_ms()));
                st.1 = map;
            }
        }
        st
    }
    async fn save(&self, map: &mut CacheMap) -> MRes {
        map.retain(|_, h| !h.is_expired_at(now_epoch_ms()));
        let k = SessionBlobKey::new(CACHE_KEY).expect("static key");
        let b = serde_json::to_vec(map).map_err(|e| merr(e.to_string()))?;
        let _ = self.blobs.put_bytes(&self.session_id, &k, &b).await;
        Ok(())
    }
}

impl ProviderFileCache for DefaultProviderFileCache {
    fn get<'a>(
        &'a self,
        scope: &'a str,
        sha: &'a str,
        now: u64,
    ) -> Fut<'a, Option<ProviderFileHandle>> {
        Box::pin(async move {
            let st = self.lock_loaded().await;
            st.1.get(&format!("{scope}\0{sha}"))
                .filter(|h| !h.is_expired_at(now))
                .cloned()
        })
    }
    fn put<'a>(&'a self, sha: &'a str, h: ProviderFileHandle) -> Fut<'a, MRes> {
        Box::pin(async move {
            let mut st = self.lock_loaded().await;
            st.1.insert(format!("{}\0{sha}", h.provider_scope), h);
            self.save(&mut st.1).await
        })
    }
    fn invalidate<'a>(&'a self, scope: &'a str, sha: &'a str) -> Fut<'a, MRes> {
        Box::pin(async move {
            self.invalidate_many(&[(scope.to_owned(), sha.to_owned())])
                .await
        })
    }
    fn invalidate_many<'a>(&'a self, entries: &'a [(String, String)]) -> Fut<'a, MRes> {
        Box::pin(async move {
            let mut st = self.lock_loaded().await;
            let mut changed = false;
            for (scope, sha) in entries {
                changed |= st.1.remove(&format!("{scope}\0{sha}")).is_some();
            }
            if changed {
                self.save(&mut st.1).await?;
            }
            Ok(())
        })
    }
}

/// Scoped session media handle exposing the 4 media primitives (`ingest`, `list`, `read_bytes`, `export`).
#[derive(Clone)]
pub struct MediaHandle {
    pub(crate) inner: Arc<RuntimeInner>,
}

impl MediaHandle {
    pub async fn ingest(&self, input: UserMediaInput) -> MRes<MediaSummary> {
        Ok(ingest_media_into_runtime(&self.inner, input, true)
            .await?
            .summary)
    }
    pub async fn list(&self) -> Vec<MediaSummary> {
        self.inner.session.lock().await.list_media_summaries()
    }
    pub async fn read_bytes(&self, id: &ArtifactId) -> MRes<Arc<[u8]>> {
        let s = self.lookup(id).await?;
        load_stored_media_bytes(&self.inner.media.blob_store, &self.inner.session_id, &s).await
    }
    pub async fn export(&self, id: &ArtifactId, dest: &Path) -> MRes {
        let s = self.lookup(id).await?;
        let k = s
            .blob_key_parsed()?
            .ok_or_else(|| merr("media artifact has no binary blob"))?;
        self.inner
            .media
            .blob_store
            .export_to_path(&self.inner.session_id, &k, dest)
            .await?;
        Ok(())
    }
    async fn lookup(&self, id: &ArtifactId) -> MRes<StoredMediaRef> {
        let found = self.inner.session.lock().await.find_media_artifact(id);
        found.ok_or_else(|| merr(format!("media artifact {id} not found")))
    }
}

pub(crate) async fn ingest_media_into_runtime(
    inner: &RuntimeInner,
    input: UserMediaInput,
    register: bool,
) -> MRes<StoredMediaRef> {
    let mut stored = match &input.source {
        UserMediaSource::Artifact(id) => {
            let found = inner.session.lock().await.find_media_artifact(id);
            let mut f = found.ok_or_else(|| merr(format!("media artifact {id} not found")))?;
            f.summary.label = input.label;
            return Ok(f);
        }
        UserMediaSource::RemoteUrl(url) => {
            let mut s = StoredMediaRef::new(&input, sha256_hex(url.as_bytes()), 0);
            s.remote_url = Some(url.clone());
            inner.media.processor.on_ingest(&s, None)?;
            s
        }
        UserMediaSource::Bytes(b) => {
            let sha = sha256_hex(b);
            let k = format!("media/{sha}.{}", input.mime_type.file_extension());
            let mut s = StoredMediaRef::new(&input, sha, b.len() as u64);
            s.blob_key = Some(k.clone());
            inner.media.processor.on_ingest(&s, Some(b))?;
            inner
                .media
                .blob_store
                .put_bytes(&inner.session_id, &SessionBlobKey::new(k)?, b)
                .await?;
            s
        }
        UserMediaSource::FilePath(p) => {
            let (sha, len, hdr) = hash_file_streaming(p).await?;
            let k = format!("media/{sha}.{}", input.mime_type.file_extension());
            let mut s = StoredMediaRef::new(&input, sha, len);
            s.blob_key = Some(k.clone());
            inner.media.processor.on_ingest(&s, Some(&hdr))?;
            inner
                .media
                .blob_store
                .put_from_path(&inner.session_id, &SessionBlobKey::new(k)?, p)
                .await?;
            s
        }
    };
    stored.summary.artifact_id = Some(ArtifactId::random());
    if register {
        inner
            .session
            .lock()
            .await
            .register_media_artifact(stored.clone());
    }
    Ok(stored)
}

/// Validates and writes model-produced media blobs without mutating session state.
pub(crate) async fn stage_model_output_media(
    inner: &RuntimeInner,
    items: &[ModelMedia],
) -> MRes<Vec<StoredMediaRef>> {
    let mut staged = Vec::with_capacity(items.len());
    for media in items {
        let mime = media.mime_type.clone();
        let mut input = match &media.source {
            ModelMediaSource::InlineBytes { bytes } => {
                UserMediaInput::from_bytes(&media.label, mime, Arc::clone(bytes))?
            }
            ModelMediaSource::RemoteUrl { url } => {
                UserMediaInput::from_remote_url(&media.label, mime, url)?
            }
            ModelMediaSource::ProviderFile { .. } => return Err(merr("provider_file unsupported")),
        };
        input.filename.clone_from(&media.filename);
        (input.width, input.height) = (input.width.or(media.width), input.height.or(media.height));
        (input.duration_ms, input.page_count) = (media.duration_ms, media.page_count);
        staged.push(ingest_media_into_runtime(inner, input, false).await?);
    }
    Ok(staged)
}

async fn ingest_slice(inner: &RuntimeInner, items: &[UserMediaInput]) -> MRes<Vec<StoredMediaRef>> {
    let mut stored = Vec::with_capacity(items.len());
    for item in items {
        stored.push(ingest_media_into_runtime(inner, item.clone(), false).await?);
    }
    Ok(stored)
}

pub(crate) async fn ingest_user_messages(
    inner: &RuntimeInner,
    msgs: &[UserMessageInput],
) -> MRes<Vec<(String, Vec<StoredMediaRef>)>> {
    let mut out = Vec::with_capacity(msgs.len());
    for msg in msgs {
        out.push((
            msg.text().to_owned(),
            ingest_slice(inner, msg.media()).await?,
        ));
    }
    Ok(out)
}

pub(crate) async fn ingest_tool_result_media(
    inner: &RuntimeInner,
    content: &mut crate::tool::ToolResultContent,
) -> MRes {
    if !content.media().is_empty() {
        let ingested = ingest_slice(inner, content.media()).await?;
        content.set_ingested_media(ingested);
    }
    Ok(())
}

async fn hash_file_streaming(path: &Path) -> MRes<(String, u64, Vec<u8>)> {
    let io = |source| SessionStoreError::Io {
        path: path.into(),
        source,
    };
    let mut file = tokio::fs::File::open(path).await.map_err(io)?;
    // Keep the 64 KiB read buffer on the heap so async call chains stay small on worker stacks.
    let (mut hasher, mut buf, mut hdr, mut total) =
        (Sha256::new(), vec![0u8; 64 * 1024], Vec::new(), 0u64);
    loop {
        let n = file.read(&mut buf).await.map_err(io)?;
        if n == 0 {
            break;
        }
        if hdr.len() < 64 {
            hdr.extend_from_slice(&buf[..(64 - hdr.len()).min(n)]);
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let mut hex = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(hex, "{b:02x}");
    }
    Ok((hex, total, hdr))
}

pub(crate) async fn load_stored_media_bytes(
    blobs: &Arc<dyn MediaBlobStore>,
    id: &SessionId,
    m: &StoredMediaRef,
) -> MRes<Arc<[u8]>> {
    if let Some(inline) = &m.inline_bytes {
        return Ok(Arc::clone(inline));
    }
    let key = m
        .blob_key_parsed()?
        .ok_or_else(|| merr("media item has no binary blob"))?;
    let inv = |reason| SessionStoreError::InvalidDocument { path: None, reason };
    let bytes = blobs
        .get_bytes(id, &key)
        .await?
        .ok_or_else(|| inv("referenced session media blob is missing"))?;
    if sha256_hex(&bytes) != m.summary.sha256 {
        return Err(inv("session media blob checksum mismatch").into());
    }
    Ok(Arc::from(bytes))
}

struct Loader(SessionId, Arc<dyn MediaBlobStore>);
impl MediaBytesLoader for Loader {
    fn load_bytes<'a>(&'a self, m: &'a StoredMediaRef) -> Fut<'a, MRes<Arc<[u8]>>> {
        Box::pin(load_stored_media_bytes(&self.1, &self.0, m))
    }
    fn local_path(&self, m: &StoredMediaRef) -> Option<PathBuf> {
        self.1
            .local_path(&self.0, &m.blob_key_parsed().ok().flatten()?)
    }
    fn get_cache_bytes<'a>(&'a self, key: &'a str) -> Fut<'a, MRes<Option<Vec<u8>>>> {
        Box::pin(async move {
            let key = SessionBlobKey::new(key)?;
            Ok(self.1.get_bytes(&self.0, &key).await?)
        })
    }
    fn put_cache_bytes<'a>(&'a self, key: &'a str, bytes: &'a [u8]) -> Fut<'a, MRes> {
        Box::pin(async move {
            let key = SessionBlobKey::new(key)?;
            Ok(self.1.put_bytes(&self.0, &key, bytes).await?)
        })
    }
}

/// Pre-resolved multimodal payload ready for synchronous `ModelRequest` compilation.
#[derive(Debug, Default)]
pub(crate) struct ResolvedMediaItem {
    pub(crate) media: Vec<ModelMedia>,
    pub(crate) notes: Vec<String>,
}

enum Reject {
    Demote(String),
    Err(RuntimeError),
}

impl From<RuntimeError> for Reject {
    fn from(err: RuntimeError) -> Self {
        Self::Err(err)
    }
}

struct ResolveCtx<'a> {
    inner: &'a RuntimeInner,
    loader: Loader,
    caps: &'a MediaCapabilities,
    file_store: Option<&'a Arc<dyn ModelFileStore>>,
    cancel: &'a CancellationToken,
    now_ms: u64,
    inline_b64: u64,
    media_items: u32,
    used_files: Vec<(String, String)>,
}

impl ResolveCtx<'_> {
    fn charge(&mut self, kind: MediaKind, len: Option<u64>, commit: bool) -> Result<(), Reject> {
        let caps = self.caps;
        let next = self.media_items.saturating_add(1);
        if caps.max_media_items_per_request.is_some_and(|n| next > n) {
            return Err(Reject::Demote(format!(
                "media item count exceeds limit ({next})"
            )));
        }
        let mut total = self.inline_b64;
        if let Some(raw) = len {
            let b64 = raw.div_ceil(3).saturating_mul(4);
            if caps.inline_part_limit(kind).is_some_and(|n| b64 > n) {
                return Err(Reject::Demote(format!(
                    "inline media part exceeds limit ({b64} b64 bytes)"
                )));
            }
            total = total.saturating_add(b64);
            if caps.max_inline_request_bytes.is_some_and(|n| total > n) {
                return Err(Reject::Demote(format!(
                    "inline media total exceeds limit ({total} b64 bytes)"
                )));
            }
        }
        if commit {
            (self.media_items, self.inline_b64) = (next, total);
        }
        Ok(())
    }

    async fn upload(
        &mut self,
        fs: &Arc<dyn ModelFileStore>,
        req: ProviderFileUploadRequest,
    ) -> Result<ModelMediaSource, Reject> {
        let sha = req.sha256.clone();
        let cache = &self.inner.media.file_cache;
        let h = match cache.get(&fs.provider_scope(), &sha, self.now_ms).await {
            Some(c) => c,
            None => {
                let h = fs
                    .upload_file(req, self.cancel.clone())
                    .await
                    .map_err(|e| {
                        let msg = format!("provider file upload failed: {e}");
                        let demotable = !matches!(e, ModelError::Cancelled)
                            && matches!(
                                e.kind(),
                                ProviderErrorKind::PayloadTooLarge
                                    | ProviderErrorKind::InvalidRequest
                            );
                        if demotable {
                            Reject::Demote(msg)
                        } else {
                            merr(msg).into()
                        }
                    })?;
                cache.put(&sha, h.clone()).await?;
                h
            }
        };
        self.used_files.push((h.provider_scope.clone(), sha));
        Ok(ModelMediaSource::ProviderFile {
            file_id: h.file_id,
            file_uri: h.file_uri,
            provider_scope: h.provider_scope,
        })
    }

    async fn resolve_one(
        &mut self,
        item: &StoredMediaRef,
        is_historical: bool,
    ) -> Result<(Vec<ModelMedia>, Vec<String>), Reject> {
        let s = &item.summary;
        let native = is_native(item, self.caps);
        let can_upload_via_files_api = self.file_store.is_some_and(|fs| {
            item.remote_url.is_none() && native && fs.supports_media(s.kind, &s.mime_type)
        });
        let files_api_direct_ok = s.kind != MediaKind::Image
            || (s.byte_len <= FILES_API_IMAGE_MAX_BYTES
                && s.width.is_some_and(|w| w <= FILES_API_IMAGE_MAX_SIDE)
                && s.height.is_some_and(|h| h <= FILES_API_IMAGE_MAX_SIDE));
        if can_upload_via_files_api
            && files_api_direct_ok
            && let Some(fs) = self.file_store
        {
            self.charge(s.kind, None, true)?;
            let source = match self.loader.local_path(item) {
                Some(p) => ProviderFileUploadSource::FilePath(p),
                None => ProviderFileUploadSource::Bytes(self.loader.load_bytes(item).await?),
            };
            let req = upload_req(&s.mime_type, &s.filename, s.byte_len, &s.sha256, source);
            let pf = self.upload(fs, req).await?;
            let m = ModelMedia::from_summary(s, pf).map_err(|e| merr(e.to_string()))?;
            return Ok((vec![m], Vec::new()));
        }
        let fast_inline =
            is_historical && item.remote_url.is_none() && !can_upload_via_files_api && native;
        if fast_inline {
            if s.kind == MediaKind::Image {
                self.charge(s.kind, Some(1), false)?;
            } else if s.byte_len > 0 {
                self.charge(s.kind, Some(s.byte_len), false)?;
            }
        }
        let mut effective_caps = *self.caps;
        effective_caps.supports_files_api = can_upload_via_files_api;
        let proc = &self.inner.media.processor;
        let (delivered, extra) = match proc
            .adapt_for_model(item, &self.loader, &effective_caps, self.cancel.clone())
            .await?
        {
            AdaptedMedia::DemoteToArtifact { note } => return Ok((Vec::new(), vec![note])),
            AdaptedMedia::Deliver(media) => (media, None),
            AdaptedMedia::DeliverWithNote { media, note } => (media, Some(note)),
        };
        let mut out = Vec::with_capacity(delivered.len());
        for mut m in delivered {
            match &m.source {
                ModelMediaSource::InlineBytes { bytes } => {
                    if let Some(fs) = self
                        .file_store
                        .filter(|fs| fs.supports_media(m.kind, &m.mime_type))
                    {
                        self.charge(m.kind, None, true)?;
                        let src = ProviderFileUploadSource::Bytes(Arc::clone(bytes));
                        let req = upload_req(&m.mime_type, &m.filename, m.byte_len, &m.sha256, src);
                        m.source = self.upload(fs, req).await?;
                    } else {
                        self.charge(m.kind, Some(bytes.len() as u64), true)?;
                    }
                }
                _ => self.charge(m.kind, None, true)?,
            }
            out.push(m);
        }
        Ok((out, extra.into_iter().collect()))
    }

    async fn resolve_slice(
        &mut self,
        items: &[StoredMediaRef],
        demote_slot: bool,
        is_historical: bool,
    ) -> MRes<ResolvedMediaItem> {
        let mut groups = Vec::with_capacity(items.len());
        for step in 0..items.len() {
            let idx = if is_historical {
                items.len() - 1 - step
            } else {
                step
            };
            let item = &items[idx];
            let saved = (self.inline_b64, self.media_items, self.used_files.len());
            let res = if demote_slot {
                Ok((
                    Vec::new(),
                    vec![media_note(item, MediaDemoteReason::UnsupportedByModel)],
                ))
            } else {
                self.resolve_one(item, is_historical).await
            };
            match res {
                Ok(group) => groups.push(group),
                Err(Reject::Demote(why)) if is_historical => {
                    (self.inline_b64, self.media_items) = (saved.0, saved.1);
                    self.used_files.truncate(saved.2);
                    let note = media_note(item, MediaDemoteReason::OmittedForBudget(&why));
                    groups.push((Vec::new(), vec![note]));
                }
                Err(Reject::Demote(msg)) => return Err(merr(msg)),
                Err(Reject::Err(err)) => return Err(err),
            }
        }
        if is_historical {
            groups.reverse();
        }
        let mut out = ResolvedMediaItem::default();
        for (media, notes) in groups {
            out.media.extend(media);
            out.notes.extend(notes);
        }
        Ok(out)
    }
}

fn upload_req(
    mime: &merry_core::MimeType,
    filename: &Option<String>,
    byte_len: u64,
    sha: &str,
    source: ProviderFileUploadSource,
) -> ProviderFileUploadRequest {
    ProviderFileUploadRequest {
        mime_type: mime.clone(),
        filename: filename.clone(),
        byte_len,
        sha256: sha.to_owned(),
        source,
    }
}

pub(crate) fn transcript_item_media(item: &TranscriptItemSnapshot) -> &[StoredMediaRef] {
    match item {
        TranscriptItemSnapshot::UserMessage { media, .. }
        | TranscriptItemSnapshot::AssistantText { media, .. }
        | TranscriptItemSnapshot::ToolResult { media, .. } => media,
        _ => &[],
    }
}

pub(crate) fn demote_transcript_media(transcript: &[TranscriptItemSnapshot]) -> ResolvedStepMedia {
    let mut resolved = ResolvedStepMedia::default();
    for (idx, item) in transcript.iter().enumerate() {
        let slice = transcript_item_media(item);
        if !slice.is_empty() {
            let notes = slice
                .iter()
                .map(|m| media_note(m, MediaDemoteReason::OmittedForBudget("media budget")))
                .collect();
            resolved.transcript.insert(
                idx,
                ResolvedMediaItem {
                    media: Vec::new(),
                    notes,
                },
            );
        }
    }
    resolved
}

pub(crate) async fn resolve_step_media(
    inner: &RuntimeInner,
    transcript: &[TranscriptItemSnapshot],
    current: &[(String, Vec<StoredMediaRef>)],
    caps: &MediaCapabilities,
    file_store: Option<&Arc<dyn ModelFileStore>>,
    cancel: &CancellationToken,
    demote_historical: bool,
) -> MRes<(ResolvedStepMedia, Vec<(String, String)>)> {
    let loader = Loader(
        inner.session_id.clone(),
        Arc::clone(&inner.media.blob_store),
    );
    let mut ctx = ResolveCtx {
        inner,
        loader,
        caps,
        file_store,
        cancel,
        now_ms: now_epoch_ms(),
        inline_b64: 0,
        media_items: 0,
        used_files: Vec::new(),
    };
    let mut resolved = if demote_historical {
        demote_transcript_media(transcript)
    } else {
        ResolvedStepMedia::default()
    };
    // Resolve current user messages first so active turn media always gets budget priority.
    for (text, media) in current {
        let item = if media.is_empty() {
            ResolvedMediaItem::default()
        } else {
            ctx.resolve_slice(media, false, false).await?
        };
        resolved.current_messages.push((text.clone(), item));
    }
    if !demote_historical {
        let has_mods = !caps.input_modalities.is_empty();
        // Resolve historical transcript newest-first; oldest over-budget items demote gracefully.
        for (idx, item) in transcript.iter().enumerate().rev() {
            let slice = transcript_item_media(item);
            if slice.is_empty() {
                continue;
            }
            let demote_slot = has_mods
                && match item {
                    TranscriptItemSnapshot::AssistantText { .. } => !caps.supports_assistant_media,
                    TranscriptItemSnapshot::ToolResult { .. } => !caps.supports_tool_result_media,
                    _ => false,
                };
            let entry = ctx.resolve_slice(slice, demote_slot, true).await?;
            resolved.transcript.insert(idx, entry);
        }
    }
    Ok((resolved, ctx.used_files))
}
