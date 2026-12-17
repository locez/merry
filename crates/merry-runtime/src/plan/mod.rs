//! Session-scoped Markdown Plan Mode state machine and intrinsic tools.

pub(crate) mod path;
pub(crate) mod tools;
mod tracker;

pub(crate) use path::{
    WorkspaceDocScope, is_merry_plans_path, is_plan_mode_allowed_doc_path,
    plan_file_name_from_workspace_path, read_workspace_doc_file_blocking, resolve_plan_title,
    validate_plan_file_name, validate_plan_mode_doc_path, validate_title,
};
pub(crate) use tools::{
    EnterPlanModeInput, ExitPlanModeAction, ExitPlanModeInput, HandoffSessionInput,
};
pub use tracker::PlanError;
pub(crate) use tracker::{PersistedPlanModeState, PlanSessionState};

pub(crate) fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}
