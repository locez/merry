use super::{
    CoalescedTerminalEvent, TUI_REFRESH_INTERVAL, VIRTUAL_REFRESH_INTERVAL,
    coalesce_terminal_events, derive_tui_program_status, drain_background_tasks,
    is_stream_progress_event, needs_high_fps_refresh, needs_refresh, needs_refresh_with_stream,
    refresh_interval_for, settle_stream_event, should_redraw_on_tick,
};
use crate::permission_prompt::PermissionReviewView;
use crate::program_status::{ProgramStatusKind, ProgramStatusReport};
use crate::tui::{
    keymap::Keymap, state::TuiState, terminal::TerminalEvent, text_interaction::MouseInput,
    theme::TuiTheme,
};
use merry::events::{PlanDocument, PlanDocumentStatus, PlanDocumentSummary, PlanId};
use ratatui::layout::Position;
use std::path::PathBuf;
use tokio::{sync::oneshot, task::JoinSet, time};

mod selection_scroll;

#[test]
fn coalesces_wheel_bursts_into_single_notch_without_amplification() {
    let pos = Position::new(10, 5);
    let burst = vec![
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollUp(pos),
    ];
    assert_eq!(
        coalesce_terminal_events(burst, 3),
        vec![CoalescedTerminalEvent::MouseScroll {
            position: pos,
            up: true,
            lines: 3,
        }]
    );

    let four_events = vec![
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollUp(pos),
    ];
    assert_eq!(
        coalesce_terminal_events(four_events, 3),
        vec![CoalescedTerminalEvent::MouseScroll {
            position: pos,
            up: true,
            lines: 4,
        }]
    );

    let cancelling = vec![
        TerminalEvent::MouseScrollUp(pos),
        TerminalEvent::MouseScrollDown(pos),
    ];
    assert!(coalesce_terminal_events(cancelling, 3).is_empty());
}

#[test]
fn coalesces_consecutive_mouse_moves_drags_and_resizes_while_preserving_barriers() {
    let events = vec![
        TerminalEvent::Mouse(MouseInput::Move(Position::new(1, 1))),
        TerminalEvent::Mouse(MouseInput::Move(Position::new(4, 2))),
        TerminalEvent::Mouse(MouseInput::Down(Position::new(1, 2))),
        TerminalEvent::Mouse(MouseInput::Drag(Position::new(2, 2))),
        TerminalEvent::Mouse(MouseInput::Drag(Position::new(5, 3))),
        TerminalEvent::Mouse(MouseInput::Drag(Position::new(9, 4))),
        TerminalEvent::Mouse(MouseInput::Up(Position::new(9, 4))),
        TerminalEvent::Resize,
        TerminalEvent::Resize,
        TerminalEvent::Resize,
    ];
    assert_eq!(
        coalesce_terminal_events(events, 3),
        vec![
            CoalescedTerminalEvent::Event(TerminalEvent::Mouse(MouseInput::Move(Position::new(
                4, 2
            )))),
            CoalescedTerminalEvent::Event(TerminalEvent::Mouse(MouseInput::Down(Position::new(
                1, 2
            )))),
            CoalescedTerminalEvent::Event(TerminalEvent::Mouse(MouseInput::Drag(Position::new(
                9, 4
            )))),
            CoalescedTerminalEvent::Event(TerminalEvent::Mouse(MouseInput::Up(Position::new(
                9, 4
            )))),
            CoalescedTerminalEvent::Event(TerminalEvent::Resize),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn refresh_interval_is_not_reset_by_unrelated_work() {
    let mut refresh_interval = refresh_interval_for(false);
    let first_tick = refresh_interval.tick().await;
    for _ in 0..8 {
        time::advance(TUI_REFRESH_INTERVAL / 5).await;
    }
    assert_eq!(
        refresh_interval.tick().await,
        first_tick + TUI_REFRESH_INTERVAL
    );
    assert_eq!(
        refresh_interval_for(true).period(),
        VIRTUAL_REFRESH_INTERVAL
    );
    assert_eq!(
        refresh_interval_for(true).period(),
        std::time::Duration::from_millis(50)
    );
}

#[tokio::test]
async fn background_shutdown_awaits_completion_and_can_repeat() {
    let mut tasks = JoinSet::new();
    let (sender, mut receiver) = oneshot::channel();
    tasks.spawn(async move {
        tokio::task::yield_now().await;
        sender.send(()).expect("completion remains observed");
    });
    drain_background_tasks(&mut tasks)
        .await
        .expect("task settles");
    assert_eq!(receiver.try_recv(), Ok(()));
    drain_background_tasks(&mut tasks)
        .await
        .expect("repeated shutdown is harmless");
}

#[tokio::test]
async fn background_shutdown_reports_failure_after_awaiting_remaining_tasks() {
    let mut tasks = JoinSet::new();
    let (sender, mut receiver) = oneshot::channel();
    tasks.spawn(async { panic!("injected background task failure") });
    tasks.spawn(async move {
        tokio::task::yield_now().await;
        sender.send(()).expect("completion remains observed");
    });
    assert!(drain_background_tasks(&mut tasks).await.is_err());
    assert_eq!(receiver.try_recv(), Ok(()));
}

#[test]
fn derives_osc7501_program_status_across_run_lifecycle_and_acknowledgement() {
    let mut state = TuiState::new(
        PathBuf::from("/repo"),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    state.project_local_run_start();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::working()
    );

    let mut review =
        PermissionReviewView::from_plain_text("req-1".to_owned(), "details".to_owned());
    review.command = "cargo test --workspace".to_owned();
    state.open_permission_review_view(review);
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            "Approval needed: cargo test --workspace",
        )
    );

    // Closing modal overlays never clears the dedicated permission dock or OSC 7501 status.
    state.close_overlay();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::blocked(
            ProgramStatusKind::Permission,
            "Approval needed: cargo test --workspace",
        )
    );

    state.dismiss_permission_review();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::working()
    );

    // Normal turn completion reports unseen `done` until the user interacts.
    state.set_run_state(merry::events::AgentRunState::WaitingForInput);
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::done()
    );
    state.acknowledge_turn_outcome();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    // Cancelled runs return straight to `idle` rather than reporting `done`.
    state.project_local_run_start();
    state.record_run_cancelled();
    state.set_run_state(merry::events::AgentRunState::WaitingForInput);
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    // Failed runs report `error` with the diagnostic message until acknowledged.
    state.project_local_run_start();
    state.record_run_failed("model_unavailable", "upstream model timeout");
    state.set_run_state(merry::events::AgentRunState::WaitingForInput);
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::error("upstream model timeout")
    );
    state.acknowledge_turn_outcome();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    // Authentication failures report OSC 7501 `blocked(auth)` until acknowledged.
    state.project_local_run_start();
    state.record_run_failed("model_authentication", "ChatGPT re-authentication required");
    state.set_run_state(merry::events::AgentRunState::WaitingForInput);
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::blocked(
            ProgramStatusKind::Auth,
            "ChatGPT re-authentication required",
        )
    );
    state.acknowledge_turn_outcome();
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    // Plan approval takes precedence over idle/completed status.
    let plan_id = PlanId::new("plan-osc").expect("valid plan id");
    state.plan_mut().mark_approval_requested(PlanDocument {
        summary: PlanDocumentSummary {
            id: plan_id,
            title: "OSC plan".to_owned(),
            file_name: "plan-osc.md".to_owned(),
            workspace_path: None,
            status: PlanDocumentStatus::AwaitingApproval,
            created_at_ms: 1,
            updated_at_ms: 2,
            revision: 1,
        },
        content: "# Plan".to_owned(),
    });
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::blocked(ProgramStatusKind::Permission, "Plan ready for review")
    );
}

#[test]
fn handoff_distillation_drives_working_status_and_animation_refresh() {
    let mut state = TuiState::new(
        PathBuf::from("/repo"),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    assert!(!needs_refresh(&state));
    assert!(!needs_high_fps_refresh(&state));
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );

    state.begin_handoff_distillation();
    assert!(needs_refresh(&state));
    assert!(needs_high_fps_refresh(&state));
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::working()
    );

    state.cancel_handoff_distillation();
    assert!(!needs_refresh(&state));
    assert!(!needs_high_fps_refresh(&state));
    assert_eq!(
        derive_tui_program_status(&state),
        ProgramStatusReport::idle()
    );
}

#[test]
fn stream_dirty_flushes_deltas_without_animations_and_fullscreen_modals_never_freeze_subagent_inspect()
 {
    let mut state = TuiState::new(
        PathBuf::from("/repo"),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    )
    .with_animations(false);
    state.set_run_state(merry::events::AgentRunState::RunningModel);

    // Without animations, high-fps is false, yet stream_dirty forces ~15-20Hz tick redraws.
    assert!(!needs_high_fps_refresh(&state));
    assert!(needs_refresh(&state));
    assert!(needs_refresh_with_stream(&state, true));
    assert!(
        !should_redraw_on_tick(&state, false, 2, false, false),
        "idle tick without stream_dirty should stay on ~4Hz cadence"
    );
    assert!(
        should_redraw_on_tick(&state, true, 2, false, false),
        "stream_dirty should flush every 2nd stdio tick (~15Hz) even with animations disabled"
    );
    assert!(
        should_redraw_on_tick(&state, true, 1, false, true),
        "stream_dirty should flush on 20fps virtual terminal ticks"
    );
    // Delta marks stream_dirty while active; terminal event flushes immediately and clears it.
    let mut stream_dirty = false;
    let delta_event = merry::events::RuntimeEvent::AssistantMessageDelta {
        delta: "hi".to_owned(),
        source: merry::events::RuntimeEventSource::new(
            merry::events::SessionId::new("stream-test").unwrap(),
            1,
        ),
    };
    assert!(!settle_stream_event(
        &mut stream_dirty,
        is_stream_progress_event(&delta_event),
        state.is_active_run(),
    ));
    assert!(stream_dirty);
    assert!(settle_stream_event(
        &mut stream_dirty,
        is_stream_progress_event(&merry::events::RuntimeEvent::Closed),
        state.is_active_run(),
    ));
    assert!(
        !stream_dirty,
        "terminal event must flush immediately and clear stream_dirty"
    );

    // Re-enable animations and verify fullscreen modal gating.
    let mut state = state.with_animations(true);
    assert!(needs_high_fps_refresh(&state));

    // PlanView pauses parent background high-fps animation.
    state.plan_mut().upsert_plan(PlanDocument {
        summary: PlanDocumentSummary {
            id: PlanId::new("plan-anim").unwrap(),
            title: "Plan".to_owned(),
            file_name: "plan-anim.md".to_owned(),
            workspace_path: None,
            status: PlanDocumentStatus::Draft,
            created_at_ms: 1,
            updated_at_ms: 2,
            revision: 1,
        },
        content: "# Plan".to_owned(),
    });
    state.open_plan_view(Some(PlanId::new("plan-anim").unwrap()));
    assert!(
        !needs_high_fps_refresh(&state),
        "static PlanView should pause parent background high-fps animations"
    );
    state.close_overlay();
    assert!(needs_high_fps_refresh(&state));

    // HandoffPreview pauses parent background high-fps animation.
    state.open_handoff_preview(merry::HandoffDistillOutcome {
        source_session_id: merry::events::SessionId::new("session-parent-12345678").unwrap(),
        relative_path: ".merry/handoffs/test.md".to_owned(),
        title: "Handoff".to_owned(),
        content: "# Handoff".to_owned(),
    });
    assert!(
        !needs_high_fps_refresh(&state),
        "static HandoffPreview should pause parent background high-fps animations"
    );
    state.close_overlay();

    // SubagentInspect MUST NEVER freeze high-fps animation — even when the
    // parent run is Idle and only the inspected subagent is active.
    state.set_run_state(merry::events::AgentRunState::WaitingForInput);
    assert!(!state.is_active_run());
    state.upsert_subagent(crate::tui::state::SubagentUpdate {
        agent_id: "child-1".to_owned(),
        task_id: "task-1".to_owned(),
        display_name: Some("explorer".to_owned()),
        role: None,
        crew_timeline_index: None,
        phase: crate::tui::subagent_view::SubagentPhase::Running,
        summary: "reading".to_owned(),
        changed_paths: None,
        diagnostic: None,
    });
    state.open_subagent_inspect(Some("child-1"));
    assert!(
        needs_high_fps_refresh(&state),
        "Overlay::SubagentInspect must never freeze live child animations when parent is Idle"
    );
}

#[tokio::test]
async fn background_task_inspect_dedups_ticks_bumps_on_explicit_and_drops_stale_on_close() {
    use super::{ControllerCompletion, apply_controller_completion, spawn_background_task_read};
    use crate::tui::{overlay::Overlay, projector::TuiProjector};
    use merry::process::{
        BackgroundProcessControl, BackgroundProcessFuture, BackgroundProcessId,
        BackgroundProcessLookupError, BackgroundProcessState, BackgroundProcessStop,
        BackgroundProcessSummary, BackgroundReadQuery, BackgroundReadRange, BackgroundReadResult,
        BackgroundReadStream, BackgroundStreamWindow,
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    type Gate = oneshot::Receiver<Result<BackgroundReadResult, BackgroundProcessLookupError>>;

    struct GatedBackgroundControl {
        gates: Mutex<VecDeque<Gate>>,
        queries: Mutex<Vec<BackgroundReadQuery>>,
    }

    impl BackgroundProcessControl for GatedBackgroundControl {
        fn list(&self) -> Vec<BackgroundProcessSummary> {
            Vec::new()
        }

        fn read_window<'a>(
            &'a self,
            id: &'a BackgroundProcessId,
            query: BackgroundReadQuery,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> BackgroundProcessFuture<'a, Result<BackgroundReadResult, BackgroundProcessLookupError>>
        {
            self.queries.lock().expect("queries lock").push(query);
            let gate = self.gates.lock().expect("gates lock").pop_front();
            let id = id.clone();
            Box::pin(async move {
                match gate {
                    Some(rx) => rx
                        .await
                        .unwrap_or_else(|_| Err(BackgroundProcessLookupError::new(id, Vec::new()))),
                    None => Err(BackgroundProcessLookupError::new(id, Vec::new())),
                }
            })
        }

        fn stop(
            &self,
            id: &BackgroundProcessId,
        ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError> {
            let summary = BackgroundProcessSummary::new(
                id.clone(),
                "cargo test",
                None,
                BackgroundProcessState::Killed,
            );
            Ok(BackgroundProcessStop::new(summary, true))
        }
    }

    fn read_result(id: &str, text: &str, running: bool) -> BackgroundReadResult {
        let state = if running {
            BackgroundProcessState::Running { pid: 99 }
        } else {
            BackgroundProcessState::Killed
        };
        let bytes = u64::try_from(text.len()).unwrap_or(0);
        BackgroundReadResult {
            summary: BackgroundProcessSummary::new(
                BackgroundProcessId::new(id).unwrap(),
                "cargo test",
                Some(".".to_owned()),
                state,
            )
            .with_output_bytes(bytes, 0),
            stdout: BackgroundStreamWindow {
                next_offset: bytes,
                total_bytes: bytes,
                text: text.to_owned(),
                ..BackgroundStreamWindow::default()
            },
            stderr: BackgroundStreamWindow::default(),
            waited_ms: 0,
        }
    }

    let (tx1, rx1) = oneshot::channel();
    let (tx2, rx2) = oneshot::channel();
    let (tx3, rx3) = oneshot::channel();
    let (tx4, rx4) = oneshot::channel();
    let control = Arc::new(GatedBackgroundControl {
        gates: Mutex::new(VecDeque::from([rx1, rx2, rx3, rx4])),
        queries: Mutex::new(Vec::new()),
    });
    let runtime =
        merry::runtime::Runtime::builder(merry::events::SessionId::new("bg-inspect-gen").unwrap())
            .background_process_control(Arc::clone(&control) as Arc<dyn BackgroundProcessControl>)
            .build()
            .expect("runtime builds");
    let handle = merry::coding::CodingSessionHandle::from_runtime(runtime);

    let mut state = TuiState::new(
        PathBuf::from("/repo"),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let mut handoff_cancel = None;
    let (completion_tx, mut completion_rx) = mpsc::channel::<ControllerCompletion>(8);
    let mut tasks = JoinSet::new();

    // Opening modal + dispatching explicit read bumps generation ONCE (no double bump).
    state.open_background_task_inspect("bg-1".to_owned());
    assert_eq!(state.bg_inspect_generation(), 0);
    assert!(spawn_background_task_read(
        handle.clone(),
        &mut state,
        "bg-1".to_owned(),
        true,
        &completion_tx,
        &mut tasks,
    ));
    assert_eq!(state.bg_inspect_generation(), 1);
    assert!(state.bg_inspect_in_flight());
    assert_eq!(tasks.len(), 1);

    // Periodic tick while in-flight is skipped (deduped).
    assert!(!spawn_background_task_read(
        handle.clone(),
        &mut state,
        "bg-1".to_owned(),
        false,
        &completion_tx,
        &mut tasks,
    ));
    assert_eq!(state.bg_inspect_generation(), 1);
    assert_eq!(tasks.len(), 1);

    // Explicit R/X bumps generation to 2 and dispatches immediately even while gen 1 is in flight.
    assert!(spawn_background_task_read(
        handle.clone(),
        &mut state,
        "bg-1".to_owned(),
        true,
        &completion_tx,
        &mut tasks,
    ));
    assert_eq!(state.bg_inspect_generation(), 2);
    assert_eq!(tasks.len(), 2);

    // Stale gen 1 reply arrives first -> dropped without redraw or clearing in_flight!
    tx1.send(Ok(read_result("bg-1", "stale-v1\n", true))).ok();
    let stale = completion_rx.recv().await.expect("gen 1 completion");
    assert!(!apply_controller_completion(
        stale,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert!(state.bg_inspect_in_flight());
    let Some(Overlay::BackgroundTaskInspect(inspector)) = state.overlay() else {
        panic!("modal still open");
    };
    assert!(inspector.output().is_none());

    // Current gen 2 reply applies and clears in_flight.
    tx2.send(Ok(read_result("bg-1", "fresh-v2\n", true))).ok();
    let fresh = completion_rx.recv().await.expect("gen 2 completion");
    assert!(apply_controller_completion(
        fresh,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert!(!state.bg_inspect_in_flight());
    let Some(Overlay::BackgroundTaskInspect(inspector)) = state.overlay() else {
        panic!("modal still open");
    };
    assert_eq!(
        inspector.output().map(|out| out.stdout.text.as_str()),
        Some("fresh-v2\n")
    );

    // Verify stateless Tail query shape (`64 KiB`).
    {
        let queries = control.queries.lock().expect("queries lock");
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].stream, BackgroundReadStream::Both);
        assert_eq!(queries[0].range, BackgroundReadRange::Tail);
        assert_eq!(queries[0].max_bytes, 64 * 1024);
    }

    // Next periodic tick dispatches once in_flight is false; closing modal invalidates it
    // so late reply causes zero spurious redraw.
    assert!(spawn_background_task_read(
        handle.clone(),
        &mut state,
        "bg-1".to_owned(),
        false,
        &completion_tx,
        &mut tasks,
    ));
    assert_eq!(state.bg_inspect_generation(), 2);
    assert!(state.bg_inspect_in_flight());

    state.close_overlay();
    assert_eq!(state.bg_inspect_generation(), 3);
    assert!(!state.bg_inspect_in_flight());

    tx3.send(Ok(read_result("bg-1", "late-after-close\n", true)))
        .ok();
    let late_close = completion_rx.recv().await.expect("late completion");
    assert!(!apply_controller_completion(
        late_close,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));

    // Verify back_overlay() and open_root_overlay() (via open_command_palette()) also invalidate.
    state.open_background_task_inspect("bg-1".to_owned());
    assert!(spawn_background_task_read(
        handle,
        &mut state,
        "bg-1".to_owned(),
        true,
        &completion_tx,
        &mut tasks,
    ));
    assert_eq!(state.bg_inspect_generation(), 4);
    assert!(state.bg_inspect_in_flight());
    state.back_overlay();
    assert_eq!(state.bg_inspect_generation(), 5);
    assert!(!state.bg_inspect_in_flight());

    tx4.send(Ok(read_result("bg-1", "late-after-back\n", false)))
        .ok();
    let late_back = completion_rx.recv().await.expect("late back completion");
    assert!(!apply_controller_completion(
        late_back,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));

    state.open_background_task_inspect("bg-1".to_owned());
    assert_eq!(state.begin_background_task_inspect_read(true), Some(6));
    assert!(state.bg_inspect_in_flight());
    state.open_command_palette();
    assert_eq!(state.bg_inspect_generation(), 7);
    assert!(!state.bg_inspect_in_flight());

    drain_background_tasks(&mut tasks)
        .await
        .expect("tasks drain cleanly");
}

#[tokio::test]
async fn pasted_media_paths_attach_existing_files_fallback_on_missing_and_slash_attach_supports_file_uris()
 {
    use super::{
        ControllerCompletion, ControllerEffect, apply_controller_completion, handle_key_action,
        handle_paste_event, spawn_attach_file, spawn_attach_pasted_paths,
    };
    use crate::tui::{keymap::KeyAction, projector::TuiProjector};
    use tokio::sync::mpsc;

    let temp = tempfile::tempdir().expect("tempdir");
    let pdf = temp.path().join("my report.pdf");
    let mp3 = temp.path().join("voice.mp3");
    let mp4 = temp.path().join("clip.mp4");
    std::fs::write(&pdf, b"%PDF-1.4\n").expect("write pdf");
    std::fs::write(&mp3, b"ID3\x04\0\0\0\0\0\0").expect("write mp3");
    std::fs::write(&mp4, b"\0\0\0\x18ftypmp42").expect("write mp4");

    let mut state = TuiState::new(
        temp.path().to_path_buf(),
        "gpt-test".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut projector = TuiProjector::default();
    let mut handoff_cancel = None;
    let (tx, mut rx) = mpsc::channel::<ControllerCompletion>(8);
    let mut tasks = JoinSet::new();

    let spawn_paste = |paste: &str, state: &mut TuiState, tasks: &mut JoinSet<()>| {
        let effect = handle_paste_event(paste, state);
        let ControllerEffect::AttachPastedPaths {
            raw_text,
            paths,
            draft_generation,
        } = effect
        else {
            panic!("expected AttachPastedPaths for {paste:?}, got {effect:?}");
        };
        spawn_attach_pasted_paths(
            raw_text,
            paths,
            draft_generation,
            state.workspace_root().to_path_buf(),
            tx.clone(),
            tasks,
        );
    };

    // Drag-and-drop / paste of existing PDF, Audio, Video attaches all three chips.
    let paste = format!("'{}' ./voice.mp3 ./clip.mp4", pdf.display());
    spawn_paste(&paste, &mut state, &mut tasks);
    let completion = rx.recv().await.expect("paste completion");
    assert!(apply_controller_completion(
        completion,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert_eq!(
        state.input_text(),
        "[PDF: my report.pdf] [Audio: voice.mp3] [Video: clip.mp4]"
    );
    assert!(state.timeline().is_empty());
    let submission = state
        .take_input_for_submit()
        .expect("media-only draft submits");
    assert_eq!(submission.images.len(), 3);
    assert_eq!(submission.images[0].mime_type().as_str(), "application/pdf");
    assert_eq!(submission.images[1].mime_type().as_str(), "audio/mpeg");
    assert_eq!(submission.images[2].mime_type().as_str(), "video/mp4");

    // Pasting a non-existent `.pdf` path falls back to inserting raw text with zero diagnostic.
    let missing_paste = "/nonexistent/merry-missing-file.pdf";
    spawn_paste(missing_paste, &mut state, &mut tasks);
    let fallback = rx.recv().await.expect("fallback completion");
    assert!(apply_controller_completion(
        fallback,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert_eq!(state.input_text(), missing_paste);
    assert!(state.timeline().is_empty());

    // Stale async paste completions are dropped when draft is submitted, an overlay opens,
    // or shell mode starts while `spawn_blocking` is in flight.
    state.clear_input();
    state.insert_input_str("send now");
    spawn_paste("./voice.mp3", &mut state, &mut tasks);
    let stale_after_submit = rx.recv().await.expect("stale submit completion");
    assert!(state.take_input_for_submit().is_some());
    assert!(!apply_controller_completion(
        stale_after_submit,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert_eq!(state.input_text(), "");

    spawn_paste("./voice.mp3", &mut state, &mut tasks);
    let stale_while_overlay = rx.recv().await.expect("stale overlay completion");
    state.open_command_palette();
    assert!(!apply_controller_completion(
        stale_while_overlay,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert_eq!(state.input_text(), "");
    state.close_overlay();

    spawn_paste("./voice.mp3", &mut state, &mut tasks);
    let stale_while_shell = rx.recv().await.expect("stale shell completion");
    state.enter_shell_mode();
    assert!(!apply_controller_completion(
        stale_while_shell,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert!(state.is_shell_mode());
    assert_eq!(state.input_text(), "");
    state.exit_shell_mode();

    // `/attach file:///...` with percent-encoded space resolves cleanly end-to-end.
    state.clear_input();
    let slash_path = pdf.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    let pdf_uri = if slash_path.starts_with('/') {
        format!("file://{slash_path}")
    } else {
        format!("file:///{slash_path}")
    };
    state.insert_input_str(&format!("/attach {pdf_uri}"));
    let ControllerEffect::AttachFile(arg) = handle_key_action(KeyAction::Submit, &mut state) else {
        panic!("expected AttachFile effect from /attach");
    };
    spawn_attach_file(arg, state.workspace_root().to_path_buf(), tx, &mut tasks);
    let attached = rx.recv().await.expect("attach completion");
    assert!(apply_controller_completion(
        attached,
        &mut state,
        &mut projector,
        &mut handoff_cancel,
    ));
    assert_eq!(state.input_text(), "[PDF: my report.pdf]");
    assert!(state.timeline().is_empty());

    drain_background_tasks(&mut tasks)
        .await
        .expect("tasks drain cleanly");
}
