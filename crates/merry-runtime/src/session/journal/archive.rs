//! Compaction journal rotation, segmented archive retention, orphan image GC,
//! and on-demand archived tool-output lookup over [`SessionStore`] blobs.

use super::{
    append::encode_pruned_segment_journal,
    markdown_archive::{
        IndexRow, PreparedSegmentMarkdown, parse_index_markdown, render_index_markdown,
    },
    replay::transcript_items_from_segment_journal,
    wire::{collect_journal_media_keys, find_tool_output_in_journal_bytes},
};
use crate::{
    ArchiveConfig, HistoryRetention, SessionBlobKey, SessionBlobPrefix, SessionStore,
    SessionStoreError, SessionTranscriptItem,
    session::{ModelTurnId, transcript::TranscriptItem},
};
use merry_core::{SessionId, ToolCallId, ToolOutput};
use std::collections::{BTreeMap, BTreeSet};

const ARCHIVE_PREFIX: &str = "archive/";
const IMAGES_PREFIX: &str = "images/";
const MEDIA_PREFIX: &str = "media/";
const PDF_PAGES_CACHE_PREFIX: &str = "cache/pdf_pages/";
const IMAGE_CACHE_PREFIX: &str = "cache/images/";
const INDEX_BLOB_KEY: &str = "archive/INDEX.md";

/// Pruned transcript slice produced when a checkpoint compaction evicts turns
/// `<= compacted_through` under `Archive` or `ContextOnly`.
#[derive(Debug)]
pub(crate) struct PrunedCompactionSegment {
    pub(crate) pruned_items: Vec<TranscriptItem>,
    pub(crate) compacted_through: ModelTurnId,
    pub(crate) summary: String,
    pub(crate) time_range: Option<(u64, u64)>,
}

/// Prepared rotation payload executed around the atomic `replace_journal` commit point.
#[derive(Debug)]
pub(crate) struct PreparedJournalRotation {
    pub(crate) session_id: SessionId,
    pub(crate) archive_config: Option<ArchiveConfig>,
    pub(crate) archive_jsonl_bytes: Option<Vec<u8>>,
    pub(crate) markdown: Option<PreparedSegmentMarkdown>,
}

/// Post-commit cleanup handle returned by [`write_pre_commit_archive_segment`].
#[derive(Debug, Default)]
pub(crate) struct PreparedArchiveCommit {
    archive_config: Option<ArchiveConfig>,
    new_index_row: Option<IndexRow>,
    written_keys: Vec<SessionBlobKey>,
}

impl PreparedArchiveCommit {
    /// Best-effort deletes pre-commit archive segment blobs if compaction is
    /// cancelled or fails before the atomic `replace_journal` commit lands.
    pub(crate) async fn cleanup_uncommitted(
        self,
        store: &dyn SessionStore,
        session_id: &SessionId,
    ) {
        for key in self.written_keys.into_iter().rev() {
            if let Err(error) = store.delete_blob(session_id, &key).await {
                tracing::warn!(%session_id, blob_key = %key, %error, "failed to clean up uncommitted archive blob");
            }
        }
    }
}

/// Prepares the optional archive payload (JSONL segment + Markdown document)
/// for a compaction rotation.
pub(crate) fn prepare_journal_rotation(
    session_id: &SessionId,
    pruned: &PrunedCompactionSegment,
    retention: &HistoryRetention,
) -> Result<PreparedJournalRotation, SessionStoreError> {
    let Some(archive_config) = retention.archive_config() else {
        return Ok(PreparedJournalRotation {
            session_id: session_id.clone(),
            archive_config: None,
            archive_jsonl_bytes: None,
            markdown: None,
        });
    };

    let archive_jsonl_bytes = encode_pruned_segment_journal(
        session_id,
        &pruned.pruned_items,
        pruned.compacted_through,
        &pruned.summary,
    )?;
    let markdown = archive_config.export_markdown().then(|| {
        PreparedSegmentMarkdown::build(
            session_id.clone(),
            &pruned.pruned_items,
            pruned.compacted_through.as_u64(),
            &pruned.summary,
            pruned.time_range,
        )
    });

    Ok(PreparedJournalRotation {
        session_id: session_id.clone(),
        archive_config: Some(archive_config),
        archive_jsonl_bytes: Some(archive_jsonl_bytes),
        markdown,
    })
}

/// Performs strictly additive pre-commit archive writes before `replace_journal`.
pub(crate) async fn write_pre_commit_archive_segment(
    store: &dyn SessionStore,
    rotation: &PreparedJournalRotation,
) -> Result<PreparedArchiveCommit, SessionStoreError> {
    let Some(config) = rotation.archive_config else {
        return Ok(PreparedArchiveCommit::default());
    };
    let next = list_archive_segments(store, &rotation.session_id)
        .await?
        .last()
        .map_or(1, |seg| seg.number.saturating_add(1));

    let mut commit = PreparedArchiveCommit {
        archive_config: Some(config),
        ..Default::default()
    };
    if let Some(archive_bytes) = rotation.archive_jsonl_bytes.as_deref() {
        let key = segment_key(next, "jsonl");
        store
            .put_blob(&rotation.session_id, &key, archive_bytes)
            .await?;
        commit.written_keys.push(key);
    }
    if let Some(markdown) = rotation.markdown.as_ref() {
        let doc = markdown.render_document(next);
        let key = segment_key(next, "md");
        if let Err(error) = store
            .put_blob(&rotation.session_id, &key, doc.as_bytes())
            .await
        {
            commit
                .cleanup_uncommitted(store, &rotation.session_id)
                .await;
            return Err(error);
        }
        commit.written_keys.push(key);
        commit.new_index_row = Some(markdown.index_row(next));
    }
    Ok(commit)
}

/// Best-effort post-commit cleanup after `replace_journal`: retention eviction,
/// `archive/INDEX.md` update, and orphan image GC (logs `warn`, never returns `Err`).
pub(crate) async fn run_post_commit_rotation_cleanup(
    store: &dyn SessionStore,
    session_id: &SessionId,
    live_journal_bytes: &[u8],
    archive_commit: PreparedArchiveCommit,
) {
    if let Some(config) = archive_commit.archive_config {
        match enforce_archive_retention(store, session_id, &config).await {
            Ok(surviving) if config.export_markdown() => {
                if let Err(error) = update_index_markdown(
                    store,
                    session_id,
                    archive_commit.new_index_row,
                    &surviving,
                )
                .await
                {
                    tracing::warn!(%session_id, %error, "failed to update archive/INDEX.md");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%session_id, %error, "failed to enforce archive retention")
            }
        }
    }
    if store.supports_blobs()
        && let Err(error) = gc_orphan_media(store, session_id, live_journal_bytes).await
        && !matches!(error, SessionStoreError::Unsupported { .. })
    {
        tracing::warn!(%session_id, %error, "failed to garbage-collect orphan session media");
    }
}

/// Lists surviving archived segment numbers in ascending order (`1, 2, ...`).
pub(crate) async fn list_archived_segment_numbers(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<Vec<u32>, SessionStoreError> {
    let entries = match store
        .list_blobs(session_id, &blob_prefix(ARCHIVE_PREFIX))
        .await
    {
        Ok(entries) => entries,
        Err(SessionStoreError::Unsupported { .. }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut numbers: Vec<u32> = entries
        .iter()
        .filter_map(|e| parse_segment_key(&e.key, ".jsonl"))
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    Ok(numbers)
}

/// Loads one archived `archive/seg_NNNN.jsonl` segment as UI/SDK transcript items.
pub(crate) async fn read_archived_segment_transcript(
    store: &dyn SessionStore,
    session_id: &SessionId,
    segment_number: u32,
) -> Result<Vec<SessionTranscriptItem>, SessionStoreError> {
    let bytes = match store
        .get_blob(session_id, &segment_key(segment_number, "jsonl"))
        .await
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(SessionStoreError::Unsupported { .. }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let items = transcript_items_from_segment_journal(&bytes, store, session_id).await?;
    Ok(items
        .into_iter()
        .filter(|item| !item.is_hidden())
        .map(|item| SessionTranscriptItem::from(item.to_full_snapshot()))
        .collect())
}

/// Scans archived `archive/seg_NNNN.jsonl` blobs newest-first for a pruned tool output.
pub(crate) async fn read_archived_tool_output(
    store: &dyn SessionStore,
    session_id: &SessionId,
    call_id: &ToolCallId,
) -> Result<Option<ToolOutput>, SessionStoreError> {
    for number in list_archived_segment_numbers(store, session_id)
        .await?
        .into_iter()
        .rev()
    {
        let bytes = match store
            .get_blob(session_id, &segment_key(number, "jsonl"))
            .await
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(SessionStoreError::Unsupported { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        if let Some(output) = find_tool_output_in_journal_bytes(&bytes, call_id) {
            return Ok(Some(output));
        }
    }
    Ok(None)
}

#[derive(Debug)]
struct ArchiveSegmentInfo {
    number: u32,
    jsonl_key: SessionBlobKey,
    md_key: Option<SessionBlobKey>,
    total_bytes: u64,
}

async fn list_archive_segments(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<Vec<ArchiveSegmentInfo>, SessionStoreError> {
    let mut jsonl = BTreeMap::new();
    let mut md = BTreeMap::new();
    for e in store
        .list_blobs(session_id, &blob_prefix(ARCHIVE_PREFIX))
        .await?
    {
        if let Some(n) = parse_segment_key(&e.key, ".jsonl") {
            jsonl.insert(n, (e.key, e.size_bytes));
        } else if let Some(n) = parse_segment_key(&e.key, ".md") {
            md.insert(n, (e.key, e.size_bytes));
        }
    }
    Ok(jsonl
        .into_iter()
        .map(|(number, (jsonl_key, j_bytes))| {
            let (md_key, m_bytes) = md.remove(&number).map_or((None, 0), |(k, b)| (Some(k), b));
            ArchiveSegmentInfo {
                number,
                jsonl_key,
                md_key,
                total_bytes: j_bytes.saturating_add(m_bytes),
            }
        })
        .collect())
}

async fn enforce_archive_retention(
    store: &dyn SessionStore,
    session_id: &SessionId,
    config: &ArchiveConfig,
) -> Result<BTreeSet<u32>, SessionStoreError> {
    let segments = list_archive_segments(store, session_id).await?;
    let mut total_bytes: u64 = segments.iter().map(|seg| seg.total_bytes).sum();
    let mut remaining = segments.len();
    let mut evicted = BTreeSet::new();

    for segment in &segments {
        let exceeds_count = config
            .max_segments()
            .is_some_and(|limit| remaining > limit.get());
        let exceeds_bytes = config
            .max_bytes()
            .is_some_and(|limit| total_bytes > limit.get());
        if !exceeds_count && !exceeds_bytes {
            break;
        }
        if let Some(md_key) = segment.md_key.as_ref() {
            store.delete_blob(session_id, md_key).await?;
        }
        store.delete_blob(session_id, &segment.jsonl_key).await?;
        total_bytes = total_bytes.saturating_sub(segment.total_bytes);
        remaining = remaining.saturating_sub(1);
        evicted.insert(segment.number);
    }

    Ok(segments
        .into_iter()
        .filter(|segment| !evicted.contains(&segment.number))
        .map(|segment| segment.number)
        .collect())
}

async fn update_index_markdown(
    store: &dyn SessionStore,
    session_id: &SessionId,
    new_row: Option<IndexRow>,
    surviving_numbers: &BTreeSet<u32>,
) -> Result<(), SessionStoreError> {
    let key = blob_key(INDEX_BLOB_KEY);
    let existing_content = store
        .get_blob(session_id, &key)
        .await?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let mut rows = parse_index_markdown(&existing_content)
        .into_iter()
        .filter(|row| surviving_numbers.contains(&row.segment_number))
        .collect::<Vec<_>>();
    if let Some(row) = new_row
        && surviving_numbers.contains(&row.segment_number)
    {
        rows.retain(|existing| existing.segment_number != row.segment_number);
        rows.push(row);
    }
    rows.sort_by_key(|row| row.segment_number);
    let rendered = render_index_markdown(session_id, &rows);
    store
        .put_blob(session_id, &key, rendered.as_bytes())
        .await?;
    Ok(())
}

async fn gc_orphan_media(
    store: &dyn SessionStore,
    session_id: &SessionId,
    live_journal_bytes: &[u8],
) -> Result<(), SessionStoreError> {
    let mut blobs = store
        .list_blobs(session_id, &blob_prefix(MEDIA_PREFIX))
        .await?;
    blobs.extend(
        store
            .list_blobs(session_id, &blob_prefix(IMAGES_PREFIX))
            .await?,
    );
    let mut cache_blobs = Vec::new();
    for prefix in [PDF_PAGES_CACHE_PREFIX, IMAGE_CACHE_PREFIX] {
        for blob in store.list_blobs(session_id, &blob_prefix(prefix)).await? {
            cache_blobs.push((prefix, blob));
        }
    }
    if blobs.is_empty() && cache_blobs.is_empty() {
        return Ok(());
    }
    let mut referenced = collect_journal_media_keys(live_journal_bytes);
    let segments = match list_archive_segments(store, session_id).await {
        Ok(segments) => segments,
        Err(SessionStoreError::Unsupported { .. }) => Vec::new(),
        Err(error) => return Err(error),
    };
    for segment in segments {
        if let Some(bytes) = store.get_blob(session_id, &segment.jsonl_key).await? {
            referenced.extend(collect_journal_media_keys(&bytes));
        }
    }
    for blob in blobs {
        if !referenced.contains(blob.key.as_str()) {
            store.delete_blob(session_id, &blob.key).await?;
        }
    }
    if !cache_blobs.is_empty() {
        let live_shas: BTreeSet<&str> = referenced
            .iter()
            .filter_map(|key| key.rsplit('/').next()?.split('.').next())
            .collect();
        for (prefix, blob) in cache_blobs {
            let sha = blob
                .key
                .as_str()
                .strip_prefix(prefix)
                .and_then(|name| name.split_once('_').map(|(sha, _)| sha));
            if sha.is_none_or(|sha| !live_shas.contains(sha)) {
                store.delete_blob(session_id, &blob.key).await?;
            }
        }
    }
    Ok(())
}

fn blob_prefix(prefix: &str) -> SessionBlobPrefix {
    SessionBlobPrefix::new(prefix).expect("static blob prefix is valid")
}

fn blob_key(key: impl Into<String>) -> SessionBlobKey {
    SessionBlobKey::new(key).expect("archive blob key is valid")
}

fn segment_key(number: u32, ext: &str) -> SessionBlobKey {
    blob_key(format!("{ARCHIVE_PREFIX}seg_{number:04}.{ext}"))
}

fn parse_segment_key(key: &SessionBlobKey, ext: &str) -> Option<u32> {
    key.as_str()
        .strip_prefix("archive/seg_")?
        .strip_suffix(ext)?
        .parse()
        .ok()
}
