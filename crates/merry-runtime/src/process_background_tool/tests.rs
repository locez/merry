use super::{
    BackgroundReadMode::{self, Delta, Tail as ModeTail},
    DEFAULT_READ_MAX_BYTES, ParsedReadAction, ReadBackgroundProcessInput,
    format::{ReadFormatInput, format_list, format_read_result, format_stop},
    parse_read_request, read_background_process_tool, stop_background_process_tool,
};
use crate::{
    BackgroundReadStream::{Both, Stderr, Stdout},
    process::*,
    schema_contract::assert_provider_input_schema_fields_have_descriptions,
    subagent::ChildSlotController,
    tool::RuntimeIntrinsicTool,
    *,
};
use futures_util::StreamExt;
use merry_core::*;
use merry_llm::{testing::FakeModelProvider, *};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, atomic::AtomicUsize, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{Barrier, Notify, mpsc};
use tokio_util::sync::CancellationToken;

type CancelSlot = Arc<StdMutex<Option<CancellationToken>>>;
type MockRead = Result<BackgroundReadResult, BackgroundProcessLookupError>;
type Turn = Vec<Result<ModelEvent, ModelError>>;
type Ctx = ToolExecutionContext;
type ExecRes = Result<Vec<RuntimeJournalEvent>, RuntimeError>;

const RUN: BackgroundProcessState = BackgroundProcessState::Running { pid: 42 };
const EXIT0: BackgroundProcessState = BackgroundProcessState::Exited { code: 0 };
const KILLED: BackgroundProcessState = BackgroundProcessState::Killed;
const LOG_PATH: &str = "/tmp/merry-logs/bg-1-stdout.log";

enum Action {
    Now(MockRead),
    Barrier(Arc<Barrier>, BackgroundReadResult),
    Gate(
        Arc<Notify>,
        Arc<Notify>,
        CancelSlot,
        Option<BackgroundReadResult>,
    ),
}

#[derive(Default)]
struct MockControl {
    rows: StdMutex<Vec<BackgroundProcessSummary>>,
    queries: StdMutex<Vec<(BackgroundProcessId, BackgroundReadQuery)>>,
    actions: StdMutex<VecDeque<Action>>,
    stops: AtomicUsize,
    cancel_on_stop: StdMutex<Option<CancellationToken>>,
}

impl MockControl {
    fn new(rows: Vec<BackgroundProcessSummary>) -> Arc<Self> {
        Arc::new(Self {
            rows: StdMutex::new(rows),
            ..Default::default()
        })
    }
    fn ok(&self, r: BackgroundReadResult) {
        self.actions.lock().unwrap().push_back(Action::Now(Ok(r)));
    }
    fn gate(&self, r: Option<BackgroundReadResult>) -> (Arc<Notify>, Arc<Notify>, CancelSlot) {
        let (e, rel, obs) = (
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
            CancelSlot::default(),
        );
        self.actions.lock().unwrap().push_back(Action::Gate(
            e.clone(),
            rel.clone(),
            obs.clone(),
            r,
        ));
        (e, rel, obs)
    }
    fn queries(&self) -> Vec<(BackgroundProcessId, BackgroundReadQuery)> {
        self.queries.lock().unwrap().clone()
    }
}

impl BackgroundProcessControl for MockControl {
    fn list(&self) -> Vec<BackgroundProcessSummary> {
        self.rows.lock().unwrap().clone()
    }
    fn read_window<'a>(
        &'a self,
        id: &'a BackgroundProcessId,
        q: BackgroundReadQuery,
        cancel: CancellationToken,
    ) -> BackgroundProcessFuture<'a, MockRead> {
        self.queries.lock().unwrap().push((id.clone(), q));
        let act = self.actions.lock().unwrap().pop_front();
        Box::pin(async move {
            let miss = || BackgroundProcessLookupError::new(id.clone(), vec![]);
            match act {
                Some(Action::Now(r)) => r,
                Some(Action::Barrier(b, r)) => {
                    b.wait().await;
                    Ok(r)
                }
                Some(Action::Gate(e, rel, obs, r)) => {
                    *obs.lock().unwrap() = Some(cancel.clone());
                    e.notify_waiters();
                    tokio::select! {
                        () = cancel.cancelled() => r.ok_or_else(miss),
                        () = rel.notified() => r.ok_or_else(miss),
                    }
                }
                None => Err(BackgroundProcessLookupError::new(
                    id.clone(),
                    self.list().into_iter().map(|s| s.id().clone()).collect(),
                )),
            }
        })
    }
    fn stop(
        &self,
        id: &BackgroundProcessId,
    ) -> Result<BackgroundProcessStop, BackgroundProcessLookupError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = self.cancel_on_stop.lock().unwrap().as_ref() {
            t.cancel();
        }
        let mut list = self.rows.lock().unwrap();
        let Some(r) = list.iter_mut().find(|r| r.id() == id) else {
            let known = list.iter().map(|s| s.id().clone()).collect();
            return Err(BackgroundProcessLookupError::new(id.clone(), known));
        };
        let changed = matches!(r.state(), BackgroundProcessState::Running { .. });
        if changed {
            *r = row(r.id().as_str(), KILLED, r.stdout_bytes(), r.stderr_bytes());
        }
        Ok(BackgroundProcessStop::new(r.clone(), changed))
    }
}

struct SeedRunner(BackgroundProcessId, u64, u64);

impl ProcessRunner for SeedRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        _: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            let mk = |b: &[u8], total_bytes| CapturedProcessStream {
                head_data: b.to_vec(),
                total_bytes,
                truncated: true,
                ..Default::default()
            };
            let out = ProcessRunnerOutput::from_captured_streams(
                &intent,
                ProcessExitStatus::Running,
                mk(b"boot\n", self.1),
                mk(b"warn\n", self.2),
            )
            .map_err(|e| ProcessRunnerError::infrastructure(e.to_string()))?;
            Ok(out
                .with_running_pid(42)
                .with_background_process_id(self.0.clone()))
        })
    }
}

fn bg_id(s: &str) -> BackgroundProcessId {
    BackgroundProcessId::new(s).unwrap()
}
fn row(id: &str, st: BackgroundProcessState, out: u64, err: u64) -> BackgroundProcessSummary {
    BackgroundProcessSummary::new(bg_id(id), "cargo test", None, st).with_output_bytes(out, err)
}
fn win(
    start_offset: u64,
    next_offset: u64,
    total_bytes: u64,
    text: &str,
) -> BackgroundStreamWindow {
    BackgroundStreamWindow {
        start_offset,
        next_offset,
        total_bytes,
        text: text.into(),
        ..Default::default()
    }
}
fn res(
    summary: BackgroundProcessSummary,
    stdout: BackgroundStreamWindow,
    stderr: BackgroundStreamWindow,
) -> BackgroundReadResult {
    BackgroundReadResult {
        summary,
        stdout,
        stderr,
        waited_ms: 0,
    }
}
fn res1(
    summary: BackgroundProcessSummary,
    start: u64,
    next: u64,
    total: u64,
    text: &str,
) -> BackgroundReadResult {
    res(summary, win(start, next, total, text), Default::default())
}
fn offsets(stdout_offset: u64, stderr_offset: u64) -> BackgroundReadRange {
    BackgroundReadRange::FromOffsets {
        stdout_offset,
        stderr_offset,
        prefer_tail_on_overflow: true,
    }
}
fn fmt_read(
    result: &BackgroundReadResult,
    mode: BackgroundReadMode,
    stream: BackgroundReadStream,
    prev: bool,
) -> String {
    let input = ReadFormatInput {
        result,
        mode,
        stream,
        yielded_for_steer: false,
        previously_terminal_reported: prev,
    };
    format_read_result(&input)
}
fn turn(calls: &[(&str, &str, Value)]) -> Turn {
    let outs = calls
        .iter()
        .map(|(cid, name, args)| {
            let id = ModelToolCallId::new(cid).unwrap();
            let tn = ToolName::new(name).unwrap();
            let a = ToolArguments::try_from(args.clone()).unwrap();
            ModelOutput::tool_call(ModelToolCall::new(id, tn, a))
        })
        .collect();
    let resp = ModelResponse::new(outs, FinishReason::ToolCalls, None);
    vec![Ok(ModelEvent::Completed { response: resp })]
}
fn rturn(cid: &str, args: Value) -> Turn {
    turn(&[(cid, "read_background_process", args)])
}
fn rt_for(
    turns: Vec<Turn>,
    ctrl: Option<Arc<MockControl>>,
    runner: Option<Arc<dyn ProcessRunner>>,
) -> (Runtime, Arc<FakeModelProvider>) {
    let p = Arc::new(FakeModelProvider::new_turns(turns));
    let mut b = Runtime::builder(SessionId::new("bg-tool-test").unwrap())
        .model_provider(p.clone(), ModelName::new("test-model").unwrap())
        .register_tool(read_background_process_tool().unwrap())
        .register_tool(stop_background_process_tool().unwrap());
    if let Some(c) = ctrl {
        b = b.background_process_control(c);
    }
    if let Some(r) = runner {
        let tool = process_command_tool(ToolName::new("run_process").unwrap(), "Run").unwrap();
        let adm = AcceptedLocalWorkspaceProcessAdmission::accept_host();
        b = b
            .permission_review_mode(PermissionReviewMode::FullyTrusted)
            .register_tool(tool)
            .allow_accepted_local_workspace_process_actions(adm, r);
    }
    (b.build().unwrap(), p)
}
async fn drain_step(rt: &Runtime) {
    let mut s = rt
        .step(StepInput::user_text("go").unwrap(), StepContext::default())
        .unwrap();
    while s.next().await.is_some() {}
}
async fn step_one(rt: &Runtime) -> ToolCallId {
    drain_step(rt).await;
    rt.pending_tool_calls().await.remove(0).id().clone()
}
async fn exec_one(rt: &Runtime, c: Ctx) -> (ToolCallId, ExecRes) {
    let id = step_one(rt).await;
    let out = rt.execute_tool_call(&id, c).await;
    (id, out)
}
fn spawn_exec(rt: &Runtime, id: ToolCallId, c: Ctx) -> tokio::task::JoinHandle<ExecRes> {
    let rt = rt.clone();
    tokio::spawn(async move { rt.execute_tool_call(&id, c).await })
}
async fn spawn_batch(
    rt: &Runtime,
) -> (
    tokio::task::JoinHandle<Option<RuntimeError>>,
    mpsc::Receiver<Vec<RuntimeJournalEvent>>,
) {
    drain_step(rt).await;
    let (calls, permit, (tx, rx)) = (
        rt.pending_tool_calls().await,
        rt.acquire_active_step_permit().unwrap(),
        mpsc::channel(8),
    );
    let rt = rt.clone();
    let h = tokio::spawn(async move {
        rt.execute_tool_call_batch_streaming_with_active_permit(calls, Ctx::default(), tx, &permit)
            .await
    });
    (h, rx)
}
async fn out_str(rt: &Runtime, id: &ToolCallId) -> String {
    rt.read_tool_output(id)
        .await
        .unwrap()
        .unwrap()
        .as_str()
        .to_owned()
}
async fn resolve_cancelled(rt: &Runtime, id: &ToolCallId) {
    let err = ErrorInfo::new("cancelled", "cancelled").unwrap();
    let res = ToolCallResult::failed(id.clone(), err);
    rt.submit_tool_result(res, ToolOutput::text("cancelled"))
        .await
        .unwrap();
}
fn status_diag(evs: &[RuntimeJournalEvent]) -> (ToolCallResultStatus, Option<String>) {
    evs.iter()
        .find_map(|e| match &e.payload {
            RuntimeJournalPayload::ToolCallResolved { result } => {
                let code = result.diagnostic().map(|d| d.code().to_owned());
                Some((result.status(), code))
            }
            _ => None,
        })
        .unwrap()
}

#[test]
fn schema_descriptions_and_parse_validation_matrix() {
    let (read, stop) = (
        read_background_process_tool().unwrap(),
        stop_background_process_tool().unwrap(),
    );
    assert_eq!(read.action_kind(), ToolActionKind::ReadOnly);
    assert_eq!(read.concurrency(), ToolConcurrency::ParallelSafe);
    assert_eq!(
        read.runtime_intrinsic(),
        Some(RuntimeIntrinsicTool::ReadBackgroundProcess)
    );
    assert_eq!(stop.action_kind(), ToolActionKind::RuntimeControl);
    assert_eq!(stop.concurrency(), ToolConcurrency::ParallelSafe);
    assert_eq!(
        stop.runtime_intrinsic(),
        Some(RuntimeIntrinsicTool::StopBackgroundProcess)
    );
    assert_provider_input_schema_fields_have_descriptions(read.spec());
    assert_provider_input_schema_fields_have_descriptions(stop.spec());

    let parse = |v: Value| {
        parse_read_request(serde_json::from_value::<ReadBackgroundProcessInput>(v).unwrap())
    };
    assert_eq!(parse(json!({})), Ok(ParsedReadAction::List));
    assert_eq!(
        parse(json!({ "process_id": "  " })),
        Ok(ParsedReadAction::List)
    );
    for bad in [
        json!({ "mode": "delta" }),
        json!({ "stream": "stdout" }),
        json!({ "max_bytes": 1024 }),
        json!({ "wait_secs": 0 }),
        json!({ "wait_for_exit": false }),
        json!({ "process_id": "bg-1", "wait_for_exit": true }),
        json!({ "process_id": "bg-1", "wait_secs": 0, "wait_for_exit": true }),
        json!({ "process_id": "bad id!" }),
        json!({ "process_id": "bg-1", "max_bytes": 255 }),
        json!({ "process_id": "bg-1", "max_bytes": 65537 }),
        json!({ "process_id": "bg-1", "wait_secs": 3601 }),
    ] {
        assert!(parse(bad.clone()).is_err(), "expected err for {bad}");
    }
    let ParsedReadAction::Read(d) = parse(json!({ "process_id": " bg-1 " })).unwrap() else {
        panic!("expected read");
    };
    assert_eq!(d.id, bg_id("bg-1"));
    assert_eq!(
        (d.mode, d.stream, d.max_bytes),
        (Delta, Both, DEFAULT_READ_MAX_BYTES)
    );
    assert_eq!((d.wait_secs, d.wait_for_exit), (0, false));
    let full = json!({
        "process_id": "bg-2", "mode": "tail", "stream": "stderr",
        "max_bytes": 4096, "wait_secs": 15, "wait_for_exit": true
    });
    let ParsedReadAction::Read(e) = parse(full).unwrap() else {
        panic!("expected read");
    };
    assert_eq!((e.id, e.mode, e.stream), (bg_id("bg-2"), ModeTail, Stderr));
    assert_eq!(
        (e.max_bytes, e.wait_secs, e.wait_for_exit),
        (4096, 15, true)
    );
}

#[test]
fn format_covers_list_empty_poll_terminal_first_poll_log_rotation_and_non_utf8() {
    assert_eq!(format_list(&[]), "No background processes.");
    let named = row("bg-1", RUN, 1240, 32).with_display_name(Some("api".into()));
    let listed = format_list(&[named]);
    assert_eq!(
        listed,
        "bg-1 (api) running pid 42 (stdout: 1240 B, stderr: 32 B) cargo test"
    );

    // Sticky log_path/log_rotated NEVER disable 1-line empty delta compression.
    let mut ew = win(1240, 1240, 1240, "");
    (ew.log_path, ew.log_rotated) = (Some(PathBuf::from(LOG_PATH)), true);
    let empty_r = res(row("bg-1", RUN, 1240, 0), ew, Default::default());
    let empty_txt = fmt_read(&empty_r, Delta, Both, false);
    assert_eq!(
        empty_txt,
        "bg-1 running pid 42 | no new output (stdout: 1240 B, stderr: 0 B)"
    );

    // First terminal exit with 0 unread bytes NEVER collapses; second poll compresses to 1 line.
    let exited = res(
        row("bg-1", EXIT0, 500, 10),
        win(500, 500, 500, ""),
        win(10, 10, 10, ""),
    );
    let first = fmt_read(&exited, Delta, Both, false);
    assert!(
        first.contains("bg-1 exited 0\ncommand: cargo test") && !first.contains("no new output")
    );
    let second = fmt_read(&exited, Delta, Both, true);
    assert_eq!(
        second,
        "bg-1 exited 0 | no new output (stdout: 500 B, stderr: 10 B)"
    );

    // Skipped burst + rotated log_path + non_utf8 emit full log, .prev note, rg hint, NON_UTF8_GUIDANCE.
    let mut bw = win(89_990, 90_000, 90_000, "last line\n");
    bw.skipped_bytes = 89_000;
    bw.log_path = Some(PathBuf::from(LOG_PATH));
    bw.log_rotated = true;
    bw.non_utf8 = true;
    let burst = res(row("bg-1", RUN, 90_000, 4), bw, Default::default());
    let text = fmt_read(&burst, Delta, Stdout, false);
    assert!(text.contains("skipped 89000 B") && text.contains("non-UTF-8"));
    assert!(text.contains(&format!(
        "full log: {LOG_PATH} (rotated; older segment in {LOG_PATH}.prev)"
    )));
    assert!(
        text.contains("run_process with rg, tail, sed, or head")
            && text.contains(NON_UTF8_GUIDANCE)
    );
    let tail = fmt_read(&burst, ModeTail, Stdout, false);
    assert!(tail.contains("(tail)") && tail.contains("full log:"));
    let stop_s = BackgroundProcessStop::new(row("bg-1", EXIT0, 0, 0), false);
    assert_eq!(format_stop(&stop_s), "bg-1 already exited 0");
}

#[tokio::test]
async fn handoff_seeds_cursor_accepts_nulls_reports_terminal_once_and_keeps_kv_prefix() {
    let ctrl = MockControl::new(vec![row("bg-1", RUN, 50, 12)]);
    ctrl.ok(res(
        row("bg-1", RUN, 60, 12),
        win(50, 60, 60, "new-bytes\n"),
        win(12, 12, 12, ""),
    ));
    let exited = res(
        row("bg-1", EXIT0, 60, 12),
        win(60, 60, 60, ""),
        win(12, 12, 12, ""),
    );
    ctrl.ok(exited.clone());
    ctrl.ok(exited);

    let done_resp = ModelResponse::new(vec![ModelOutput::text("done")], FinishReason::Stop, None);
    let done = vec![Ok(ModelEvent::Completed {
        response: done_resp,
    })];
    let nulls = json!({
        "process_id": "bg-1", "mode": null, "stream": null,
        "max_bytes": null, "wait_secs": null, "wait_for_exit": null
    });
    let turns = vec![
        turn(&[(
            "c1",
            "run_process",
            json!({ "command": "echo start", "background": true }),
        )]),
        rturn("c2", nulls),
        rturn("c3", json!({ "process_id": "bg-1" })),
        rturn("c4", json!({ "process_id": "bg-1" })),
        done,
    ];
    let seed: Arc<dyn ProcessRunner> = Arc::new(SeedRunner(bg_id("bg-1"), 50, 12));
    let (rt, provider) = rt_for(turns, Some(ctrl.clone()), Some(seed));
    let mut ids = Vec::new();
    for _ in 0..4 {
        let (id, ev) = exec_one(&rt, Ctx::default()).await;
        assert_eq!(status_diag(&ev.unwrap()).0, ToolCallResultStatus::Succeeded);
        ids.push(id);
    }
    drain_step(&rt).await;

    let qs = ctrl.queries();
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[0].1.range, offsets(50, 12));
    assert_eq!(qs[0].1.coalesce_window, Duration::ZERO);
    assert_eq!(qs[1].1.range, offsets(60, 12));
    let first_exit = out_str(&rt, &ids[2]).await;
    assert!(
        first_exit.contains("bg-1 exited 0\ncommand:") && !first_exit.contains("no new output")
    );
    let second_exit = out_str(&rt, &ids[3]).await;
    assert_eq!(
        second_exit,
        "bg-1 exited 0 | no new output (stdout: 60 B, stderr: 12 B)"
    );

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 5);
    let c2_out = out_str(&rt, &ids[1]).await;
    assert_eq!(
        reqs[2].continuations()[1].result().content().as_text(),
        Some(c2_out.as_str())
    );
    for req in &reqs[1..] {
        assert_eq!(req.tools(), reqs[0].tools());
        assert_eq!(req.stable_prefix_hash(), reqs[0].stable_prefix_hash());
    }
}

#[tokio::test]
async fn parallel_safe_serializes_same_id_delta_while_running_tail_and_other_ids_concurrently() {
    let s = row("bg-1", RUN, 10, 0);
    let ctrl = MockControl::new(vec![s.clone()]);
    let (entered, release, _) = ctrl.gate(Some(res1(s.clone(), 0, 5, 10, "chunk")));
    ctrl.ok(res1(s.clone(), 5, 10, 10, "tail!"));
    ctrl.ok(res1(s, 5, 10, 10, "tail!"));

    let rd = |c, args| (c, "read_background_process", args);
    let b1 = vec![turn(&[
        rd("d1", json!({ "process_id": "bg-1" })),
        rd("d2", json!({ "process_id": "bg-1" })),
        rd("t1", json!({ "process_id": "bg-1", "mode": "tail" })),
    ])];
    let (rt, _) = rt_for(b1, Some(ctrl.clone()), None);
    let (batch, mut rx) = spawn_batch(&rt).await;
    entered.notified().await;
    let first = rx.recv().await.unwrap();
    let is_t1 = |e: &RuntimeJournalEvent| matches!(&e.payload, RuntimeJournalPayload::ToolCallResolved { result } if result.call_id().as_str() == "t1");
    assert!(first.iter().any(is_t1));
    release.notify_waiters();
    assert!(batch.await.unwrap().is_none());
    let qs = ctrl.queries();
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[1].1.range, BackgroundReadRange::Tail);
    assert_eq!(qs[2].1.range, offsets(5, 0));

    // Cross-id Delta reads run concurrently (proven via 2-party Barrier).
    let cross = MockControl::new(vec![row("bg-1", RUN, 2, 0), row("bg-2", RUN, 2, 0)]);
    let barrier = Arc::new(Barrier::new(2));
    for id in ["bg-1", "bg-2"] {
        let r = res1(row(id, RUN, 2, 0), 0, 2, 2, "ok");
        cross
            .actions
            .lock()
            .unwrap()
            .push_back(Action::Barrier(barrier.clone(), r));
    }
    let b2 = vec![turn(&[
        rd("a", json!({ "process_id": "bg-1" })),
        rd("b", json!({ "process_id": "bg-2" })),
    ])];
    let (rt2, _) = rt_for(b2, Some(cross), None);
    let (batch2, _rx2) = spawn_batch(&rt2).await;
    assert!(batch2.await.unwrap().is_none());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn wait_governance_handles_steer_yield_hard_cancel_and_reacquire_cancel() {
    let ctrl = MockControl::new(vec![row("bg-1", RUN, 0, 0)]);
    let wq = json!({ "process_id": "bg-1", "wait_secs": 30 });
    let turns = vec![
        rturn("w1", wq.clone()),
        rturn("w2", wq.clone()),
        rturn("w3", json!({ "process_id": "bg-1" })),
        rturn("w4", wq),
    ];
    let (rt, _) = rt_for(turns, Some(ctrl.clone()), None);
    let pool = Arc::new(TreeSlotPool::new(1));
    let slot = ChildSlotController::new(pool.clone(), None, pool.try_acquire_tree().unwrap());
    rt.inner.set_slot_controller(Some(slot.clone()));
    let mut wait_rx = rt.inner.wait_tracker.subscribe();

    // 1. Steer yield: ExternalWaitGuard + slot yield, preserves waited_ms, advances cursor, reacquires.
    let (e1, _, obs1) = ctrl.gate(None);
    ctrl.ok(res1(row("bg-1", RUN, 7, 0), 0, 7, 7, "partial"));
    let (id1, steer) = (step_one(&rt).await, CancellationToken::new());
    let t1 = spawn_exec(
        &rt,
        id1.clone(),
        Ctx::default().with_steer_notify(steer.clone()),
    );
    e1.notified().await;
    assert!(*wait_rx.borrow_and_update());
    assert_eq!(slot.yield_count_for_test(), 1);
    assert!(!slot.holds_tree_permit_for_test());
    tokio::time::advance(Duration::from_millis(350)).await;
    steer.cancel();
    assert_eq!(
        status_diag(&t1.await.unwrap().unwrap()).0,
        ToolCallResultStatus::Succeeded
    );
    assert!(obs1.lock().unwrap().as_ref().unwrap().is_cancelled());
    assert!(!*wait_rx.borrow_and_update() && slot.holds_tree_permit_for_test());
    let body = out_str(&rt, &id1).await;
    assert!(body.contains("wait yielded early for steering message; process still running"));
    assert!(body.contains("waited 350ms"));
    let qs = ctrl.queries();
    assert_eq!(qs[0].1.coalesce_window, Duration::from_millis(200));
    assert_eq!(qs[1].1.wait_timeout, Duration::ZERO);
    assert_eq!(qs[1].1.coalesce_window, Duration::ZERO);

    // 2. Hard cancel: finish_without_reacquire, ToolExecutionCancelled, NEVER advances cursor.
    let (e2, _, obs2) = ctrl.gate(None);
    let (id2, c2) = (step_one(&rt).await, CancellationToken::new());
    let t2 = spawn_exec(&rt, id2.clone(), Ctx::new(c2.clone()));
    e2.notified().await;
    c2.cancel();
    assert!(matches!(
        t2.await.unwrap(),
        Err(RuntimeError::ToolExecutionCancelled { .. })
    ));
    assert!(obs2.lock().unwrap().as_ref().unwrap().is_cancelled());
    assert_eq!(slot.yield_count_for_test(), 0);
    assert!(!slot.holds_tree_permit_for_test());
    resolve_cancelled(&rt, &id2).await;

    let slot2 = ChildSlotController::new(pool.clone(), None, pool.try_acquire_tree().unwrap());
    rt.inner.set_slot_controller(Some(slot2));
    ctrl.ok(res1(row("bg-1", RUN, 7, 0), 7, 7, 7, ""));
    assert!(exec_one(&rt, Ctx::default()).await.1.is_ok());
    assert_eq!(ctrl.queries().last().unwrap().1.range, offsets(7, 0));

    // 3. Cancel while blocked in finish_and_reacquire does NOT advance cursor.
    let (e4, rel4, _) = ctrl.gate(Some(res1(
        row("bg-1", RUN, 20, 0),
        7,
        20,
        20,
        "uncommitted!!",
    )));
    let (id4, c4) = (step_one(&rt).await, CancellationToken::new());
    let t4 = spawn_exec(&rt, id4, Ctx::new(c4.clone()));
    e4.notified().await;
    let stolen = pool.try_acquire_tree().unwrap();
    rel4.notify_waiters();
    tokio::task::yield_now().await;
    c4.cancel();
    assert!(matches!(
        t4.await.unwrap(),
        Err(RuntimeError::ToolExecutionCancelled { .. })
    ));
    drop(stolen);
    let cur = rt.inner.background_cursors.entry(&bg_id("bg-1"));
    assert_eq!(cur.lock().await.stdout_offset, 7);
}

#[tokio::test]
async fn stop_preserves_control_state_list_prunes_cursors_and_missing_control_fails_gracefully() {
    let ctrl = MockControl::new(vec![row("bg-1", RUN, 10, 0), row("bg-2", RUN, 0, 0)]);
    let stop_t = |c| {
        turn(&[(
            c,
            "stop_background_process",
            json!({ "process_id": "bg-1" }),
        )])
    };
    let turns = vec![
        stop_t("s1"),
        stop_t("s2"),
        rturn("r1", json!({ "process_id": "bg-1" })),
        rturn("l1", json!({})),
    ];
    let (rt, _) = rt_for(turns, Some(ctrl.clone()), None);
    let cursors = &rt.inner.background_cursors;
    cursors.seed(&bg_id("bg-1"), 10, 0).await;
    cursors.seed(&bg_id("bg-2"), 5, 0).await;

    let pre = CancellationToken::new();
    pre.cancel();
    let (id1, r1) = exec_one(&rt, Ctx::new(pre)).await;
    assert!(matches!(
        r1,
        Err(RuntimeError::ToolExecutionCancelled { .. })
    ));
    assert_eq!(ctrl.stops.load(Ordering::SeqCst), 0);
    resolve_cancelled(&rt, &id1).await;

    let post = CancellationToken::new();
    *ctrl.cancel_on_stop.lock().unwrap() = Some(post.clone());
    let (id2, ev2) = exec_one(&rt, Ctx::new(post)).await;
    assert_eq!(
        status_diag(&ev2.unwrap()).0,
        ToolCallResultStatus::Succeeded
    );
    assert_eq!(out_str(&rt, &id2).await, "bg-1 killed");

    ctrl.ok(res1(row("bg-1", KILLED, 10, 0), 10, 10, 10, ""));
    let (id3, ev3) = exec_one(&rt, Ctx::default()).await;
    assert!(ev3.is_ok());
    assert_eq!(
        out_str(&rt, &id3).await,
        "bg-1 killed | no new output (stdout: 10 B, stderr: 0 B)"
    );

    *ctrl.rows.lock().unwrap() = vec![row("bg-1", RUN, 10, 0)];
    let (id4, ev4) = exec_one(&rt, Ctx::default()).await;
    assert!(ev4.is_ok() && cursors.contains(&bg_id("bg-1")) && !cursors.contains(&bg_id("bg-2")));
    assert!(
        out_str(&rt, &id4)
            .await
            .contains("(stdout: 10 B, stderr: 0 B)")
    );

    let (no_ctrl, _) = rt_for(vec![rturn("u1", json!({})), stop_t("u2")], None, None);
    let want = (
        ToolCallResultStatus::Failed,
        Some("background_process_unavailable".into()),
    );
    for _ in 0..2 {
        let (_, ev) = exec_one(&no_ctrl, Ctx::default()).await;
        assert_eq!(status_diag(&ev.unwrap()), want);
    }
}

#[test]
fn format_read_result_collapses_carriage_return_progress_and_preserves_crlf() {
    let raw = "boot\r\n10%\r50%\r100%\nspin1\rspin2\r";
    let len = raw.len() as u64;
    let out = fmt_read(
        &res1(row("bg-1", RUN, len, 0), 0, len, len, raw),
        BackgroundReadMode::Delta,
        BackgroundReadStream::Stdout,
        false,
    );
    assert!(
        out.contains("stdout:\nboot\r\n100%\nspin2"),
        "expected collapsed progress with CRLF preserved, got: {out:?}"
    );
    assert!(!out.contains("10%") && !out.contains("spin1"), "{out:?}");
}
