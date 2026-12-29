//! Effect and exit enums emitted by TUI input/pointer handlers and consumed by the controller.

use super::super::{
    handoff_launch::HandoffLaunchSpec, input::TuiSubmission, plan_controller::PlanEffect,
    preferences::TuiPreferences, provider_overlay::ProviderOverlayAction,
    session_picker::SessionPickerCommand, settings_permissions::SavedWorkspacePermissionItem,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerExit {
    Quit,
    TerminalClosed,
    NewSession,
    SwitchSession(merry_app::session_list::TuiSessionMetadata),
    Handoff(HandoffLaunchSpec),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerEffect {
    None,
    Submit(TuiSubmission),
    SetPendingPaused(bool),
    UpdatePendingInput {
        id: u64,
        text: String,
        resume: bool,
    },
    RemovePendingInput {
        id: u64,
        resume: Option<bool>,
    },
    FlushPendingInputs,
    RunUserShell(String),
    CancelUserShell,
    PasteImage,
    AttachFile(String),
    AttachPastedPaths {
        raw_text: String,
        paths: Vec<String>,
        draft_generation: u64,
    },
    LoadCommandOutput(merry::events::ToolCallId),
    LoadArchiveSegment(u32),
    CopyText(String),
    CopyTextTooLarge,
    OpenUrl(String),
    Interrupt,
    PersistPreferences(TuiPreferences),
    ApplyRuntimePreferences(TuiPreferences),
    ApplyProviderTier {
        alias: String,
        tier: Option<String>,
        spec: merry::providers::ProviderTierSpec,
    },
    #[cfg(feature = "web")]
    OpenSessionInBrowser,
    RefreshModelCards,
    Provider(ProviderOverlayAction),
    Plan(PlanEffect),
    ResolvePermission {
        approval_id: String,
        action: crate::permission_prompt::PermissionOptionAction,
        note: Option<String>,
    },
    RefreshPermissions,
    TrustWorkspaceReadWrite,
    RevokeSessionGrant(merry::permissions::SessionGrantId),
    ClearSessionGrants,
    RevokeReviewGuidance(merry::permissions::ReviewGuidanceId),
    DeleteSavedWorkspacePermission(SavedWorkspacePermissionItem),
    NewSession,
    ResumeSession,
    RenameSession(String),
    SessionPickerAction(SessionPickerCommand),
    CompactContext {
        focus: Option<String>,
    },
    StartHandoff {
        focus: Option<String>,
    },
    ConfirmHandoff(HandoffLaunchSpec),
    SaveSession,
    ShowTasks,
    RefreshSubagents,
    SendSubagentMessage {
        agent_id: String,
        message: String,
    },
    CancelSubagent(String),
    InspectBackgroundProcess(String),
    StopBackgroundProcess(String),
    Quit,
}
