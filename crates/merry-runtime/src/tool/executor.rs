use crate::{
    PathAccessRule, PermissionedAction, RequestedCapability,
    tool::{
        ToolExecutionOutcome, patch_evidence::WorkspacePatchProposal, proposal::ActionProposal,
    },
};
use merry_core::PendingToolCall;
use std::{future::Future, pin::Pin};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Boxed tool executor future used for object-safe async tool boundaries.
///
/// Public tool boundaries use an explicit boxed future so registered executors
/// can be stored behind [`ToolExecutor`].
pub type ToolExecutorFuture<'a> = Pin<Box<dyn Future<Output = ToolExecutionResult> + Send + 'a>>;

/// Boxed action proposal future used for object-safe async tool boundaries.
///
/// The proposal hook is runtime-owned and provider-neutral. It is intentionally
/// not rendered into provider tool specs or runtime events.
pub type ToolActionProposalFuture<'a> =
    Pin<Box<dyn Future<Output = ToolActionProposalResult> + Send + 'a>>;

/// Result returned by a runtime-owned tool executor.
///
/// [`ToolExecutionError`] represents executor infrastructure failure or
/// cooperative cancellation. Tool-domain failures should be returned as a
/// failed [`ToolExecutionOutcome`] so runtime can durably resolve the pending
/// tool call.
pub type ToolExecutionResult = Result<ToolExecutionOutcome, ToolExecutionError>;

/// Optional proposal returned before a write-classified tool can be resolved by policy.
///
/// `NoProposal` means the executor cannot provide deterministic proposal
/// evidence for this call and policy should continue with its normal decision
/// path.
pub type ToolActionProposalResult = Result<ToolActionPreflight, ToolExecutionError>;

/// Context passed to a tool executor.
///
/// The context is intentionally small for the MVP: cancellation is cooperative
/// and runtime state mutation stays owned by [`crate::Runtime::execute_tool_call`].
#[derive(Debug, Clone)]
pub struct ToolExecutionContext {
    pub(super) cancellation_token: CancellationToken,
    pub(super) approved_apply_patch: Option<WorkspacePatchProposal>,
    pub(super) approved_path_grants: Vec<PathAccessRule>,
    pub(super) approved_network_domains: Vec<String>,
    pub(super) output_sender: Option<tokio::sync::mpsc::Sender<crate::ProcessOutputChunk>>,
    pub(super) plan_mode_read_only: bool,
    pub(super) steer_notify: Option<CancellationToken>,
}

impl ToolExecutionContext {
    /// Creates a tool execution context with the provided cancellation token.
    #[must_use]
    pub fn new(cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            approved_apply_patch: None,
            approved_path_grants: Vec::new(),
            approved_network_domains: Vec::new(),
            output_sender: None,
            plan_mode_read_only: false,
            steer_notify: None,
        }
    }

    /// Returns the cancellation token for this tool execution.
    ///
    /// Executors should check this token at cancellation points and return
    /// [`ToolExecutionError::Cancelled`] when no durable result was produced.
    #[must_use]
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Borrows the approved workspace patch proposal for this execution.
    ///
    /// This is executor-internal runtime state. It is never rendered into
    /// provider-visible tool specs, tool result artifacts, or continuations.
    #[must_use]
    pub fn approved_apply_patch(&self) -> Option<&WorkspacePatchProposal> {
        self.approved_apply_patch.as_ref()
    }

    /// Returns single-action path grants approved for this exact tool execution.
    #[must_use]
    pub fn approved_path_grants(&self) -> &[PathAccessRule] {
        &self.approved_path_grants
    }

    /// Returns single-action exact network domain grants approved for this
    /// exact tool execution.
    #[must_use]
    pub fn approved_network_domains(&self) -> &[String] {
        &self.approved_network_domains
    }

    pub(crate) fn with_approved_apply_patch(mut self, patch: WorkspacePatchProposal) -> Self {
        self.approved_apply_patch = Some(patch);
        self
    }

    pub(crate) fn with_approved_path_grants(
        mut self,
        grants: impl IntoIterator<Item = PathAccessRule>,
    ) -> Self {
        self.approved_path_grants.extend(grants);
        self
    }

    pub(crate) fn with_approved_network_domains(
        mut self,
        domains: impl IntoIterator<Item = String>,
    ) -> Self {
        self.approved_network_domains.extend(domains);
        self
    }

    pub(crate) fn with_output_sender(
        mut self,
        sender: tokio::sync::mpsc::Sender<crate::ProcessOutputChunk>,
    ) -> Self {
        self.output_sender = Some(sender);
        self
    }

    pub(crate) fn output_sender(
        &self,
    ) -> Option<&tokio::sync::mpsc::Sender<crate::ProcessOutputChunk>> {
        self.output_sender.as_ref()
    }

    pub(crate) const fn with_plan_mode_read_only(mut self, active: bool) -> Self {
        self.plan_mode_read_only = active;
        self
    }

    pub(crate) const fn is_plan_mode_read_only(&self) -> bool {
        self.plan_mode_read_only
    }

    /// Attaches a level-triggered cooperative steering token for waiting tools.
    #[must_use]
    pub fn with_steer_notify(mut self, token: CancellationToken) -> Self {
        self.steer_notify = Some(token);
        self
    }

    /// Returns the level-triggered cooperative steering token, when configured.
    #[must_use]
    pub fn steer_notify(&self) -> Option<&CancellationToken> {
        self.steer_notify.as_ref()
    }
}

impl Default for ToolExecutionContext {
    fn default() -> Self {
        Self {
            cancellation_token: CancellationToken::new(),
            approved_apply_patch: None,
            approved_path_grants: Vec::new(),
            approved_network_domains: Vec::new(),
            output_sender: None,
            plan_mode_read_only: false,
            steer_notify: None,
        }
    }
}

/// Object-safe runtime tool executor boundary.
///
/// The executor returns content and status only. Runtime code records the
/// artifact, emits events, updates the ledger, and resolves the pending call.
///
/// Implementations should not call runtime mutation APIs from inside
/// [`ToolExecutor::execute`]. The runtime already owns the active-step permit
/// while this method runs.
pub trait ToolExecutor: Send + Sync {
    /// Builds read-only deterministic evidence for a proposed action.
    ///
    /// This hook must not mutate workspace, runtime, network, or process state.
    /// It exists so runtime can record a provider-neutral proposal before a
    /// mutating action is denied, approved, or otherwise reviewed. Existing
    /// tools can omit this method; the default returns no proposal.
    fn propose<'a>(
        &'a self,
        _call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolActionProposalFuture<'a> {
        Box::pin(async { Ok(ToolActionPreflight::NoProposal) })
    }

    /// Executes one pending model-requested tool call.
    ///
    /// The pending call uses Merry-owned ids, tool names, and arguments rather
    /// than provider response structs.
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a>;
}

/// Result of a tool action preflight/proposal hook.
///
/// Mutating tools use this hook before runtime policy decides whether execution
/// is allowed. Most tools return a proposal or no proposal. Tools may return a
/// durable failed outcome for provider-supplied argument errors discovered
/// during preflight, so the model receives actionable feedback instead of an
/// infrastructure failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolActionPreflight {
    /// The tool did not provide deterministic proposal evidence.
    NoProposal,
    /// The tool provided proposal evidence for policy review.
    Proposal(ActionProposal),
    /// The tool preflight produced a durable tool outcome.
    Outcome(ToolExecutionOutcome),
}

/// Structured permission requirement raised by an in-process tool when a call
/// targets a resource outside the current [`crate::WorkspaceAccessPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPermissionRequirement {
    action: PermissionedAction,
    requested: Vec<RequestedCapability>,
    reason: Option<String>,
    protected_target: bool,
}

impl ToolPermissionRequirement {
    /// Creates a new tool permission requirement.
    #[must_use]
    pub fn new(
        action: PermissionedAction,
        requested: Vec<RequestedCapability>,
        reason: Option<String>,
    ) -> Self {
        Self {
            action,
            requested,
            reason,
            protected_target: false,
        }
    }

    /// Marks this requirement as touching a built-in Merry protected path
    /// (`providers/`, `MERRY_API_KEY_FILE`, or `config.toml` / `state/` under
    /// workspace sandbox) so approval remains single-action (`Once`) and
    /// defaults to `Deny` in interactive review UIs.
    #[must_use]
    pub const fn with_protected_target(mut self) -> Self {
        self.protected_target = true;
        self
    }

    /// Returns the exact planned action requiring review.
    #[must_use]
    pub fn action(&self) -> &PermissionedAction {
        &self.action
    }

    /// Returns the requested capabilities needed for this action.
    #[must_use]
    pub fn requested(&self) -> &[RequestedCapability] {
        &self.requested
    }

    /// Returns an optional reason describing why the capability is needed.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// Consumes this requirement into its owned components.
    pub(crate) fn into_parts(
        self,
    ) -> (
        PermissionedAction,
        Vec<RequestedCapability>,
        Option<String>,
        bool,
    ) {
        (
            self.action,
            self.requested,
            self.reason,
            self.protected_target,
        )
    }
}

/// Infrastructure-level errors raised by tool executors.
///
/// Use this for cancellation, runtime-mediated permission escalations, or
/// infrastructure failures only. If the tool ran and produced a domain-level
/// failure, return a failed [`ToolExecutionOutcome`] instead.
#[derive(Debug, Error)]
pub enum ToolExecutionError {
    /// Tool execution was cancelled cooperatively.
    #[error("tool execution cancelled")]
    Cancelled,

    /// Tool requires runtime permission review before accessing an external capability.
    #[error("tool execution requires permission review")]
    PermissionRequired(Box<ToolPermissionRequirement>),

    /// Tool execution could not complete because the executor infrastructure failed.
    #[error("tool execution infrastructure error: {message}")]
    Infrastructure {
        /// Actionable executor error detail.
        message: String,
    },
}

impl ToolExecutionError {
    /// Creates an infrastructure error.
    ///
    /// Infrastructure errors leave the pending tool call unresolved.
    #[must_use]
    pub fn infrastructure(message: impl Into<String>) -> Self {
        Self::Infrastructure {
            message: message.into(),
        }
    }

    /// Requests runtime permission review before retrying the tool execution.
    #[must_use]
    pub fn permission_required(requirement: ToolPermissionRequirement) -> Self {
        Self::PermissionRequired(Box::new(requirement))
    }
}
