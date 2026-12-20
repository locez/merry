//! Atomic streaming disk cache for pruned model cards (`$XDG_CACHE_HOME/merry/model-cards.json`).

use super::ModelCardsError;
use merry::providers::ModelCard;
use reqwest::Url;
use serde::{
    Deserialize,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor},
};
use std::{
    borrow::Cow,
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const MODEL_CARDS_CACHE_VERSION: u32 = 1;
static CACHE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CacheMetadata {
    pub(super) etag: Option<String>,
    pub(super) fetched_at_unix_ms: u128,
}

pub(super) enum CacheReadError {
    HeaderMismatch,
    Parse(serde_json::Error),
}

pub(super) fn io_err(operation: &'static str, path: PathBuf, source: io::Error) -> ModelCardsError {
    ModelCardsError::Io {
        operation,
        path,
        source,
    }
}

pub(super) struct StrKeySeed<F>(pub(super) F);

impl<'de, T, F: FnOnce(&str) -> T> DeserializeSeed<'de> for StrKeySeed<F> {
    type Value = T;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<T, D::Error> {
        d.deserialize_str(self)
    }
}

impl<T, F: FnOnce(&str) -> T> Visitor<'_> for StrKeySeed<F> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string key")
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<T, E> {
        Ok((self.0)(value))
    }
}

/// Guard ensuring temporary cache files are removed unless atomically committed.
pub(super) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(super) fn create_for(target: &Path) -> Result<(Self, BufWriter<File>), ModelCardsError> {
        let parent = target.parent().ok_or_else(|| {
            ModelCardsError::Payload(format!(
                "model-cards cache path {} has no parent directory",
                target.display()
            ))
        })?;
        std::fs::create_dir_all(parent)
            .map_err(|err| io_err("create parent directory for", parent.to_path_buf(), err))?;
        let temp_path = parent.join(format!(
            ".model-cards.json.tmp-{}-{}",
            std::process::id(),
            CACHE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let file = File::create(&temp_path)
            .map_err(|err| io_err("create temporary", temp_path.clone(), err))?;
        Ok((
            Self {
                path: Some(temp_path),
            },
            BufWriter::new(file),
        ))
    }

    pub(super) fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    pub(super) fn commit(
        mut self,
        writer: BufWriter<File>,
        target: &Path,
    ) -> Result<(), ModelCardsError> {
        let temp_path = self.path.clone().ok_or_else(|| {
            ModelCardsError::Payload("temporary cache file guard already consumed".to_owned())
        })?;
        let file = writer
            .into_inner()
            .map_err(|err| io_err("write temporary", temp_path.clone(), err.into_error()))?;
        file.sync_all()
            .map_err(|err| io_err("sync temporary", temp_path.clone(), err))?;
        drop(file);
        std::fs::rename(&temp_path, target)
            .map_err(|err| io_err("replace", target.to_path_buf(), err))?;
        self.path = None;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(super) fn write_cache_header<W: Write>(
    writer: &mut W,
    source_url: &str,
    etag: Option<&str>,
    fetched_at_unix_ms: u128,
) -> io::Result<()> {
    write!(
        writer,
        "{{\"version\":{MODEL_CARDS_CACHE_VERSION},\"source_url\":"
    )?;
    serde_json::to_writer(&mut *writer, source_url).map_err(io::Error::other)?;
    if let Some(etag) = etag {
        writer.write_all(b",\"etag\":")?;
        serde_json::to_writer(&mut *writer, etag).map_err(io::Error::other)?;
    }
    write!(
        writer,
        ",\"fetched_at_unix_ms\":{fetched_at_unix_ms},\"providers\":{{"
    )
}

pub(super) fn write_cache_footer<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(b"}}")
}

/// Streams a `model-cards.json` v1 document, validating version, normalized
/// `source_url`, required `fetched_at_unix_ms`, and `deny_unknown_fields`,
/// while delegating `"providers"` to `providers_seed`.
pub(super) fn stream_cache_document<R, P>(
    reader: R,
    expected_source_url: &str,
    providers_seed: P,
) -> Result<CacheMetadata, CacheReadError>
where
    R: Read,
    P: for<'de> DeserializeSeed<'de, Value = ()>,
{
    let normalized_expected = normalize_source_url(expected_source_url);
    let mut header_mismatch = false;
    let mut de = serde_json::Deserializer::from_reader(reader);
    let result = CacheDocumentSeed {
        expected_source_url: normalized_expected.as_ref(),
        providers_seed: Some(providers_seed),
        header_mismatch: &mut header_mismatch,
    }
    .deserialize(&mut de)
    .and_then(|meta| {
        de.end()?;
        Ok(meta)
    });

    if header_mismatch {
        return Err(CacheReadError::HeaderMismatch);
    }
    result.map_err(CacheReadError::Parse)
}

pub(super) async fn load_cache_metadata_async(
    path: PathBuf,
    expected_source_url: String,
) -> Option<CacheMetadata> {
    tokio::task::spawn_blocking(move || load_cache_metadata_sync(&path, &expected_source_url))
        .await
        .ok()
        .flatten()
}

pub(super) fn load_cache_metadata_sync(
    path: &Path,
    expected_source_url: &str,
) -> Option<CacheMetadata> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "ignoring unreadable model-cards cache");
            return None;
        }
    };
    match stream_cache_document(BufReader::new(file), expected_source_url, SkipProvidersSeed) {
        Ok(meta) => Some(meta),
        Err(CacheReadError::HeaderMismatch) => {
            tracing::debug!(
                path = %path.display(),
                "removing stale model-cards cache with changed version or source_url"
            );
            let _ = fs::remove_file(path);
            None
        }
        Err(CacheReadError::Parse(error)) => {
            tracing::debug!(
                path = %path.display(),
                error = %error,
                "removing corrupt model-cards cache"
            );
            let _ = fs::remove_file(path);
            None
        }
    }
}

pub(super) async fn touch_cache_metadata_async(
    path: PathBuf,
    expected_source_url: String,
    effective_etag: Option<String>,
    fetched_at_unix_ms: u128,
) -> Result<(), ModelCardsError> {
    tokio::task::spawn_blocking(move || {
        touch_cache_metadata_sync(
            &path,
            &expected_source_url,
            effective_etag.as_deref(),
            fetched_at_unix_ms,
        )
    })
    .await
    .map_err(|error| ModelCardsError::Payload(format!("cache touch task failed: {error}")))?
}

fn touch_cache_metadata_sync(
    path: &Path,
    expected_source_url: &str,
    effective_etag: Option<&str>,
    fetched_at_unix_ms: u128,
) -> Result<(), ModelCardsError> {
    let old_file = File::open(path).map_err(|err| io_err("read", path.to_path_buf(), err))?;
    let (guard, mut writer) = TempFileGuard::create_for(path)?;
    let temp_path = guard.path().to_path_buf();
    let map_write_err = |err| io_err("write temporary", temp_path.clone(), err);
    write_cache_header(
        &mut writer,
        expected_source_url,
        effective_etag,
        fetched_at_unix_ms,
    )
    .map_err(map_write_err)?;

    let mut write_error: Option<io::Error> = None;
    let res = stream_cache_document(
        BufReader::new(old_file),
        expected_source_url,
        CopyProvidersSeed {
            writer: &mut writer,
            write_error: &mut write_error,
        },
    );
    if let Some(source) = write_error {
        return Err(map_write_err(source));
    }
    match res {
        Ok(_) => {}
        Err(CacheReadError::HeaderMismatch) => {
            let _ = fs::remove_file(path);
            return Err(ModelCardsError::Payload(format!(
                "model-cards cache version or source_url mismatch at {}",
                path.display()
            )));
        }
        Err(CacheReadError::Parse(error)) => {
            let _ = fs::remove_file(path);
            return Err(ModelCardsError::Payload(format!(
                "corrupt model-cards cache at {}: {error}",
                path.display()
            )));
        }
    }

    write_cache_footer(&mut writer).map_err(map_write_err)?;
    guard.commit(writer, path)
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum CacheField {
    Version,
    SourceUrl,
    Etag,
    FetchedAtUnixMs,
    Providers,
}

struct CacheDocumentSeed<'a, P> {
    expected_source_url: &'a str,
    providers_seed: Option<P>,
    header_mismatch: &'a mut bool,
}

impl<'de, P: DeserializeSeed<'de, Value = ()>> DeserializeSeed<'de> for CacheDocumentSeed<'_, P> {
    type Value = CacheMetadata;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<CacheMetadata, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, P: DeserializeSeed<'de, Value = ()>> Visitor<'de> for CacheDocumentSeed<'_, P> {
    type Value = CacheMetadata;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("model-cards cache JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<CacheMetadata, A::Error> {
        let (mut version, mut source_url, mut etag, mut fetched_at, mut seen_providers) =
            (false, false, None, None, false);

        while let Some(field) = map.next_key::<CacheField>()? {
            match field {
                CacheField::Version => {
                    if version {
                        return Err(de::Error::duplicate_field("version"));
                    }
                    if map.next_value::<u32>()? != MODEL_CARDS_CACHE_VERSION {
                        *self.header_mismatch = true;
                        return Err(de::Error::custom("header mismatch"));
                    }
                    version = true;
                }
                CacheField::SourceUrl => {
                    if source_url {
                        return Err(de::Error::duplicate_field("source_url"));
                    }
                    let raw: String = map.next_value()?;
                    if normalize_source_url(&raw).as_ref() != self.expected_source_url {
                        *self.header_mismatch = true;
                        return Err(de::Error::custom("header mismatch"));
                    }
                    source_url = true;
                }
                CacheField::Etag => {
                    if etag.is_some() {
                        return Err(de::Error::duplicate_field("etag"));
                    }
                    etag = Some(map.next_value::<Option<String>>()?);
                }
                CacheField::FetchedAtUnixMs => {
                    if fetched_at.is_some() {
                        return Err(de::Error::duplicate_field("fetched_at_unix_ms"));
                    }
                    fetched_at = Some(map.next_value::<u128>()?);
                }
                CacheField::Providers => {
                    if seen_providers {
                        return Err(de::Error::duplicate_field("providers"));
                    }
                    seen_providers = true;
                    if let Some(seed) = self.providers_seed.take() {
                        map.next_value_seed(seed)?;
                    }
                }
            }
        }

        if !version {
            return Err(de::Error::missing_field("version"));
        }
        if !source_url {
            return Err(de::Error::missing_field("source_url"));
        }
        let fetched_at_unix_ms =
            fetched_at.ok_or_else(|| de::Error::missing_field("fetched_at_unix_ms"))?;
        Ok(CacheMetadata {
            etag: etag.flatten(),
            fetched_at_unix_ms,
        })
    }
}

struct SkipProvidersSeed;

impl<'de> DeserializeSeed<'de> for SkipProvidersSeed {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for SkipProvidersSeed {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("providers JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct CopyProvidersSeed<'a, W> {
    writer: &'a mut W,
    write_error: &'a mut Option<io::Error>,
}

impl<'de, W: Write> DeserializeSeed<'de> for CopyProvidersSeed<'_, W> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, W: Write> Visitor<'de> for CopyProvidersSeed<'_, W> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("providers JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut first = true;
        while let Some(provider_key) = map.next_key::<String>()? {
            if let Err(err) = write_provider_open(self.writer, &provider_key, first) {
                *self.write_error = Some(err);
                return Err(de::Error::custom("write error"));
            }
            first = false;
            map.next_value_seed(CopyModelsSeed {
                writer: self.writer,
                write_error: self.write_error,
            })?;
            if let Err(err) = self.writer.write_all(b"}") {
                *self.write_error = Some(err);
                return Err(de::Error::custom("write error"));
            }
        }
        Ok(())
    }
}

struct CopyModelsSeed<'a, W> {
    writer: &'a mut W,
    write_error: &'a mut Option<io::Error>,
}

impl<'de, W: Write> DeserializeSeed<'de> for CopyModelsSeed<'_, W> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, W: Write> Visitor<'de> for CopyModelsSeed<'_, W> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("provider models JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut first = true;
        while let Some((model_id, card)) = map.next_entry::<String, ModelCard>()? {
            if let Err(err) = write_model_entry(self.writer, &model_id, &card, first) {
                *self.write_error = Some(err);
                return Err(de::Error::custom("write error"));
            }
            first = false;
        }
        Ok(())
    }
}

pub(super) fn write_provider_open<W: Write>(
    writer: &mut W,
    provider_key: &str,
    first: bool,
) -> io::Result<()> {
    if !first {
        writer.write_all(b",")?;
    }
    serde_json::to_writer(&mut *writer, provider_key).map_err(io::Error::other)?;
    writer.write_all(b":{")
}

pub(super) fn write_model_entry<W: Write>(
    writer: &mut W,
    model_id: &str,
    card: &ModelCard,
    first: bool,
) -> io::Result<()> {
    if !first {
        writer.write_all(b",")?;
    }
    serde_json::to_writer(&mut *writer, model_id).map_err(io::Error::other)?;
    writer.write_all(b":")?;
    serde_json::to_writer(&mut *writer, card).map_err(io::Error::other)
}

pub(super) fn normalize_source_url(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    match Url::parse(trimmed) {
        Ok(url) => Cow::Owned(url.to_string()),
        Err(_) => Cow::Borrowed(trimmed),
    }
}

pub(super) fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
