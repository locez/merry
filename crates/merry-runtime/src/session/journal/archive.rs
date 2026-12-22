//! Compaction journal rotation, segmented archive retention, orphan image GC,
//! and on-demand archived tool-output lookup over [`SessionStore`] blobs.

use super::{
    append::encode_pruned_segment_journal,
    images::is_image_id,
    markdown_archive::{
        IndexRow, PreparedSegmentMarkdown, parse_index_markdown, render_index_markdown,
    },
    replay::transcript_items_from_segment_journal,
    wire::{collect_journal_image_ids, find_tool_output_in_journal_bytes},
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
#[derive(Debug)]
pub(crate) struct PreparedArchiveCommit {
    archive_config: Option<ArchiveConfig>,
    new_index_row: Option<IndexRow>,
    written_jsonl_key: Option<SessionBlobKey>,
    written_md_key: Option<SessionBlobKey>,
}

impl PreparedArchiveCommit {
    pub(crate) const fn none() -> Self {
        Self {
            archive_config: None,
            new_index_row: None,
            written_jsonl_key: None,
            written_md_key: None,
        }
    }

    /// Best-effort deletes pre-commit archive segment blobs if compaction is
    /// cancelled or fails before the atomic `replace_journal` commit lands.
    pub(crate) async fn cleanup_uncommitted(
        self,
        store: &dyn SessionStore,
        session_id: &SessionId,
    ) {
        for key in [self.written_md_key, self.written_jsonl_key]
            .into_iter()
            .flatten()
        {
            if let Err(error) = store.delete_blob(session_id, &key).await {
                tracing::warn!(
                    session_id = %session_id,
                    blob_key = %key,
                    error = %error,
                    "failed to clean up uncommitted pre-commit archive blob"
                );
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

/// Performs strictly additive pre-commit archive writes (`archive/seg_NNNN.jsonl`
/// and optional `archive/seg_NNNN.md`) before `replace_journal`.
///
/// Never deletes old segments or overwrites `archive/INDEX.md` prior to the
/// atomic commit point.
pub(crate) async fn write_pre_commit_archive_segment(
    store: &dyn SessionStore,
    rotation: &PreparedJournalRotation,
) -> Result<PreparedArchiveCommit, SessionStoreError> {
    let Some(config) = rotation.archive_config else {
        return Ok(PreparedArchiveCommit::none());
    };

    let existing_segments = list_archive_segments(store, &rotation.session_id).await?;
    let next_segment = existing_segments
        .last()
        .map_or(1, |seg| seg.number.saturating_add(1));

    let mut written_jsonl_key = None;
    if let Some(archive_bytes) = rotation.archive_jsonl_bytes.as_deref() {
        let key = segment_jsonl_key(next_segment);
        store
            .put_blob(&rotation.session_id, &key, archive_bytes)
            .await?;
        written_jsonl_key = Some(key);
    }

    let mut new_index_row = None;
    let mut written_md_key = None;
    if let Some(markdown) = rotation.markdown.as_ref() {
        let doc = markdown.render_document(next_segment);
        let key = segment_md_key(next_segment);
        if let Err(error) = store
            .put_blob(&rotation.session_id, &key, doc.as_bytes())
            .await
        {
            if let Some(jsonl_key) = written_jsonl_key.as_ref()
                && let Err(cleanup_error) = store.delete_blob(&rotation.session_id, jsonl_key).await
            {
                tracing::warn!(
                    session_id = %rotation.session_id,
                    blob_key = %jsonl_key,
                    error = %cleanup_error,
                    "failed to clean up archive jsonl blob after markdown write error"
                );
            }
            return Err(error);
        }
        written_md_key = Some(key);
        new_index_row = Some(markdown.index_row(next_segment));
    }

    Ok(PreparedArchiveCommit {
        archive_config: Some(config),
        new_index_row,
        written_jsonl_key,
        written_md_key,
    })
}

/// Runs best-effort post-commit cleanup after `replace_journal` has landed:
/// evicts excess old archive segments, rewrites `archive/INDEX.md`, and GCs
/// unreferenced images.
///
/// Failures are logged at `warn` and never propagated as errors to avoid
/// split-brain reporting after the journal commit has already succeeded.
pub(crate) async fn run_post_commit_rotation_cleanup(
    store: &dyn SessionStore,
    session_id: &SessionId,
    live_journal_bytes: &[u8],
    archive_commit: PreparedArchiveCommit,
) {
    if let Some(config) = archive_commit.archive_config {
        match enforce_archive_retention(store, session_id, &config).await {
            Ok(surviving_numbers) => {
                if config.export_markdown()
                    && let Err(error) = update_index_markdown(
                        store,
                        session_id,
                        archive_commit.new_index_row,
                        &surviving_numbers,
                    )
                    .await
                {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %error,
                        "failed to update archive/INDEX.md after compaction rotation"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %error,
                    "failed to enforce archive retention after compaction rotation"
                );
            }
        }
    }

    if store.supports_blobs()
        && let Err(error) = gc_orphan_images(store, session_id, live_journal_bytes).await
        && !matches!(error, SessionStoreError::Unsupported { .. })
    {
        tracing::warn!(
            session_id = %session_id,
            error = %error,
            "failed to garbage-collect orphan session images after rotation"
        );
    }
}

/// Lists surviving archived segment numbers in ascending chronological order (`1, 2, ...`).
///
/// Returns `Ok(Vec::new())` when the store does not support blob operations.
pub(crate) async fn list_archived_segment_numbers(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<Vec<u32>, SessionStoreError> {
    let entries = match store.list_blobs(session_id, &archive_prefix()).await {
        Ok(entries) => entries,
        Err(SessionStoreError::Unsupported { .. }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut numbers = entries
        .iter()
        .filter_map(|entry| parse_segment_jsonl_key(&entry.key))
        .collect::<Vec<_>>();
    numbers.sort_unstable();
    numbers.dedup();
    Ok(numbers)
}

/// Loads one archived `archive/seg_NNNN.jsonl` segment as UI/SDK transcript items
/// for on-demand upward scrollback paging.
///
/// Returns `Ok(Vec::new())` when the segment is absent or blobs are unsupported.
pub(crate) async fn read_archived_segment_transcript(
    store: &dyn SessionStore,
    session_id: &SessionId,
    segment_number: u32,
) -> Result<Vec<SessionTranscriptItem>, SessionStoreError> {
    let key = segment_jsonl_key(segment_number);
    let bytes = match store.get_blob(session_id, &key).await {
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

/// Scans archived `archive/seg_NNNN.jsonl` blobs from newest to oldest to retrieve
/// the full output of a pruned tool call on demand.
///
/// Returns `Ok(None)` when no matching output exists or blobs are unsupported.
pub(crate) async fn read_archived_tool_output(
    store: &dyn SessionStore,
    session_id: &SessionId,
    call_id: &ToolCallId,
) -> Result<Option<ToolOutput>, SessionStoreError> {
    let numbers = list_archived_segment_numbers(store, session_id).await?;
    for number in numbers.into_iter().rev() {
        let key = segment_jsonl_key(number);
        let bytes = match store.get_blob(session_id, &key).await {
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
    let entries = store.list_blobs(session_id, &archive_prefix()).await?;
    let mut jsonl_by_num = BTreeMap::<u32, (SessionBlobKey, u64)>::new();
    let mut md_by_num = BTreeMap::<u32, (SessionBlobKey, u64)>::new();

    for entry in entries {
        if let Some(number) = parse_segment_jsonl_key(&entry.key) {
            jsonl_by_num.insert(number, (entry.key, entry.size_bytes));
        } else if let Some(number) = parse_segment_md_key(&entry.key) {
            md_by_num.insert(number, (entry.key, entry.size_bytes));
        }
    }

    let mut segments = Vec::with_capacity(jsonl_by_num.len());
    for (number, (jsonl_key, jsonl_bytes)) in jsonl_by_num {
        let (md_key, md_bytes) = match md_by_num.remove(&number) {
            Some((key, bytes)) => (Some(key), bytes),
            None => (None, 0),
        };
        segments.push(ArchiveSegmentInfo {
            number,
            jsonl_key,
            md_key,
            total_bytes: jsonl_bytes.saturating_add(md_bytes),
        });
    }
    Ok(segments)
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
    let key = index_md_key();
    let existing_content = match store.get_blob(session_id, &key).await? {
        Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        None => String::new(),
    };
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

async fn gc_orphan_images(
    store: &dyn SessionStore,
    session_id: &SessionId,
    live_journal_bytes: &[u8],
) -> Result<(), SessionStoreError> {
    let image_blobs = store.list_blobs(session_id, &images_prefix()).await?;
    if image_blobs.is_empty() {
        return Ok(());
    }

    let mut referenced = collect_journal_image_ids(live_journal_bytes);
    let segments = match list_archive_segments(store, session_id).await {
        Ok(segments) => segments,
        Err(SessionStoreError::Unsupported { .. }) => Vec::new(),
        Err(error) => return Err(error),
    };
    for segment in segments {
        if let Some(bytes) = store.get_blob(session_id, &segment.jsonl_key).await? {
            referenced.extend(collect_journal_image_ids(&bytes));
        }
    }

    for blob in image_blobs {
        let Some(stem) = blob
            .key
            .as_str()
            .strip_prefix(IMAGES_PREFIX)
            .and_then(|name| name.strip_suffix(".png"))
            .filter(|stem| is_image_id(stem))
        else {
            continue;
        };
        if !referenced.contains(stem) {
            store.delete_blob(session_id, &blob.key).await?;
        }
    }
    Ok(())
}

fn archive_prefix() -> SessionBlobPrefix {
    SessionBlobPrefix::new(ARCHIVE_PREFIX).expect("static archive prefix is valid")
}

fn images_prefix() -> SessionBlobPrefix {
    SessionBlobPrefix::new(IMAGES_PREFIX).expect("static images prefix is valid")
}

fn segment_jsonl_key(number: u32) -> SessionBlobKey {
    SessionBlobKey::new(format!("{ARCHIVE_PREFIX}seg_{number:04}.jsonl"))
        .expect("formatted archive segment jsonl key is valid")
}

fn segment_md_key(number: u32) -> SessionBlobKey {
    SessionBlobKey::new(format!("{ARCHIVE_PREFIX}seg_{number:04}.md"))
        .expect("formatted archive segment md key is valid")
}

fn index_md_key() -> SessionBlobKey {
    SessionBlobKey::new(INDEX_BLOB_KEY).expect("static archive index key is valid")
}

fn parse_segment_jsonl_key(key: &SessionBlobKey) -> Option<u32> {
    let rest = key
        .as_str()
        .strip_prefix("archive/seg_")?
        .strip_suffix(".jsonl")?;
    rest.parse::<u32>().ok()
}

fn parse_segment_md_key(key: &SessionBlobKey) -> Option<u32> {
    let rest = key
        .as_str()
        .strip_prefix("archive/seg_")?
        .strip_suffix(".md")?;
    rest.parse::<u32>().ok()
}
