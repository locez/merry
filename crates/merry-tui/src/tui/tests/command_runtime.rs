use crate::{
    coding::{
        CodingSubagentsConfig, HeadlessCodingRuntimeInput, build_headless_coding,
        fixed_process_backend,
    },
    testing::{ScriptedProvider, model_name, process_tool_call},
    tui::{
        keymap::Keymap, projector::TuiProjector, render::render_to_text, state::TuiState,
        theme::TuiTheme,
    },
};
use merry::events::{AgentRunState, RuntimeEvent};
use merry::process::ProcessSession;
use merry::process::{
    AcceptedLocalWorkspaceProcessAdmission, ProcessActionIntent, ProcessExitStatus, ProcessRunner,
    ProcessRunnerContext, ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
    StaticPermissionedProcessRunnerFactory,
};
use merry::providers::{FinishReason, ModelEvent, ModelOutput, ModelResponse};
use merry::runtime::StepContext;
use merry::{AgentLoopConfig, CompactionConfig};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

struct GatedProcessRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl GatedProcessRunner {
    fn new(started: Arc<Notify>, release: Arc<Notify>) -> Self {
        Self { started, release }
    }
}

impl ProcessRunner for GatedProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            self.started.notify_one();
            tokio::select! {
                _ = self.release.notified() => {}
                _ = context.cancellation_token().cancelled() => {
                    return Err(ProcessRunnerError::Cancelled);
                }
            }
            ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                "done",
                false,
                "",
                false,
            )
            .map_err(|error| ProcessRunnerError::infrastructure(error.to_string()))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn runtime_process_stays_running_and_animates_until_the_backend_completes() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let workspace = tempfile::tempdir().expect("workspace should exist");
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let runner: Arc<dyn ProcessRunner> = Arc::new(GatedProcessRunner::new(
            Arc::clone(&started),
            Arc::clone(&release),
        ));
        let permissioned_factory = Arc::new(StaticPermissionedProcessRunnerFactory::new(
            Arc::clone(&runner),
        ));
        let provider = ScriptedProvider::new(vec![
            vec![Ok(process_tool_call(
                "running-process",
                &["pwd"],
                Some("."),
            )
            .unwrap())],
            vec![Ok(ModelEvent::Completed {
                response: ModelResponse::new(
                    vec![ModelOutput::text("finished")],
                    FinishReason::Stop,
                    None,
                ),
            })],
        ]);
        let runtime = build_headless_coding(HeadlessCodingRuntimeInput {
            session_id: "tui-running-process",
            root: workspace.path(),
            provider: Arc::new(provider),
            model: model_name(),
            process_backend: fixed_process_backend(ProcessSession::from_parts(
                AcceptedLocalWorkspaceProcessAdmission::accept_local_workspace(),
                runner,
                permissioned_factory,
            )),
            extra_tools: Vec::new(),
            automatic_compaction: CompactionConfig::disabled(),
            history_retention: merry::HistoryRetention::default(),
            retry_policy: None,
            context_compaction: None,
            approval_review: None,
            context_window_tokens: None,
            catalog_context_window: None,
            skill_roots: Vec::new(),
            skill_catalog: None,
            global_instructions: None,
            subagents: CodingSubagentsConfig::default(),
            workspace_tool_limits: None,
            workspace_writable: true,
            host_path_policy: merry::paths::HostPathPolicy::new(),
        })
        .expect("coding runtime should build");
        let run = merry::runtime::RuntimeAgent::new(
            runtime.clone(),
            merry::runtime::AgentConfig::from_loop_config(AgentLoopConfig::default()),
        )
        .start_session(StepContext::default())
        .expect("interactive run should start");
        let (mut stream, input, control) = run.split();
        let mut state = TuiState::new(
            workspace.path().to_owned(),
            "test-model".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        let mut projector = TuiProjector::default();
        input
            .submit("Print the current directory.")
            .await
            .expect("input should be accepted");

        while let Some(event) = stream
            .next_event()
            .await
            .expect("runtime stream should succeed")
        {
            let running_tool = matches!(
                event,
                RuntimeEvent::AgentRunStateChanged {
                    state: AgentRunState::RunningTool,
                }
            );
            projector.apply(event, &mut state);
            if running_tool {
                break;
            }
        }
        started.notified().await;
        let first = render_to_text(&state, 80, 24);
        tokio::time::advance(Duration::from_millis(100)).await;
        let second = render_to_text(&state, 80, 24);
        let active_before_completion = state.is_active_run();

        release.notify_one();
        while let Some(event) = stream
            .next_event()
            .await
            .expect("runtime stream should succeed")
        {
            let completed = matches!(event, RuntimeEvent::ToolCallFinished { .. });
            projector.apply(event, &mut state);
            if completed {
                break;
            }
        }
        let finished = render_to_text(&state, 80, 24);
        control.close().await.expect("runtime should close");
        while stream
            .next_event()
            .await
            .expect("runtime should drain")
            .is_some()
        {}

        let effect = crate::tui::controller::handle_key_action(
            crate::tui::keymap::KeyAction::OpenCommandDetails,
            &mut state,
        );
        let crate::tui::controller::ControllerEffect::LoadCommandOutput(call_id) = effect else {
            panic!("completed runtime command should expose its tool call id");
        };
        let output = crate::tui::command_details::load_output(
            &merry::coding::CodingSessionHandle::from_runtime(runtime.clone()),
            &call_id,
        )
        .await;
        crate::tui::command_details::apply_output(&mut state, &call_id, output);
        let inspected = render_to_text(&state, 100, 24);
        assert!(inspected.contains("stdout"), "{inspected}");
        assert!(inspected.contains("done"), "{inspected}");

        assert!(active_before_completion);
        assert!(
            first.lines().any(|line| line.contains("Running ")
                && line.contains("pwd")
                && !line.contains("(.)")
                && !line.contains('┃')),
            "{first}"
        );
        assert!(!first.contains(" Run "));
        assert_ne!(first, second);
        assert!(
            second.lines().any(|line| line.contains("Running ")
                && line.contains("pwd")
                && !line.contains("(.)")
                && !line.contains('┃')),
            "{second}"
        );
        assert!(
            finished
                .lines()
                .any(|line| line.contains("Run") && line.contains("pwd") && !line.contains("(.)")),
            "{finished}"
        );
        assert!(finished.contains('▸'), "{finished}");
        assert!(!finished.lines().any(|line| line.contains("Running pwd")));
    })
    .await
    .expect("runtime command lifecycle should finish within the deadline");
}
