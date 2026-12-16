use merry_core::{InteractiveRunState, RuntimeEvent, SessionId};
use merry_runtime::{
    Agent, AgentConfig, AgentError, AgentEventStream, AgentLoopConfig, AgentRun, ChildAgentFactory,
    ChildAgentInput, Runtime, StepContext, child_agent_config,
};

pub(crate) fn session_id(value: &str) -> SessionId {
    SessionId::new(value).expect("valid session id")
}

#[derive(Clone)]
pub(crate) struct NoopChildFactory;

impl ChildAgentFactory for NoopChildFactory {
    fn build_child(&self, input: ChildAgentInput) -> Result<Agent, merry_runtime::RuntimeError> {
        Runtime::builder(input.session_id)
            .task_anchor(input.task_anchor)
            .build()
            .map(|rt| Agent::new(rt, child_agent_config()))
    }
}

pub(crate) fn start_session(
    runtime: &Runtime,
    context: StepContext,
    config: AgentLoopConfig,
) -> Result<AgentRun, AgentError> {
    Agent::new(runtime.clone(), AgentConfig::from_loop_config(config)).start_session(context)
}

pub(crate) async fn wait_for_interactive_waiting(stream: &mut AgentEventStream) {
    while let Some(event) = stream.next_event().await.expect("interactive stream error") {
        if matches!(
            event,
            RuntimeEvent::InteractiveRunStateChanged {
                state: InteractiveRunState::WaitingForInput
            }
        ) {
            return;
        }
    }
    panic!("interactive run closed before returning to waiting");
}
