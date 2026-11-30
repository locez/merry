#[cfg(test)]
mod test_support;

#[cfg(all(test, feature = "bash-ast"))]
pub(crate) use test_support::process_tool_call;
#[cfg(test)]
pub(crate) use test_support::{
    FakeProcessRunner, ScriptedProvider, build_headless_coding, collect_runtime_step_events,
    first_pending_tool_call, fixed_process_backend, model_name, resume_headless_coding, tool_call,
    workspace_tool_call,
};
