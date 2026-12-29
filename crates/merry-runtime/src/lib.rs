//! Runtime session orchestration for Merry.
//!
//! This crate owns the MVP runtime facade for session execution:
//!
//! - [`Runtime`] and [`RuntimeBuilder`] construct a session-scoped runtime.
//! - [`StepInput`], [`StepContext`], and [`RuntimeJournalEventStream`] drive one
//!   provider-neutral runtime step at a time.
//! - [`Tool`] defines the typed application-tool path; [`RegisteredTool`] and
//!   [`ToolExecutor`] define the runtime-owned integration path.
//! - [`Runtime::read_tool_output`] and [`Runtime::read_tool_output_preview`]
//!   expose session-owned tool outputs without leaking provider wire formats.
//!
//! A few lower-level primitives are currently public because the in-memory MVP
//! still needs explicit composition and tests around structured state:
//! [`ContextCompiler`] and context entries.
//! Treat these as unstable implementation-facing surfaces unless a [`Runtime`]
//! method provides the same read or mutation path.
//!
//! Runtime state is structured and recorded before observable events are
//! emitted. The crate boundary is intentionally provider-neutral. Provider
//! adapters normalize requests and events in `merry-llm`/provider crates
//! rather than storing provider response formats here.

mod access_policy;
mod action_policy;
pub mod agent;
mod bridge;
mod checkpoint;
mod compaction;
mod context;
mod durable_memory;
mod error;
mod events;
mod final_output;
mod git_worktree;
mod handoff;
mod hooks;
mod live_policy;
mod media;
mod model_completion;
mod model_config;
mod network_policy;
mod permission;
mod plan;
mod process;
mod process_background_tool;
mod process_tool;
mod profile;
mod prompt;
mod runtime;
#[cfg(test)]
mod schema_contract;
mod session;
mod session_projection;
mod session_store;
mod skill;
mod step;
mod subagent;
mod text;
mod todo;
mod token_estimate;
mod tool;
mod tool_admission;
mod tool_api;
mod tool_catalog;
mod tool_input;
mod tool_input_validation;
mod trajectory;
mod user_input;
pub(crate) mod workspace_exclude;
mod workspace_scope;

pub use access_policy::{
    PathAccessDecision, PathDenialReason, PathEvaluation, WorkspaceAccessPolicy,
    extract_product_private_paths, is_git_metadata_path, is_protected_host_path_for_persistence,
    is_protected_in_unrestricted_mode, normalize_path_lexically, once_grants_cover_path,
    resolve_path_with_existing_ancestor,
};
pub use agent::{
    Agent, AgentCapabilities, AgentConfig, AgentControl, AgentError, AgentEventStream, AgentInput,
    AgentInputItem, AgentInputSnapshot, AgentLoopBlockedReason, AgentLoopConfig,
    AgentLoopConfigError, AgentLoopStatus, AgentModelSelection, AgentProcessExecutionUpdate,
    AgentRun, AgentRunMessage, AgentSettingsUpdate, AgentSubagentSettings, AgentTurnResult,
    BridgePolicy, DEFAULT_AGENT_LOOP_MAX_MODEL_TURNS, InputDelivery, InterruptReason,
    QueuedInputId, StructuredOutputRetryPolicy, ToolFailurePolicy, TurnBudget, TurnRequest,
};
pub use checkpoint::{
    CheckpointError, CheckpointId, CheckpointRef, CheckpointRefId, CheckpointRefManifest,
    CheckpointSequenceRange, CheckpointSourceKind,
};
pub use compaction::{
    CitationCompactionInput, CitationCompactionPolicy, CompactionError, CompactionOutcome,
    CompactionPrompt, ResolvedCitationCompactionBudget, citation_compaction_tail_directive,
};
pub use context::{
    AUTO_COMPACT_THRESHOLD_PERCENT, CatalogContextWindowHint, CheckpointDecision,
    CompactedCheckpoint, CompactedCheckpointSummary, CompiledContext, CompiledContextSection,
    ContextBudget, ContextCompiler, ContextEntry, ContextError, ContextSummary,
    DEFAULT_CONTEXT_WINDOW_FALLBACK_TOKENS, GlobalInstructionSection, GlobalInstructions,
    MAX_GLOBAL_INSTRUCTIONS_BYTES, ProjectRules, ResolvedContextWindow, SessionContextSnapshot,
    TaskAnchor, bundled_model_context_window, decide_checkpoint, resolve_context_window,
    resolve_effective_context_window, resolve_effective_context_window_with_hint,
};
pub use durable_memory::{DurableMemory, DurableMemoryError, MemoryLayout, MemoryWriteKind};
pub use error::RuntimeError;
pub use events::{RuntimeEventStream, RuntimeJournalEventStream};
pub use final_output::{
    FINAL_OUTPUT_TOOL_NAME, FinalOutput, FinalOutputContract, FinalOutputContractError,
    StructuredOutputConfig, StructuredOutputMode,
};
pub use git_worktree::resolve_verified_linked_worktree_common_dir;
pub use handoff::{HandoffDistillOutcome, PendingSessionHandoff};
pub use hooks::{
    AfterModelDecision, AfterModelStepContext, AfterToolCallContext, AfterToolDecision,
    BeforeModelDecision, BeforeModelStepContext, BeforeToolCallContext, BeforeToolDecision,
    HookDecision, HookError, HookFuture, HookInvocation, HookInvocationId, HookPoint, HookRegistry,
    HookRequest, HookSubscriptions, RuntimeHookHandler, ToolHookFilter,
};
pub use live_policy::{ChildWorkspacePolicyOverride, LivePolicyBaseline, LivePolicyHandle};
pub use media::{
    AdaptedMedia, DefaultMediaProcessor, DefaultProviderFileCache, MediaBlobStore,
    MediaBytesLoader, MediaHandle, MediaProcessor, MediaStoreFuture, ProviderFileCache,
    StoredMediaRef,
};
pub use merry_core::{
    ApprovalScope, ArtifactId, CapabilityPolicy, ContextWindowSource, ImageSummary, MediaKind,
    MediaSummary, MimeType, ToolOutput, ToolOutputKind, ToolOutputPreview, ToolOutputStream,
    ToolSpec,
};
pub use model_config::RuntimeModelRole;
pub use network_policy::{
    NetworkAccessDecision, NetworkAccessPolicy, is_explicit_local_network_host,
    normalize_network_domain,
};
pub use permission::{
    ActivePermissionGrants, ChannelPermissionAdmissionSource, HostFallbackReason, HostIntegration,
    LivePermissionGovernance, MAX_PERMISSION_USER_NOTE_BYTES, MAX_SESSION_REVIEW_GUIDANCE,
    PermissionActor, PermissionAdmissionContext, PermissionAdmissionDecision,
    PermissionAdmissionError, PermissionAdmissionFuture, PermissionAdmissionReview,
    PermissionAdmissionReviewSource, PermissionAdmissionSource, PermissionRequest,
    PermissionReviewMode, PermissionReviewRequest, PermissionReviewResponse,
    PermissionReviewResponseError, PermissionReviewRisk, PermissionReviewRules,
    PermissionUserAuthorization, PermissionedAction, RequestedCapability, RequestedPathCapability,
    ReviewGuidanceDecision, ReviewGuidanceEntry, ReviewGuidanceId, RuntimeTrustLevel,
    SessionHandoffMode, SessionReviewGuidance, WorkspaceReviewNotes, parse_permission_request,
    request_permissions_tool, validate_permission_user_note,
};
pub use plan::PlanError;
pub use process::{
    AcceptedLocalWorkspaceProcessAdmission, ActionReviewTrigger, BackgroundProcessControl,
    BackgroundProcessFuture, BackgroundProcessId, BackgroundProcessLookupError,
    BackgroundProcessState, BackgroundProcessStop, BackgroundProcessSummary, BackgroundReadQuery,
    BackgroundReadRange, BackgroundReadResult, BackgroundReadStream, BackgroundStreamWindow,
    CapturedProcessStream, DEFAULT_PROCESS_WAIT_TIMEOUT_SECS, LocalWorkspaceProcessSandboxProfile,
    MAX_PROCESS_ARG_BYTES, MAX_PROCESS_ARGV_ITEMS, MAX_PROCESS_CWD_BYTES,
    MAX_PROCESS_OUTPUT_LIMIT_BYTES, MAX_PROCESS_STDIN_TEXT_BYTES, MAX_PROCESS_WAIT_TIMEOUT_SECS,
    PermissionedProcessRunnerFactory, ProcessActionError, ProcessActionIntent, ProcessEnvPolicy,
    ProcessExecutionEvidence, ProcessExitStatus, ProcessOutputChunk, ProcessOutputEnvelope,
    ProcessOutputSink, ProcessOutputStream, ProcessPermissionProfileId, ProcessRunner,
    ProcessRunnerContext, ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
    ProcessRunnerResult, ShellPathReference, StaticPermissionedProcessRunnerFactory,
    classify_process_action_review_triggers, extract_shell_path_references,
    host_shell_chain_separator, host_shell_has_unix_utilities, host_shell_name,
    is_low_risk_process_action_intent, is_read_only_shell_process_action_intent,
    process_output_head_tail_split, shell_command_for_argv, shell_command_from_argv,
    summarize_action_review_triggers,
};
pub use process::{
    PreparedProcessPermission, ProcessPathGrant, ProcessPathGrantConstraint,
    ProcessSessionPermissionSnapshot, ProcessSessionPermissionView, ProcessSessionPermissions,
    SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
    SessionPermissionedProcessRunnerFactory,
};
pub use process_background_tool::{read_background_process_tool, stop_background_process_tool};
pub use process_tool::{ProcessCommandToolError, process_command_tool};
pub use profile::{
    AcceptedLocalWorkspaceProcessRunnerProfile, PathAccess, PathAccessRule, PathAccessRuleSource,
    RuntimeCapabilities, RuntimeProfile, RuntimeProfileBuilder, RuntimeProfileError,
};
pub use prompt::{
    EphemeralContextScope, EphemeralTurnContext, PromptBlock, PromptError, PromptProfile,
    ReasoningVisibility, subagent_base_instructions,
};
pub use runtime::{ArchiveConfig, CompactionConfig, HistoryRetention, Runtime, RuntimeBuilder};
pub use session_projection::SessionTranscriptItem;
pub use session_store::{
    FileSessionStore, InMemorySessionStore, IntoSessionStore, SessionBlobEntry, SessionBlobKey,
    SessionBlobPrefix, SessionPreview, SessionPreviewMessage, SessionPreviewRole,
    SessionReservation, SessionReservationGuard, SessionStore, SessionStoreError,
    SessionStoreFuture,
};
pub use skill::{
    FrontmatterError, SkillCatalog, SkillError, SkillLoadWarning, SkillLoadWarningReason,
    SkillMetadata,
};
pub use step::StepContext;
pub use subagent::{
    BackgroundHandoffNotice, BuiltChildAgent, CancelSubagentsInput, ChildAgentFactory,
    ChildAgentInput, ChildWorkspaceScope, ContextFileRef, DEFAULT_FOREGROUND_WAIT_BUDGET_SECS,
    DEFAULT_MIN_MODEL_TURNS, LiveAgentEnv, MAX_CONTEXT_FILE_REFS, MAX_CONTEXT_FILES_TOTAL_BYTES,
    PreloadedContextFile, RejectedSubagentView, ResumableChildSession, RoleProviderSnapshot,
    SUBAGENT_HANDOFF_CONTEXT_ID, SendSubagentMessageInput, SendSubagentMessageOptions,
    SendSubagentMessageOutcome, SendSubagentMessageOutput, SendSubagentMessageToolOutput,
    SpawnSubagentTaskInput, SpawnSubagentsInput, SpawnSubagentsOutput, SpawnSubagentsToolOutput,
    SpawnWaitMode, SpawnedSubagentStatusLabel, SpawnedSubagentToolView, SpawnedSubagentView,
    SubagentActivityHub, SubagentActivityReceiver, SubagentCommandSummary, SubagentConfig,
    SubagentError, SubagentInspectSession, SubagentLimitBehavior, SubagentManager,
    SubagentMessageDelivery, SubagentPersistencePolicy, SubagentResultView, SubagentStatusLabel,
    SubagentStatusView, SubagentTaskSpec, SubagentToolStatusView, TreeSettleSender, TreeSlotPool,
    WaitMode, WaitSubagentsInput, WaitSubagentsOutput, WaitSubagentsToolOutput, child_agent_config,
    preload_context_files, render_subagent_handoff, subagent_registered_tools,
    subagent_registered_tools_with_roles, subagent_tool_specs,
};
pub use tool::{
    ActionExecutionEvidence, ActionProposal, ActionProposalError, ActionProposalEvidence,
    RegisteredTool, ToolActionKind, ToolActionPreflight, ToolActionProposalFuture,
    ToolActionProposalResult, ToolConcurrency, ToolExecutionContext, ToolExecutionError,
    ToolExecutionOutcome, ToolExecutionResult, ToolExecutor, ToolExecutorFuture,
    ToolPermissionRequirement, ToolRunner, UNTRUSTED_DATA_CLOSE_PREFIX, UNTRUSTED_DATA_OPEN_PREFIX,
    UntrustedFence, WorkspacePatchChangeEvidence, WorkspacePatchExecutionEvidence,
    WorkspacePatchProposal, fence_untrusted_text,
};
pub use tool_admission::ToolAdmission;
pub use tool_api::{Tool, ToolBuildError};
pub use tool_catalog::LoadedSession;
pub use user_input::{
    MAX_USER_IMAGE_DIMENSION, MAX_USER_IMAGE_PIXELS, MAX_USER_IMAGE_PNG_BYTES,
    MAX_USER_IMAGE_TOTAL_PNG_BYTES, MAX_USER_IMAGES, StepInput, UserMediaInput, UserMediaSource,
    UserMessageInput, normalize_line_endings, sanitize_freeform_text, user_image_label,
};
