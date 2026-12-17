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
    description = "Submit your workspace Markdown plan for user review (`action: \"request_review\"`, default), or finalize Plan Mode: use `action: \"approve\"` after the user explicitly approves in text to unlock source edits in place, `action: \"approve_and_handoff\"` to switch to a clean-context session (evaluated through Merry's active permission policy — call `request_review` first unless the user already asked to hand off directly), or `action: \"abandon\"` if the user wants to cancel/skip planning."
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExitPlanModeInput {
    /// Lifecycle action: `request_review` (default), `approve`, `approve_and_handoff`, or `abandon`.
    #[serde(default)]
    #[schemars(
        description = "Lifecycle action. Defaults to `request_review` (present plan and pause for user review). Use `approve` to exit Plan Mode in place once the user has explicitly approved in text. Use `approve_and_handoff` to switch to a clean-context session (evaluated through Merry's active permission policy: automatic under `always_approve` or `auto` when aligned with user direction, or confirmed via `ask`). Use `abandon` if the user asks to cancel/skip planning."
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
        description = "Target launch mode for the new session when `action` is `approve_and_handoff`: `orchestrate` (default, Tech Lead mode) or `direct`."
    )]
    pub(crate) handoff_mode: Option<crate::SessionHandoffMode>,
    /// Optional brief rationale shown to permission review during `approve_and_handoff`.
    #[serde(default)]
    #[schemars(
        description = "Optional brief rationale explaining why handing off now (shown to permission review when `action` is `approve_and_handoff`)."
    )]
    pub(crate) reason: Option<String>,
}

/// Input for `handoff_session`: distills the current non-Plan-Mode session into
/// `.merry/handoffs/<ts>-<slug>.md` and switches to a clean-context session.
#[merry_tools_macros::tool(
    crate = "crate",
    name = "handoff_session",
    description = "Outside Plan Mode, distill the current session into `.merry/handoffs/<YYYYMMDD-HHMMSS>-<slug>.md` and hand off to a fresh clean-context session (evaluated through Merry's active permission policy). Use when the user asks to hand off / switch to an orchestrated execution session, or when wrapping up a long exploration/phase cleanly into a fresh session. While Plan Mode is active, use `exit_plan_mode` with `action: \"approve_and_handoff\"` instead."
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
        description = "Target launch mode for the new session: `orchestrate` (default, Tech Lead mode) or `direct`."
    )]
    pub(crate) launch_mode: Option<crate::SessionHandoffMode>,
    /// Optional brief rationale shown to permission review.
    #[serde(default)]
    #[schemars(
        description = "Optional brief rationale explaining why handing off to a fresh session now (evaluated by Merry's active permission policy)."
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
