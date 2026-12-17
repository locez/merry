//! Intrinsic coordinator Plan Mode tool definitions.

use crate::{
    RegisteredTool,
    tool::{PlanIntrinsicTool, RuntimeIntrinsicTool},
};
use merry_core::{CoreError, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[cfg(test)]
pub(crate) const COORDINATOR_PLAN_TOOL_NAMES: [&str; 3] =
    ["enter_plan_mode", "exit_plan_mode", "handoff_session"];

/// Input for `enter_plan_mode`: no parameters required.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "enter_plan_mode",
    description = "Enter Plan Mode when a task has genuine architectural ambiguity or when the user asks for a plan first. While active, `apply_patch` is restricted to `.merry/plans/<YYYYMMDD-HHMMSS>-<slug>.md`, while source edits remain blocked. Explore with `read_file` and `run_process` (normal sandbox and permission rules apply; do not mutate workspace source files via shell during planning), write your Markdown plan with `apply_patch`, and call `exit_plan_mode` for user review. Skip Plan Mode for straightforward changes."
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnterPlanModeInput {}

/// Action performed by `exit_plan_mode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExitPlanModeAction {
    /// Submit your workspace Markdown plan for user review and pause until the user responds (default).
    #[default]
    RequestReview,
    /// Mark the plan approved and exit Plan Mode in place once the user has explicitly approved in text.
    Approve,
    /// Mark the plan approved and request a clean-context session handoff (evaluated via Merry's unified permission policy).
    ApproveAndHandoff,
    /// Abandon the current plan (if any) and exit Plan Mode back to normal mode once the user asks to drop/skip planning.
    Abandon,
}

impl ExitPlanModeAction {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::RequestReview => "request_review",
            Self::Approve => "approve",
            Self::ApproveAndHandoff => "approve_and_handoff",
            Self::Abandon => "abandon",
        }
    }
}

/// Input for `exit_plan_mode`: submits a workspace Markdown plan for review or
/// finalizes Plan Mode after an explicit user response.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "exit_plan_mode",
    description = "Submit your workspace Markdown plan for user review (`action: \"request_review\"`, default), or finalize Plan Mode: after the user approves in text, prefer `action: \"approve\"` (in-place) for small/focused edits, verification/smoke tasks, or light context; use `action: \"approve_and_handoff\"` only when the user asked to hand off/orchestrate or when heavy planning context precedes substantial multi-file implementation (call `request_review` first unless the user already asked to hand off directly); use `action: \"abandon\"` if the user wants to cancel/skip planning."
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExitPlanModeInput {
    /// Lifecycle action: `request_review` (default), `approve`, `approve_and_handoff`, or `abandon`.
    #[serde(default)]
    #[schemars(
        description = "Lifecycle action. Defaults to `request_review` (present plan and pause for user review). Use `approve` (preferred default once the user approves in text) to implement in place for small/focused/verification tasks or when context is still light. Use `approve_and_handoff` only when the user asks to hand off/orchestrate or when heavy planning context precedes substantial multi-file work (evaluated via Merry's active permission policy). Use `abandon` if the user asks to cancel/skip planning."
    )]
    pub(crate) action: ExitPlanModeAction,
    /// Optional workspace-relative path to the Markdown plan file under `.merry/plans/`.
    #[serde(default)]
    #[schemars(
        description = "Optional workspace-relative path to the Markdown plan file under `.merry/plans/`. Omit to use the `.merry/plans/*.md` file written in this session. Ignored for `abandon`."
    )]
    pub(crate) file_path: Option<String>,
    /// Optional human-readable display title overriding the plan's first `# ` heading.
    #[serde(default)]
    #[schemars(
        description = "Optional human-readable title for the plan (max 200 UTF-8 bytes). Omit to derive the title from the first `# ` heading or file name."
    )]
    pub(crate) title: Option<String>,
    /// Target launch mode when `action` is `approve_and_handoff` (`orchestrate` default, or `direct`).
    #[serde(default)]
    #[schemars(
        description = "Target launch mode for the new session when `action` is `approve_and_handoff`: `orchestrate` (default, Tech Lead mode for substantial multi-file/multi-slice coding) or `direct` (single focused task, lightweight check, or narrow edit)."
    )]
    pub(crate) handoff_mode: Option<crate::SessionHandoffMode>,
    /// Brief rationale shown to permission review during `approve_and_handoff`.
    #[serde(default)]
    #[schemars(
        description = "Brief rationale shown to permission review when `action` is `approve_and_handoff`. Always provide this when requesting handoff to explain why a fresh session and the chosen `handoff_mode` are warranted now (ignored for other actions)."
    )]
    pub(crate) reason: Option<String>,
}

/// Input for `handoff_session`: distills the current non-Plan-Mode session into
/// `.merry/handoffs/<ts>-<slug>.md` and switches to a clean-context session.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "handoff_session",
    description = "Outside Plan Mode, distill the current session into `.merry/handoffs/<YYYYMMDD-HHMMSS>-<slug>.md` and hand off to a fresh clean-context session (evaluated through Merry's active permission policy). Use only when the user asks to hand off / switch sessions, or when wrapping up a heavy exploration/phase before substantial multi-file work — do not request handoff for short or trivial tasks. While Plan Mode is active, use `exit_plan_mode` (`approve` in-place, or `approve_and_handoff` when a fresh session is warranted) instead."
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HandoffSessionInput {
    /// Optional focus or scope steering what the distilled handoff document prioritizes.
    #[serde(default)]
    #[schemars(
        description = "Optional focus or scope for the distilled handoff document (e.g. remaining slices, verified anchors, or specific next task)."
    )]
    pub(crate) focus: Option<String>,
    /// Target launch mode for the fresh session (`orchestrate` default, or `direct`).
    #[serde(default)]
    #[schemars(
        description = "Target launch mode for the new session: `orchestrate` (default, Tech Lead mode for substantial multi-file/multi-slice coding) or `direct` (single focused task, lightweight check, or narrow edit)."
    )]
    pub(crate) launch_mode: Option<crate::SessionHandoffMode>,
    /// Brief rationale shown to permission review.
    #[serde(default)]
    #[schemars(
        description = "Brief rationale shown to permission review. Always provide this to explain why handing off to a fresh session and the chosen `launch_mode` are warranted now."
    )]
    pub(crate) reason: Option<String>,
}

pub(crate) fn coordinator_plan_registered_tools() -> Result<Vec<RegisteredTool>, CoreError> {
    Ok(vec![
        intrinsic_tool(
            EnterPlanModeInput::tool_spec()?,
            PlanIntrinsicTool::EnterPlanMode,
        ),
        intrinsic_tool(
            ExitPlanModeInput::tool_spec()?,
            PlanIntrinsicTool::ExitPlanMode,
        ),
        intrinsic_tool(
            HandoffSessionInput::tool_spec()?,
            PlanIntrinsicTool::HandoffSession,
        ),
    ])
}

fn intrinsic_tool(spec: ToolSpec, intrinsic: PlanIntrinsicTool) -> RegisteredTool {
    RegisteredTool::intrinsic(spec, RuntimeIntrinsicTool::Plan(intrinsic))
}
