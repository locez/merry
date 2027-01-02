//! End-to-end runtime + virtual-terminal (`TerminalSession::enter_virtual` +
//! `run_controller`) tests for Slice 2b fractal drilldown, descendant rollup,
//! stale `subagent_live_stream` clearing/rebinding, `Enter` steer, and `Ctrl+C` cancel.

use super::*;
use crate::testing::{process_tool_call, workspace_tool_call};
use crate::tui::{
    controller::{
        ControllerHost, run_controller,
        subagent_effects::{
            SubagentLiveStream, dispatch_cancel_subagent, dispatch_refresh_subagents,
            dispatch_send_subagent_message,
        },
    },
    input_history_store::InputHistoryStore,
    keymap::Keymap,
    preferences::{TuiPreferences, TuiPreferencesStore},
    state::TuiState,
    terminal::TerminalSession,
    theme::TuiTheme,
    virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
};
use futures_util::stream;
use merry::events::{ProviderName, RuntimeEvent, UserMessageInput};
use merry::process::{
    ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
};
use merry::providers::{
    ModelCapabilities, ModelError, ModelEvent, ModelEventStream, ModelProvider,
    ModelProviderFuture, ModelRequest, ModelStreamContext,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Deterministic prompt-routed provider driving a real 2-level fractal tree:
/// - Root (`LAUNCH_FRACTAL_TREE`) -> spawns `agent-1` (`wait: "all"`) -> `ROOT_FRACTAL_COMPLETE`
/// - `agent-1` (`D1_LEAD_TASK`) -> spawns `agent-1.1` + `agent-1.2` (`wait: "all"`) -> `D1_LEAD_COMPLETE`
/// - `agent-1.1` (`D2_STEER_WORKER`) -> runs gated process -> on `STEER_D2_MSG` replies `D2_STEERED_LIVE_REPLY`
/// - `agent-1.2` (`D2_CANCEL_WORKER`) -> runs cancellable gated process
struct FractalMockProvider {
    name: ProviderName,
    capabilities: ModelCapabilities,
}

impl FractalMockProvider {
    fn new() -> Self {
        Self {
            name: ProviderName::new("fractal-mock-provider").expect("provider name"),
            capabilities: ModelCapabilities::new(true, true, false, true, None, None)
                .expect("capabilities"),
        }
    }
}

impl ModelProvider for FractalMockProvider {
    fn name(&self) -> &ProviderName {
        &self.name
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    fn stream_model<'a>(
        &'a self,
        request: ModelRequest,
        _context: ModelStreamContext,
    ) -> ModelProviderFuture<'a, Result<ModelEventStream, ModelError>> {
        Box::pin(async move {
            let messages = request.messages();
            let all_text = messages
                .iter()
                .map(|m| m.content().as_text())
                .collect::<Vec<_>>()
                .join("\n");
            let has_tool_result =
                !request.continuations().is_empty() || !request.batch_continuations().is_empty();

            let events: Vec<Result<ModelEvent, ModelError>> = if all_text
                .contains("D2_STEER_WORKER")
            {
                if all_text.contains("STEER_D2_MSG") {
                    text_completed_step("D2_STEERED_LIVE_REPLY")
                } else if !has_tool_result {
                    vec![Ok(process_tool_call(
                        "call-d2-steer-gate",
                        &["echo", "D2_STEER_GATE"],
                        Some("."),
                    )
                    .expect("tool call"))]
                } else {
                    text_completed_step("D2_STEER_DEFAULT_DONE")
                }
            } else if all_text.contains("D2_CANCEL_WORKER") {
                if !has_tool_result {
                    vec![Ok(process_tool_call(
                        "call-d2-cancel-gate",
                        &["echo", "D2_CANCEL_GATE"],
                        Some("."),
                    )
                    .expect("tool call"))]
                } else {
                    text_completed_step("D2_CANCEL_DEFAULT_DONE")
                }
            } else if all_text.contains("D1_LEAD_TASK") {
                if !has_tool_result {
                    vec![Ok(workspace_tool_call(
                            "call-d1-spawn",
                            "spawn_subagents",
                            [
                                (
                                    "tasks",
                                    json!([
                                        { "task": "D2_STEER_WORKER", "name": "worker-a", "role": "coder" },
                                        { "task": "D2_CANCEL_WORKER", "name": "worker-b", "role": "coder" }
                                    ]),
                                ),
                                ("wait", json!("all")),
                            ],
                        )
                        .expect("spawn call"))]
                } else {
                    text_completed_step("D1_LEAD_COMPLETE")
                }
            } else if all_text.contains("LAUNCH_FRACTAL_TREE") {
                if !has_tool_result {
                    vec![Ok(workspace_tool_call(
                            "call-root-spawn",
                            "spawn_subagents",
                            [
                                (
                                    "tasks",
                                    json!([{ "task": "D1_LEAD_TASK", "name": "lead-1", "role": "coder" }]),
                                ),
                                ("wait", json!("all")),
                            ],
                        )
                        .expect("spawn call"))]
                } else {
                    text_completed_step("ROOT_FRACTAL_COMPLETE")
                }
            } else {
                text_completed_step("UNEXPECTED_PROMPT")
            };

            Ok(Box::pin(stream::iter(events)) as ModelEventStream)
        })
    }
}

/// Gated process runner that deterministically pauses `agent-1.1` (until released)
/// and `agent-1.2` (until cancelled or released).
struct FractalGateRunner {
    steer_entered: Arc<Notify>,
    steer_release: Arc<Notify>,
    cancel_entered: Arc<Notify>,
    cancel_release: Arc<Notify>,
}

impl FractalGateRunner {
    fn new() -> Self {
        Self {
            steer_entered: Arc::new(Notify::new()),
            steer_release: Arc::new(Notify::new()),
            cancel_entered: Arc::new(Notify::new()),
            cancel_release: Arc::new(Notify::new()),
        }
    }
}

impl ProcessRunner for FractalGateRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        let cmd = intent.argv().join(" ");
        let (entered, release) = if cmd.contains("D2_STEER_GATE") {
            (
                Arc::clone(&self.steer_entered),
                Arc::clone(&self.steer_release),
            )
        } else {
            (
                Arc::clone(&self.cancel_entered),
                Arc::clone(&self.cancel_release),
            )
        };
        Box::pin(async move {
            entered.notify_waiters();
            tokio::select! {
                _ = context.cancellation_token().cancelled() => {
                    return Err(ProcessRunnerError::Cancelled);
                }
                _ = release.notified() => {}
            }
            Ok(ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                format!("released:{cmd}\n"),
                false,
                String::new(),
                false,
            )
            .expect("valid process output"))
        })
    }
}

async fn start_fractal_tui_session(
    workspace: &std::path::Path,
    state_dir: &std::path::Path,
    runner: Arc<FractalGateRunner>,
) -> TuiRuntimeSession {
    start_configured_tui_session(
        workspace,
        state_dir,
        Arc::new(FractalMockProvider::new()),
        TuiProcessConfig::from_runner(runner),
        |cfg| {
            cfg.with_permission_mode(PermissionMode::AlwaysApprove)
                .without_durable_memory()
        },
        &TuiPreferences::default(),
    )
    .await
}

async fn wait_for_tree_with_two_active_grandchildren(session: &mut TuiRuntimeSession) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(tree) = session.handle().subagent_tree_snapshot().await
                && let Some(lead) = tree.iter().find(|v| v.agent_id.as_str() == "agent-1")
                && lead.children.len() == 2
                && lead.active_children == 2
            {
                return;
            }
            if session.subagent_activity.changed().await.is_err() {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .expect("timed out waiting for agent-1 with 2 active depth-2 children");
}

#[tokio::test]
async fn refresh_subagents_clears_stale_live_stream_on_switch_and_none_inspect_and_rebinds_live_events()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let runner = Arc::new(FractalGateRunner::new());
    let mut session = start_fractal_tui_session(&workspace, &state_dir, Arc::clone(&runner)).await;

    let steer_entered = runner.steer_entered.notified();
    let cancel_entered = runner.cancel_entered.notified();
    tokio::pin!(steer_entered);
    tokio::pin!(cancel_entered);
    steer_entered.as_mut().enable();
    cancel_entered.as_mut().enable();

    session
        .submit_message(
            UserMessageInput::text_only("LAUNCH_FRACTAL_TREE").expect("msg"),
            "LAUNCH_FRACTAL_TREE",
        )
        .await
        .expect("submit");

    tokio::time::timeout(TEST_TIMEOUT, steer_entered)
        .await
        .expect("agent-1.1 entered gate");
    tokio::time::timeout(TEST_TIMEOUT, cancel_entered)
        .await
        .expect("agent-1.2 entered gate");
    wait_for_tree_with_two_active_grandchildren(&mut session).await;

    let mut state = TuiState::new(
        workspace.clone(),
        "debug-model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let mut live_stream: Option<SubagentLiveStream> = None;

    // 1. Open agent-1 -> RefreshSubagents binds live_stream to `agent-1` and populates rollups.
    state.open_subagent_inspect(Some("agent-1"));
    dispatch_refresh_subagents(&session, &mut state, &mut live_stream).await;
    assert_eq!(state.subagents().len(), 1);
    assert_eq!(
        state.subagent_by_id("agent-1").unwrap().descendants.active,
        2
    );
    assert_eq!(
        live_stream.as_ref().map(|(id, _)| id.as_str()),
        Some("agent-1")
    );

    // 2. Drill into `agent-1.1` -> RefreshSubagents clears old `agent-1` stream FIRST and rebinds to `agent-1.1`.
    state.drill_into_subagent_inspect("agent-1.1");
    dispatch_refresh_subagents(&session, &mut state, &mut live_stream).await;
    assert_eq!(
        live_stream.as_ref().map(|(id, _)| id.as_str()),
        Some("agent-1.1")
    );

    // 3. Steer `agent-1.1` via recursive facade and release its gate -> rebound live stream receives `D2_STEERED_LIVE_REPLY`!
    dispatch_send_subagent_message(
        &session,
        &mut state,
        "agent-1.1".to_owned(),
        "STEER_D2_MSG".to_owned(),
        &mut live_stream,
    )
    .await;
    runner.steer_release.notify_waiters();

    let mut saw_d2_live_reply = false;
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (_, rx) = live_stream.as_mut().expect("bound to agent-1.1");
        while let Ok(event) = rx.recv().await {
            if matches!(
                &event,
                RuntimeEvent::AssistantMessage { text, .. } if text.contains("D2_STEERED_LIVE_REPLY")
            ) {
                saw_d2_live_reply = true;
                break;
            }
        }
    })
    .await
    .expect("rebound agent-1.1 live stream must deliver steered reply");
    assert!(saw_d2_live_reply);

    // 4. Cancel `agent-1.2` via recursive facade -> cancels cleanly.
    dispatch_cancel_subagent(&session, &mut state, "agent-1.2".to_owned()).await;

    // 5. Pop back to `agent-1` -> RefreshSubagents clears `agent-1.1` stream and rebinds to `agent-1`.
    state.pop_subagent_inspect();
    dispatch_refresh_subagents(&session, &mut state, &mut live_stream).await;
    assert_eq!(
        live_stream.as_ref().map(|(id, _)| id.as_str()),
        Some("agent-1")
    );

    // 6. Inspecting a nonexistent descendant (`inspect_subagent_descendant` returns `None`) MUST clear stale stream
    //    both when bound to a different ID AND when bound to the same target ID!
    state.drill_into_subagent_inspect("agent-1.99");
    dispatch_refresh_subagents(&session, &mut state, &mut live_stream).await;
    assert!(
        live_stream.is_none(),
        "stale live stream MUST be cleared when target switches to a missing descendant"
    );
    let (_tx, stale_same_id_rx) = tokio::sync::broadcast::channel(1);
    live_stream = Some(("agent-1.99".to_owned(), stale_same_id_rx));
    dispatch_refresh_subagents(&session, &mut state, &mut live_stream).await;
    assert!(
        live_stream.is_none(),
        "stale live stream bound to the same ID MUST be cleared when inspect_subagent_descendant returns None"
    );

    session.control.close().await.expect("close session");
    session
        .stream
        .wait_until_closed()
        .await
        .expect("stream closed");
}

/// Minimal ANSI/CSI 2D terminal cell grid parser for verifying real rendered
/// virtual-VT frames and deriving exact 0-based `(x, y)` click coordinates for
/// SGR mouse injection (`\x1b[<0;col;rowM`).
pub(super) struct VirtualScreen {
    width: usize,
    height: usize,
    cells: Vec<Vec<char>>,
    row: usize,
    col: usize,
}

impl VirtualScreen {
    pub(super) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![vec![' '; width]; height],
            row: 0,
            col: 0,
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '\x1b' => {
                    i += 1;
                    if i >= chars.len() {
                        break;
                    }
                    match chars[i] {
                        '[' => {
                            i += 1;
                            let start = i;
                            while i < chars.len() && !('@'..='~').contains(&chars[i]) {
                                i += 1;
                            }
                            if i < chars.len() {
                                let params: String = chars[start..i].iter().collect();
                                let final_ch = chars[i];
                                self.apply_csi(&params, final_ch);
                                i += 1;
                            }
                        }
                        ']' => {
                            i += 1;
                            while i < chars.len() {
                                if chars[i] == '\x07' {
                                    i += 1;
                                    break;
                                }
                                if chars[i] == '\x1b' && chars.get(i + 1) == Some(&'\\') {
                                    i += 2;
                                    break;
                                }
                                i += 1;
                            }
                        }
                        _ => {
                            i += 1;
                        }
                    }
                }
                '\r' => {
                    self.col = 0;
                    i += 1;
                }
                '\n' => {
                    self.row = (self.row + 1).min(self.height.saturating_sub(1));
                    i += 1;
                }
                ch if !ch.is_control() => {
                    if self.row < self.height && self.col < self.width {
                        self.cells[self.row][self.col] = ch;
                        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
                        if w == 2 && self.col + 1 < self.width {
                            self.cells[self.row][self.col + 1] = '\0';
                        }
                        self.col = (self.col + w.max(1)).min(self.width);
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    fn apply_csi(&mut self, params: &str, final_ch: char) {
        let clean = params.trim_start_matches(['?', '>', '<', '!']);
        let nums: Vec<usize> = clean
            .split(';')
            .map(|p| p.parse::<usize>().unwrap_or(0))
            .collect();
        match final_ch {
            'H' | 'f' => {
                let r = nums.first().copied().unwrap_or(1).max(1) - 1;
                let c = nums.get(1).copied().unwrap_or(1).max(1) - 1;
                self.row = r.min(self.height.saturating_sub(1));
                self.col = c.min(self.width.saturating_sub(1));
            }
            'G' => {
                let c = nums.first().copied().unwrap_or(1).max(1) - 1;
                self.col = c.min(self.width.saturating_sub(1));
            }
            'A' => {
                self.row = self
                    .row
                    .saturating_sub(nums.first().copied().unwrap_or(1).max(1));
            }
            'B' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.row = (self.row + n).min(self.height.saturating_sub(1));
            }
            'C' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.col = (self.col + n).min(self.width.saturating_sub(1));
            }
            'D' => {
                self.col = self
                    .col
                    .saturating_sub(nums.first().copied().unwrap_or(1).max(1));
            }
            'J' => {
                if nums.first().copied().unwrap_or(0) == 2 {
                    for row in &mut self.cells {
                        row.fill(' ');
                    }
                }
            }
            'K' if self.row < self.height => {
                for x in self.col..self.width {
                    self.cells[self.row][x] = ' ';
                }
            }
            _ => {}
        }
    }

    pub(super) fn text(&self) -> String {
        self.cells
            .iter()
            .map(|row| row.iter().filter(|&&c| c != '\0').collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn find_text(&self, needle: &str) -> Option<(u16, u16)> {
        for (y, cells) in self.cells.iter().enumerate() {
            let mut row = String::new();
            let mut offsets = Vec::new();
            for (x, &ch) in cells.iter().enumerate() {
                if ch == '\0' {
                    continue;
                }
                offsets.push((row.len(), x));
                row.push(ch);
            }
            if let Some(byte_idx) = row.find(needle)
                && let Some(&(_, col)) = offsets.iter().find(|&&(off, _)| off == byte_idx)
            {
                return Some((col as u16, y as u16));
            }
        }
        None
    }
}

fn sgr_click(x: u16, y: u16) -> Vec<u8> {
    format!("\x1b[<0;{};{}M\x1b[<0;{};{}m", x + 1, y + 1, x + 1, y + 1).into_bytes()
}

pub(super) async fn wait_vt_predicate(
    screen: &Arc<Mutex<VirtualScreen>>,
    flushed: &Arc<Notify>,
    description: &str,
    predicate: impl Fn(&VirtualScreen) -> bool,
) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let notified = flushed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = screen.lock().expect("screen lock");
                if predicate(&guard) {
                    return;
                }
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let snapshot = screen.lock().expect("screen lock").text();
        panic!("timed out waiting for VT frame ({description}); last screen:\n{snapshot}");
    });
}

#[tokio::test]
async fn interactive_vt_end_to_end_fractal_drilldown_stream_rebind_steer_cancel_and_esc() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let runner = Arc::new(FractalGateRunner::new());
    let session = start_fractal_tui_session(&workspace, &state_dir, Arc::clone(&runner)).await;

    let width = 116u16;
    let height = 30u16;
    let screen = Arc::new(Mutex::new(VirtualScreen::new(
        usize::from(width),
        usize::from(height),
    )));
    let flushed = Arc::new(Notify::new());
    let screen_cb = Arc::clone(&screen);
    let flushed_cb = Arc::clone(&flushed);

    let (mut terminal, handle) = TerminalSession::enter_virtual(
        VirtualTerminalConfig::new(width, height),
        VirtualOutputSink::from_callback(move |bytes| {
            screen_cb.lock().expect("screen lock").feed(&bytes);
            flushed_cb.notify_waiters();
        }),
    )
    .expect("enter virtual terminal");

    let state = TuiState::new(
        workspace.clone(),
        "debug-model".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    let prefs_store = TuiPreferencesStore::new(state_dir.join("tui-preferences.json"));
    let history_store = InputHistoryStore::for_workspace(&state_dir, &workspace);
    let controller = tokio::spawn(async move {
        let host = ControllerHost {
            preferences_store: &prefs_store,
            input_history_store: &history_store,
            provider_management: None,
            allow_cross_workspace_resume: false,
            update_notice: None,
            model_cards_sync: None,
        };
        run_controller(&mut terminal, session, state, host).await
    });

    // 1. Submit root prompt over real virtual VT input bytes.
    let steer_entered = runner.steer_entered.notified();
    let cancel_entered = runner.cancel_entered.notified();
    tokio::pin!(steer_entered);
    tokio::pin!(cancel_entered);
    steer_entered.as_mut().enable();
    cancel_entered.as_mut().enable();

    handle
        .send_input(b"LAUNCH_FRACTAL_TREE\r".to_vec())
        .expect("submit prompt");

    tokio::time::timeout(TEST_TIMEOUT, steer_entered)
        .await
        .expect("agent-1.1 running");
    tokio::time::timeout(TEST_TIMEOUT, cancel_entered)
        .await
        .expect("agent-1.2 running");

    // 2. Wait for Root's rendered VT frame to show depth-1 `lead-1` with rolled-up `[+2 active]` badge
    //    and NO flat dotted descendants on Root's timeline.
    wait_vt_predicate(&screen, &flushed, "Root crew card with +2 active", |s| {
        let text = s.text();
        text.contains("lead-1") && text.contains("[+2 active]")
    })
    .await;
    let (lead_x, lead_y) = {
        let guard = screen.lock().expect("screen lock");
        let text = guard.text();
        assert!(
            !text.contains("agent-1.1") && !text.contains("agent-1.2"),
            "dotted descendants must not pollute Root timeline:\n{text}"
        );
        guard.find_text("lead-1").expect("lead-1 row")
    };

    // 3. Click `lead-1` via real SGR mouse bytes -> opens Takeover on `agent-1` (`Root › agent-1`)
    //    showing nested `SubagentCrew` with `agent-1.1` (`worker-a`) and `agent-1.2` (`worker-b`).
    handle
        .send_input(sgr_click(lead_x, lead_y))
        .expect("click lead-1");
    wait_vt_predicate(
        &screen,
        &flushed,
        "depth-1 takeover with nested worker-a & worker-b",
        |s| {
            let text = s.text();
            text.contains("Root › agent-1")
                && text.contains("worker-a")
                && text.contains("worker-b")
        },
    )
    .await;

    // 4. Click nested `worker-a` (`agent-1.1`) -> drills into depth 2 (`Root › agent-1 › agent-1.1`)!
    let (wa_x, wa_y) = screen
        .lock()
        .expect("screen lock")
        .find_text("worker-a")
        .expect("worker-a row");
    handle
        .send_input(sgr_click(wa_x, wa_y))
        .expect("click worker-a");
    wait_vt_predicate(&screen, &flushed, "depth-2 takeover on agent-1.1", |s| {
        let text = s.text();
        text.contains("[← Back]")
            && text.contains("Root › agent-1 › agent-1.1")
            && text.contains("Guide worker-a")
    })
    .await;

    // 5. Type steer message + Enter at depth 2, release gate, and verify rebound live stream
    //    renders `D2_STEERED_LIVE_REPLY` right inside the depth-2 takeover!
    handle
        .send_input(b"STEER_D2_MSG\r".to_vec())
        .expect("send depth-2 steer");
    runner.steer_release.notify_waiters();
    wait_vt_predicate(
        &screen,
        &flushed,
        "rebound agent-1.1 live stream shows D2_STEERED_LIVE_REPLY",
        |s| s.text().contains("D2_STEERED_LIVE_REPLY"),
    )
    .await;

    // 6. Press Esc (`\x1b`) -> pops nav_stack back to depth 1 (`Root › agent-1`, overlay stays open!).
    handle.send_input(b"\x1b".to_vec()).expect("press Esc");
    wait_vt_predicate(
        &screen,
        &flushed,
        "Esc pops to depth-1 Root › agent-1",
        |s| {
            let text = s.text();
            text.contains("Root › agent-1")
                && !text.contains("Root › agent-1 › agent-1.1")
                && text.contains("worker-b")
        },
    )
    .await;

    // 7. Click `worker-b` (`agent-1.2`) -> drills into `Root › agent-1 › agent-1.2` -> press Ctrl+C (`\x03`)
    //    to cancel at depth 2!
    let (wb_x, wb_y) = screen
        .lock()
        .expect("screen lock")
        .find_text("worker-b")
        .expect("worker-b row");
    handle
        .send_input(sgr_click(wb_x, wb_y))
        .expect("click worker-b");
    wait_vt_predicate(&screen, &flushed, "depth-2 takeover on agent-1.2", |s| {
        s.text().contains("Root › agent-1 › agent-1.2")
    })
    .await;
    handle.send_input(b"\x03".to_vec()).expect("press Ctrl+C");
    wait_vt_predicate(
        &screen,
        &flushed,
        "agent-1.2 transitions to [CANCELLED]",
        |s| s.text().contains("[CANCELLED]"),
    )
    .await;

    // 8. Click `[← Back]` in breadcrumb header -> pops back to `agent-1` and rebinds `agent-1`'s live stream,
    //    which receives `D1_LEAD_COMPLETE` once both depth-2 children settled!
    let (back_x, back_y) = screen
        .lock()
        .expect("screen lock")
        .find_text("[← Back]")
        .expect("breadcrumb Back chip");
    handle
        .send_input(sgr_click(back_x, back_y))
        .expect("click Back");
    wait_vt_predicate(
        &screen,
        &flushed,
        "Back pops to agent-1 and rebound stream renders D1_LEAD_COMPLETE",
        |s| {
            let text = s.text();
            text.contains("Root › agent-1")
                && !text.contains("Root › agent-1 ›")
                && text.contains("D1_LEAD_COMPLETE")
        },
    )
    .await;

    // 9. Press Esc at depth 1 -> closes overlay back to Root, where Root finishes with `ROOT_FRACTAL_COMPLETE`!
    handle
        .send_input(b"\x1b".to_vec())
        .expect("press Esc to close overlay");
    wait_vt_predicate(
        &screen,
        &flushed,
        "overlay closes and Root completes",
        |s| {
            let text = s.text();
            !text.contains("Root › agent-1") && text.contains("ROOT_FRACTAL_COMPLETE")
        },
    )
    .await;

    // Clean shutdown of virtual terminal & controller.
    handle.shutdown();
    let exit = tokio::time::timeout(TEST_TIMEOUT, controller)
        .await
        .expect("controller exits cleanly")
        .expect("join controller")
        .expect("controller ok");
    assert_eq!(exit, crate::tui::controller::ControllerExit::TerminalClosed);
}
