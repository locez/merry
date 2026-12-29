//! One-shot background task completions delivered back into the TUI event loop.

use crate::tui::{
    controller::apply_clipboard_image_completion,
    controller_provider::model_cards,
    input::DraftImage,
    projector::TuiProjector,
    state::{TimelineItem, TuiState},
    user_shell::{LocalShellCapture, UserShellId},
};
use merry::coding::RuntimeAgentError;
use merry::events::ToolOutputStream;

/// Unified one-shot background completion delivered back to the controller loop.
pub(in crate::tui) enum ControllerCompletion {
    AttachedMedia(Result<Vec<DraftImage>, String>),
    PastedMediaOrFallback {
        raw_text: String,
        attachments: Option<Vec<DraftImage>>,
        draft_generation: u64,
    },
    CommandOutput {
        call_id: merry::events::ToolCallId,
        generation: u64,
        result: Result<crate::tui::command_details::CapturedOutput, String>,
    },
    BackgroundTaskOutput {
        process_id: String,
        generation: u64,
        result: Result<
            Box<merry::process::BackgroundReadResult>,
            merry::process::BackgroundProcessLookupError,
        >,
    },
    ArchiveSegment {
        segment: u32,
        result: Result<Vec<merry::events::SessionTranscriptItem>, String>,
    },
    Compaction(Result<Option<merry::CompactionOutcome>, RuntimeAgentError>),
    HandoffDistilled {
        generation: u64,
        result: Result<Option<merry::HandoffDistillOutcome>, String>,
    },
    OpenUrl {
        url: String,
        result: Result<(), String>,
    },
    ModelCardsRefresh(Result<merry_app::model_cards::ModelCardsRefreshOutcome, String>),
    UserShellOutput {
        id: UserShellId,
        stream: ToolOutputStream,
        delta: String,
    },
    UserShellFinished {
        id: UserShellId,
        result: Result<LocalShellCapture, String>,
    },
}

impl ControllerCompletion {
    pub(in crate::tui) fn apply(self, state: &mut TuiState, projector: &mut TuiProjector) -> bool {
        match self {
            Self::AttachedMedia(result) => {
                apply_clipboard_image_completion(result, state);
                true
            }
            Self::PastedMediaOrFallback {
                raw_text,
                attachments,
                draft_generation,
            } => {
                if draft_generation != state.input_draft_generation()
                    || !super::input::can_auto_attach_pasted_media(state)
                {
                    return false;
                }
                match attachments {
                    Some(media) => apply_clipboard_image_completion(Ok(media), state),
                    None => state.insert_input_paste(&raw_text),
                }
                true
            }
            Self::CommandOutput {
                call_id,
                generation,
                result,
            } => {
                if generation == state.command_details_generation() {
                    crate::tui::command_details::apply_output(state, &call_id, result);
                    true
                } else {
                    false
                }
            }
            Self::BackgroundTaskOutput {
                process_id,
                generation,
                result,
            } => state.apply_background_task_inspect_completion(
                &process_id,
                generation,
                result.map(|boxed| *boxed),
            ),
            Self::ArchiveSegment { segment, result } => {
                match result {
                    Ok(transcript_items) => {
                        let items = TuiProjector::project_archived_transcript_items(
                            transcript_items,
                            state,
                        );
                        let shift = state.prepend_archived_segment_items(segment, items);
                        projector.shift_timeline_indices(shift);
                    }
                    Err(error) => {
                        tracing::warn!(
                            segment,
                            error = %error,
                            "failed to load archived session segment for TUI timeline"
                        );
                        state.fail_archive_segment_load(segment);
                    }
                }
                true
            }
            Self::Compaction(result) => {
                match result {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        state.follow_latest();
                        state.push_timeline_item(TimelineItem::LocalCommand {
                            title: "Nothing to compact".to_owned(),
                            body: "Conversation history is already within the retained tail."
                                .to_owned(),
                        });
                    }
                    Err(RuntimeAgentError::RequiresIdle) => {
                        state.follow_latest();
                        state.push_timeline_item(TimelineItem::LocalCommand {
                            title: "Compaction unavailable".to_owned(),
                            body: "Stop the active run before compacting context.".to_owned(),
                        });
                    }
                    Err(_) => {
                        // Runtime compaction failures and cancellations emit RunFailed /
                        // RunCancelled events that TuiProjector already renders.
                    }
                }
                true
            }
            Self::HandoffDistilled { generation, result } => {
                let status_detail = match &result {
                    Ok(Some(outcome)) => format!("ready · {}", outcome.relative_path),
                    Ok(None) => "cancelled".to_owned(),
                    Err(_) => "failed".to_owned(),
                };
                if !state.finish_handoff_distillation(generation, status_detail) {
                    return false;
                }
                match result {
                    Ok(Some(outcome)) => state.open_handoff_preview(outcome),
                    Ok(None) => {}
                    Err(message) => state.show_error_dialog("Handoff failed", message),
                }
                true
            }
            Self::OpenUrl { url, result } => {
                let (message, failed) = crate::tui::links::open_url_feedback(&url, result);
                state.show_clipboard_feedback(message, failed);
                true
            }
            Self::ModelCardsRefresh(result) => {
                model_cards::apply_model_cards_refresh_outcome(result, state);
                true
            }
            Self::UserShellOutput { id, stream, delta } => {
                state.append_user_shell_output(id, stream, &delta)
            }
            Self::UserShellFinished { id, result } => {
                state.finish_user_shell(id, result);
                true
            }
        }
    }
}

pub(in crate::tui) fn apply_controller_completion(
    completion: ControllerCompletion,
    state: &mut TuiState,
    projector: &mut TuiProjector,
    handoff_cancel: &mut Option<tokio_util::sync::CancellationToken>,
) -> bool {
    if let ControllerCompletion::HandoffDistilled { generation, .. } = &completion {
        if *generation != state.handoff_generation() {
            return false;
        }
        *handoff_cancel = None;
    }
    completion.apply(state, projector)
}
