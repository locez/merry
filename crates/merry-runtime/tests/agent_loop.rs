#[path = "agent_loop/automatic_compaction.rs"]
mod automatic_compaction;
#[path = "agent_loop/bridge_handoff.rs"]
mod bridge_handoff;
#[path = "agent_loop/child_updates.rs"]
mod child_updates;
#[path = "agent_loop/context_history.rs"]
mod context_history;
#[path = "agent_loop/diagnostics.rs"]
mod diagnostics;
#[path = "agent_loop/ephemeral_and_compaction.rs"]
mod ephemeral_and_compaction;
#[path = "agent_loop/final_output.rs"]
mod final_output;
#[path = "agent_loop/host_actions.rs"]
mod host_actions;
#[path = "agent_loop/mutation_admission.rs"]
mod mutation_admission;
#[path = "agent_loop/self_healing.rs"]
mod self_healing;
#[path = "agent_loop/stream_lifecycle.rs"]
mod stream_lifecycle;
#[path = "agent_loop/support/mod.rs"]
mod support;
#[path = "agent_loop/telemetry_retention.rs"]
mod telemetry_retention;
#[path = "agent_loop/tool_scheduling.rs"]
mod tool_scheduling;
#[path = "agent_loop/tracing.rs"]
mod tracing;
