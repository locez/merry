use crate::unified_agent::support::query_tool_spec;
use merry_core::{PendingToolCall, ToolInputSchema, ToolName, ToolOutputStream, ToolSpec};
use merry_runtime::{
    BeforeModelDecision, BeforeModelStepContext, HookFuture, HookSubscriptions,
    PermissionAdmissionContext, PermissionAdmissionDecision, PermissionAdmissionError,
    PermissionAdmissionFuture, PermissionAdmissionSource, PermissionRequest, ProcessActionIntent,
    ProcessExitStatus, ProcessRunner, ProcessRunnerContext, ProcessRunnerFuture,
    ProcessRunnerOutput, RegisteredTool, RuntimeHookHandler, ToolExecutionContext,
    ToolExecutionError, ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture,
    process_command_tool,
};
use schemars::Schema;
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

pub(crate) struct BarrierTool(Arc<Barrier>);

impl BarrierTool {
    pub(crate) fn registered(name: &str, count: usize) -> RegisteredTool {
        RegisteredTool::read_only(
            query_tool_spec(name),
            Arc::new(Self(Arc::new(Barrier::new(count)))),
        )
        .with_parallel_safe_execution()
    }
}

impl ToolExecutor for BarrierTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.0.wait().await;
            Ok(ToolExecutionOutcome::succeeded_text(format!(
                "parallel-ok:{}",
                call.id()
            )))
        })
    }
}

#[derive(Clone)]
pub(crate) struct GatedTool {
    pub(crate) entered: Arc<Notify>,
    pub(crate) release: Arc<Notify>,
}

impl GatedTool {
    pub(crate) fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn registered(&self, name: &str) -> RegisteredTool {
        RegisteredTool::read_only(query_tool_spec(name), Arc::new(self.clone()))
    }
}

impl ToolExecutor for GatedTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        ctx: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            self.entered.notify_one();
            tokio::select! {
                () = ctx.cancellation_token().cancelled() => Err(ToolExecutionError::Cancelled),
                () = self.release.notified() => {
                    Ok(ToolExecutionOutcome::succeeded_text(format!("completed:{}", call.id())))
                }
            }
        })
    }
}

pub(crate) struct EchoTool;

impl EchoTool {
    pub(crate) fn registered(name: &str) -> RegisteredTool {
        RegisteredTool::read_only(query_tool_spec(name), Arc::new(Self))
    }
}

impl ToolExecutor for EchoTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_text(format!(
                "ok:{}",
                call.id()
            )))
        })
    }
}

pub(crate) struct FailingInfraTool(&'static str);

impl FailingInfraTool {
    pub(crate) fn new() -> Self {
        Self("backend down")
    }

    pub(crate) fn with_message(message: &'static str) -> Self {
        Self(message)
    }
}

impl ToolExecutor for FailingInfraTool {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let msg = self.0;
        Box::pin(async move { Err(ToolExecutionError::infrastructure(msg)) })
    }
}

pub(crate) struct FakeApplyPatchTool(String);

impl FakeApplyPatchTool {
    pub(crate) fn registered(path: impl Into<String>) -> RegisteredTool {
        let schema = Schema::try_from(json!({ "type": "object", "properties": {} })).expect("s");
        let spec = ToolSpec::new(
            ToolName::new("apply_patch").expect("valid"),
            "Apply patch",
            ToolInputSchema::new(schema).expect("valid"),
        )
        .expect("valid");
        RegisteredTool::read_only(spec, Arc::new(Self(path.into())))
    }
}

impl ToolExecutor for FakeApplyPatchTool {
    fn execute<'a>(
        &'a self,
        _: PendingToolCall,
        _: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let path = self.0.clone();
        Box::pin(async move {
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({ "ok": true, "tool": "apply_patch", "changes": [{ "path": path }] })
                    .to_string(),
            ))
        })
    }
}

pub(crate) struct DelayedTool {
    pub(crate) delay: Duration,
}

impl ToolExecutor for DelayedTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        ctx: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let delay = self.delay;
        Box::pin(async move {
            tokio::select! {
                () = ctx.cancellation_token().cancelled() => Err(ToolExecutionError::Cancelled),
                () = tokio::time::sleep(delay) => {
                    Ok(ToolExecutionOutcome::succeeded_text(format!("done:{}", call.id())))
                }
            }
        })
    }
}

pub(crate) fn run_process_tool() -> RegisteredTool {
    process_command_tool(
        ToolName::new("run_process").expect("valid"),
        "Execute a test process",
    )
    .expect("process tool builds")
}

pub(crate) struct StreamingChunkProcessRunner {
    pub(crate) chunks: Vec<&'static str>,
}

impl ProcessRunner for StreamingChunkProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        ctx: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            let mut stdout = String::new();
            for chunk in &self.chunks {
                stdout.push_str(chunk);
                if let Some(sink) = ctx.output_sink() {
                    sink.emit(ToolOutputStream::Stdout, chunk.as_bytes());
                }
            }
            Ok(ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                stdout,
                false,
                String::new(),
                false,
            )
            .expect("valid process output"))
        })
    }
}

pub(crate) struct DelayedPermissionSource {
    delay: Duration,
    calls: Arc<AtomicUsize>,
}

impl DelayedPermissionSource {
    pub(crate) fn new(delay: Duration) -> Self {
        Self {
            delay,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PermissionAdmissionSource for DelayedPermissionSource {
    fn review<'a>(
        &'a self,
        _: PermissionRequest,
        ctx: PermissionAdmissionContext,
    ) -> PermissionAdmissionFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay;
        Box::pin(async move {
            tokio::select! {
                () = ctx.cancellation_token().cancelled() => Err(PermissionAdmissionError::Cancelled),
                () = tokio::time::sleep(delay) => {
                    Ok(PermissionAdmissionDecision::approved("host approved after wait"))
                }
            }
        })
    }
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(crate) struct StuckBeforeModelHook {
    block_once: AtomicBool,
    always_block: bool,
    entered: Arc<Notify>,
    dropped: Option<Arc<AtomicBool>>,
}

impl StuckBeforeModelHook {
    pub(crate) fn once(entered: Arc<Notify>, dropped: Arc<AtomicBool>) -> Self {
        Self {
            block_once: AtomicBool::new(true),
            always_block: false,
            entered,
            dropped: Some(dropped),
        }
    }

    pub(crate) fn always(entered: Arc<Notify>) -> Self {
        Self {
            block_once: AtomicBool::new(true),
            always_block: true,
            entered,
            dropped: None,
        }
    }
}

impl RuntimeHookHandler for StuckBeforeModelHook {
    fn subscriptions(&self) -> HookSubscriptions {
        HookSubscriptions::none().with_before_model_step(true)
    }

    fn before_model_step<'a>(
        &'a self,
        _: BeforeModelStepContext,
        _: CancellationToken,
    ) -> HookFuture<'a, BeforeModelDecision> {
        let should_block = self.always_block || self.block_once.swap(false, Ordering::AcqRel);
        let (entered, dropped) = (Arc::clone(&self.entered), self.dropped.clone());
        Box::pin(async move {
            if should_block {
                let _guard = dropped.map(DropFlag);
                entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(BeforeModelDecision::continue_normally())
        })
    }
}
