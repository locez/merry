//! Transactional installation of a prepared compaction.

use super::RuntimeInner;
use crate::{
    CitationCompactionInput, HistoryRetention, RuntimeError, SessionStore, SessionStoreError,
    compaction::{ArchiveOnlyCompactionInput, CompactionOutcome},
    events::ActiveStepPermit,
    session::{
        JournalImageFile, PreparedArchiveCommit, PreparedCompactionInstall, SessionState,
        run_post_commit_rotation_cleanup, upload_journal_images, write_pre_commit_archive_segment,
    },
};
use std::{collections::BTreeSet, sync::Arc};
use tokio_util::sync::CancellationToken;

pub(in crate::runtime) async fn install_summary_compaction_transactionally(
    inner: Arc<RuntimeInner>,
    input: CitationCompactionInput,
    summary: &str,
    token: CancellationToken,
    active_permit: ActiveStepPermit,
) -> Result<CompactionOutcome, RuntimeError> {
    let summary = summary.to_owned();
    let retention = inner.persistence.history_retention;
    let can_archive = inner
        .persistence
        .store
        .as_ref()
        .is_some_and(|store| store.supports_blobs());
    if matches!(retention, HistoryRetention::Archive(_))
        && inner.persistence.store.is_some()
        && !can_archive
    {
        tracing::info!(
            session_id = %inner.session_id,
            "session store does not support blobs; keeping compacted history inline in live journal instead of pruning to archive"
        );
    }
    let outcome = install_compaction_transaction(inner, &token, active_permit, move |session| {
        session.prepare_summary_compaction_install_with_retention(
            input,
            &summary,
            &retention,
            can_archive,
        )
    })
    .await?;
    Ok(outcome.expect("prepared summary replacement must carry an outcome"))
}

pub(in crate::runtime) async fn install_archive_only_compaction_transactionally(
    inner: Arc<RuntimeInner>,
    input: ArchiveOnlyCompactionInput,
    token: CancellationToken,
    active_permit: ActiveStepPermit,
) -> Result<(), RuntimeError> {
    let outcome = install_compaction_transaction(inner, &token, active_permit, move |session| {
        session.prepare_archive_only_compaction_install(input)
    })
    .await?;
    debug_assert!(
        outcome.is_none(),
        "prepared archive-only install must not carry an outcome"
    );
    Ok(())
}

async fn install_compaction_transaction(
    inner: Arc<RuntimeInner>,
    token: &CancellationToken,
    active_permit: ActiveStepPermit,
    prepare: impl FnOnce(&SessionState) -> Result<PreparedCompactionInstall, RuntimeError>,
) -> Result<Option<CompactionOutcome>, RuntimeError> {
    let store = inner.persistence.store.clone();
    let mut session = tokio::select! {
        biased;
        () = token.cancelled() => return Err(compaction_cancelled_before_install()),
        session = inner.session.lock() => session,
    };
    if token.is_cancelled() {
        return Err(compaction_cancelled_before_install());
    }

    let prepared = prepare(&session)?;
    let Some(store) = store else {
        if token.is_cancelled() {
            return Err(compaction_cancelled_before_install());
        }
        session.revalidate_prepared_compaction_install(&prepared)?;
        if token.is_cancelled() {
            return Err(compaction_cancelled_before_install());
        }
        return Ok(session.commit_prepared_compaction_install(prepared));
    };

    let pending_images =
        session.pending_images_for_compaction(&prepared, &inner.persistence.history_retention)?;
    drop(session);

    let token = token.clone();
    let trace_token = token.clone();
    let session_id = inner.session_id.clone();
    let commit_task = tokio::spawn(async move {
        let result = commit_compaction_transaction(
            inner,
            store,
            prepared,
            pending_images,
            token,
            active_permit,
        )
        .await;
        if let Err(error) = &result {
            if matches!(error, RuntimeError::SessionStore { .. }) || !trace_token.is_cancelled() {
                tracing::warn!(
                    session_id = %session_id,
                    error = %error,
                    "compaction transaction task failed"
                );
            } else {
                tracing::debug!(
                    session_id = %session_id,
                    error = %error,
                    "compaction transaction task cancelled"
                );
            }
        }
        result
    });
    commit_task
        .await
        .map_err(|error| RuntimeError::CompactionModelStream {
            message: format!("compaction commit task failed: {error}"),
        })?
}

async fn commit_compaction_transaction(
    inner: Arc<RuntimeInner>,
    store: Arc<dyn SessionStore>,
    prepared: PreparedCompactionInstall,
    pending_images: Vec<JournalImageFile>,
    token: CancellationToken,
    _active_permit: ActiveStepPermit,
) -> Result<Option<CompactionOutcome>, RuntimeError> {
    if token.is_cancelled() {
        return Err(compaction_cancelled_before_install());
    }

    // Upload only new content-addressed images outside `session` and `write_lock`.
    let mut uploaded_image_ids = BTreeSet::new();
    if !pending_images.is_empty() {
        upload_journal_images(store.as_ref(), &inner.session_id, &pending_images).await?;
        uploaded_image_ids.extend(pending_images.into_iter().map(|image| image.id));
    }

    #[cfg(test)]
    if let Some(pause) = &inner.persistence.compaction_stage_pause {
        pause.pause_once().await;
    }

    if token.is_cancelled() {
        return Err(compaction_cancelled_before_install());
    }

    // Outer persistence write lock prevents concurrent savepoints / subagent snapshots
    // from interleaving or being overwritten by stale journal encodings.
    let _write_guard = tokio::select! {
        biased;
        () = token.cancelled() => return Err(compaction_cancelled_before_install()),
        guard = inner.persistence.write_lock.lock() => guard,
    };
    if token.is_cancelled() {
        return Err(compaction_cancelled_before_install());
    }

    // Revalidate under `write_lock` and re-encode the live journal bundle from the
    // latest `session` state so concurrent `persisted_subagents` / `topic` updates
    // are preserved verbatim across compaction rotation.
    let (bundle, rotated) = {
        let session = tokio::select! {
            biased;
            () = token.cancelled() => return Err(compaction_cancelled_before_install()),
            session = inner.session.lock() => session,
        };
        if token.is_cancelled() {
            return Err(compaction_cancelled_before_install());
        }
        session.revalidate_prepared_compaction_install(&prepared)?;
        let bundle = session.persistable_bundle_with_compaction(
            &prepared,
            &inner.persistence.history_retention,
            &uploaded_image_ids,
        )?;
        let rotated = bundle.rotation.is_some();
        (bundle, rotated)
    };

    if token.is_cancelled() {
        return Err(compaction_cancelled_before_install());
    }

    // Strictly additive pre-commit archive segment writes (never deletes old segments).
    let archive_commit = match bundle.rotation.as_ref() {
        Some(rotation) => write_pre_commit_archive_segment(store.as_ref(), rotation).await?,
        None => PreparedArchiveCommit::none(),
    };

    if token.is_cancelled() {
        archive_commit
            .cleanup_uncommitted(store.as_ref(), &inner.session_id)
            .await;
        return Err(compaction_cancelled_before_install());
    }

    // Single atomic commit point (`replace_journal` or `append_journal`).
    let mut live_journal_bytes = Vec::new();
    let commit_sync_error = if rotated {
        live_journal_bytes.reserve(bundle.header_bytes.len() + bundle.document_bytes.len());
        live_journal_bytes.extend_from_slice(&bundle.header_bytes);
        live_journal_bytes.extend_from_slice(&bundle.document_bytes);
        match store
            .replace_journal(&inner.session_id, &live_journal_bytes)
            .await
        {
            Ok(()) => None,
            Err(error @ SessionStoreError::CommittedButNotSynced { .. }) => Some(error),
            Err(error) => {
                // Intentionally retain pre-commit archive blobs: a transport/timeout error
                // from `replace_journal` is ambiguous on remote stores and the server may
                // have already committed the pruned journal.
                return Err(error.into());
            }
        }
    } else if !bundle.document_bytes.is_empty() {
        match store
            .append_journal(
                &inner.session_id,
                &bundle.header_bytes,
                &bundle.document_bytes,
            )
            .await
        {
            Ok(()) => None,
            Err(error @ SessionStoreError::CommittedButNotSynced { .. }) => Some(error),
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };

    // Commit landed: install in-memory compaction and adopt/replace cursor before cleanup.
    let cursor = bundle.cursor;
    let search_user_text = bundle.search_user_text;
    let outcome = {
        let mut session = inner.session.lock().await;
        let outcome = session.commit_prepared_compaction_install(prepared);
        if rotated {
            session.replace_journal_cursor(cursor);
        } else {
            session.adopt_journal_cursor(cursor);
        }
        outcome
    };

    // Best-effort post-commit cleanup: failures log `warn` and never return `Err`.
    if rotated {
        run_post_commit_rotation_cleanup(
            store.as_ref(),
            &inner.session_id,
            &live_journal_bytes,
            archive_commit,
        )
        .await;
    }
    if let Some(user_text) = search_user_text.as_deref() {
        store
            .on_user_text_committed(&inner.session_id, user_text)
            .await;
    }

    if let Some(error) = commit_sync_error {
        return Err(error.into());
    }
    Ok(outcome)
}

fn compaction_cancelled_before_install() -> RuntimeError {
    RuntimeError::CompactionModelStream {
        message: "compaction cancelled before checkpoint install".to_owned(),
    }
}
