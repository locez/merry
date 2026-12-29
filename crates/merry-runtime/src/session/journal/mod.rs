//! Append-only session journal.
//!
//! `journal.jsonl` is the only durable session fact. Each save appends one
//! incremental commit of new transcript bodies plus the delta of side state
//! that cannot be derived from them. Prompt projections, the archived-ref
//! manifest, and the in-memory trajectory are rebuilt on load.

mod append;
mod archive;
mod markdown_archive;
mod media;
mod replay;
mod wire;

use super::SessionState;

pub(crate) use self::append::{
    JournalAppendInput, JournalCursor, PreparedJournalAppend, collect_transcript_media_keys,
    collect_unflushed_media_from_items, prepare_journal_append,
};
pub(crate) use self::archive::{
    PreparedArchiveCommit, PreparedJournalRotation, PrunedCompactionSegment,
    list_archived_segment_numbers, prepare_journal_rotation, read_archived_segment_transcript,
    read_archived_tool_output, run_post_commit_rotation_cleanup, write_pre_commit_archive_segment,
};
pub(crate) use self::markdown_archive::civil_utc_from_epoch_secs;
pub(crate) use self::media::{JournalMediaFile, upload_journal_media};
pub(crate) use self::replay::{
    ReplayedJournal, extract_search_snapshot, extract_session_preview, journal_file_has_header,
    session_from_journal,
};
pub use self::replay::{SessionPreview, SessionPreviewMessage, SessionPreviewRole};

#[cfg(test)]
pub(crate) use self::wire::collect_journal_media_keys;

#[cfg(test)]
pub(crate) fn last_commit_json(bytes: &[u8]) -> serde_json::Value {
    let mut chosen = None;
    for line in self::wire::complete_journal_lines(bytes) {
        if !line.is_empty() {
            chosen = Some(line);
        }
    }
    let line = chosen.expect("journal has a commit line");
    serde_json::from_slice(line).expect("journal commit is JSON")
}

impl SessionState {
    pub(crate) fn adopt_journal_cursor(&mut self, cursor: JournalCursor) {
        self.journal_cursor.merge_committed(cursor);
    }

    /// Replaces the tracked cursor after a full journal rotation rewrites `journal.jsonl`.
    pub(crate) fn replace_journal_cursor(&mut self, cursor: JournalCursor) {
        self.journal_cursor = cursor;
    }
}
