use super::handoff::{ContextFileRef, MAX_CONTEXT_FILE_REFS};
use super::protocol::SubagentPersistencePolicy;
use crate::FinalOutputContract;
use merry_core::ToolName;
use merry_llm::ReasoningEffort;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use thiserror::Error;

/// Default foreground wait budget in seconds before handing off to background.
pub const DEFAULT_FOREGROUND_WAIT_BUDGET_SECS: u64 = 120;

/// Maximum UTF-8 task text size accepted for one child task.
pub(crate) const MAX_TASK_BYTES: usize = 16 * 1024;
/// Default minimum model-turn budget for a generic child task.
pub const DEFAULT_MIN_MODEL_TURNS: u32 = 1;
/// Default maximum number of concurrent child agents.
pub(crate) const DEFAULT_MAX_THREADS: usize = 6;
/// Default child delegation depth.
pub(crate) const DEFAULT_MAX_DEPTH: u8 = 1;

/// Validation errors for subagent task contracts and configuration.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SubagentError {
    /// The delegated task text was blank.
    #[error("task must not be blank")]
    BlankTask,
    /// The delegated task text exceeded the 16 KiB UTF-8 limit.
    #[error("task is longer than the allowed maximum")]
    TaskTooLong,
    /// The delegated task has no allowed model turns.
    #[error("max_model_turns must be greater than zero")]
    ZeroMaxModelTurns,
    /// The delegated task requested more turns than the configured runtime limit.
    #[error("max_model_turns {requested} exceeds configured maximum {maximum}")]
    ExceedsConfiguredMaxModelTurns { requested: u32, maximum: u32 },
    /// The delegated task requested fewer turns than the configured minimum.
    #[error("max_model_turns {requested} is below configured minimum {minimum}")]
    BelowConfiguredMinModelTurns { requested: u32, minimum: u32 },
    /// The configured minimum is not a valid value.
    #[error("minimum max_model_turns must be greater than zero")]
    ZeroMinModelTurns,
    /// The configured minimum is greater than the configured maximum.
    #[error("minimum max_model_turns {minimum} exceeds configured maximum {maximum}")]
    MinExceedsMaxModelTurns { minimum: u32, maximum: u32 },
    /// A path scope was not a normalized workspace-relative path.
    #[error("scope path must be relative and normalized: {path}")]
    InvalidScopePath {
        /// Rejected path display string.
        path: String,
    },
    /// Two child tasks may write the same path tree.
    #[error("overlapping write scope between task {first_index} and task {second_index}: {path}")]
    OverlappingWriteScope {
        /// Index of the first conflicting task.
        first_index: usize,
        /// Index of the second conflicting task.
        second_index: usize,
        /// Conflicting write path from the first task.
        path: String,
    },
    /// A child task requested a capability outside the parent's effective envelope.
    #[error("child task capability expansion is not allowed for {field}: {value}")]
    CapabilityExpansion {
        /// Capability category that attempted to expand.
        field: &'static str,
        /// Requested capability value.
        value: String,
    },
    /// The subagent runtime was configured with no possible concurrency.
    #[error("subagent max_threads must be greater than zero")]
    ZeroMaxThreads,
    /// The subagent runtime was configured with no child depth.
    #[error("subagent max_depth must be greater than zero")]
    ZeroMaxDepth,
    /// A context file reference was invalid or outside workspace-relative rules.
    #[error("invalid context_files entry (expected relative path or path:start-end): {value}")]
    InvalidContextFileRef {
        /// Rejected context file reference.
        value: String,
    },
    /// Too many context file references were supplied for one child task.
    #[error("context_files exceeds maximum of {maximum} entries")]
    TooManyContextFiles {
        /// Configured entry cap.
        maximum: usize,
    },
    /// A child timeout_secs value was zero.
    #[error("timeout_secs must be greater than zero")]
    ZeroTimeoutSecs,
    /// A foreground wait budget value was zero.
    #[error("foreground_wait_budget_secs must be greater than zero")]
    ZeroForegroundBudgetSecs,
    /// A child max_total_tokens value was zero.
    #[error("max_total_tokens must be greater than zero")]
    ZeroMaxTotalTokens,
    /// A child role name contained invalid characters.
    #[error("invalid subagent role name: {role}")]
    InvalidRoleName {
        /// Rejected role name.
        role: String,
    },
}

/// Admission behavior when a spawn request exceeds `max_threads`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubagentLimitBehavior {
    /// Queue excess children until an active slot frees up (default).
    #[default]
    Queue,
    /// Immediately reject excess children when `max_threads` is already full.
    Fail,
}

/// Runtime configuration for subagent delegation limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentConfig {
    max_threads: usize,
    max_depth: u8,
    min_model_turns: u32,
    max_model_turns: Option<u32>,
    default_timeout_secs: Option<u64>,
    foreground_wait_budget_secs: u64,
    limit_behavior: SubagentLimitBehavior,
    max_total_tokens: Option<u64>,
}

impl SubagentConfig {
    /// Creates validated subagent limit configuration.
    pub fn new(max_threads: usize, max_depth: u8) -> Result<Self, SubagentError> {
        if max_threads == 0 {
            return Err(SubagentError::ZeroMaxThreads);
        }
        if max_depth == 0 {
            return Err(SubagentError::ZeroMaxDepth);
        }
        Ok(Self {
            max_threads,
            max_depth,
            min_model_turns: DEFAULT_MIN_MODEL_TURNS,
            max_model_turns: None,
            default_timeout_secs: None,
            foreground_wait_budget_secs: DEFAULT_FOREGROUND_WAIT_BUDGET_SECS,
            limit_behavior: SubagentLimitBehavior::Queue,
            max_total_tokens: None,
        })
    }

    /// Sets admission behavior when a batch exceeds `max_threads`.
    #[must_use]
    pub fn with_limit_behavior(mut self, behavior: SubagentLimitBehavior) -> Self {
        self.limit_behavior = behavior;
        self
    }

    /// Sets an optional per-child cumulative token circuit breaker.
    pub fn with_max_total_tokens(
        mut self,
        max_total_tokens: Option<u64>,
    ) -> Result<Self, SubagentError> {
        if max_total_tokens == Some(0) {
            return Err(SubagentError::ZeroMaxTotalTokens);
        }
        self.max_total_tokens = max_total_tokens;
        Ok(self)
    }

    /// Sets an optional default wall-clock timeout in seconds for child tasks.
    pub fn with_default_timeout_secs(
        mut self,
        timeout_secs: Option<u64>,
    ) -> Result<Self, SubagentError> {
        if timeout_secs == Some(0) {
            return Err(SubagentError::ZeroTimeoutSecs);
        }
        self.default_timeout_secs = timeout_secs;
        Ok(self)
    }

    /// Sets the foreground wait budget in seconds before `wait: "all" | "any"`
    /// gracefully hands off running children to the background.
    pub fn with_foreground_wait_budget_secs(
        mut self,
        budget_secs: u64,
    ) -> Result<Self, SubagentError> {
        if budget_secs == 0 {
            return Err(SubagentError::ZeroForegroundBudgetSecs);
        }
        self.foreground_wait_budget_secs = budget_secs;
        Ok(self)
    }

    /// Replaces the optional default model-turn budget inherited by child tasks
    /// that omit an explicit `max_model_turns` value (`None` = unbounded).
    pub fn with_max_model_turns(
        mut self,
        max_model_turns: Option<u32>,
    ) -> Result<Self, SubagentError> {
        if let Some(max) = max_model_turns {
            if max == 0 {
                return Err(SubagentError::ZeroMaxModelTurns);
            }
            if self.min_model_turns > max {
                return Err(SubagentError::MinExceedsMaxModelTurns {
                    minimum: self.min_model_turns,
                    maximum: max,
                });
            }
        }
        self.max_model_turns = max_model_turns;
        Ok(self)
    }

    /// Replaces the minimum model-turn budget accepted for explicit child tasks.
    pub fn with_min_model_turns(mut self, min_model_turns: u32) -> Result<Self, SubagentError> {
        if min_model_turns == 0 {
            return Err(SubagentError::ZeroMinModelTurns);
        }
        if let Some(max) = self.max_model_turns
            && min_model_turns > max
        {
            return Err(SubagentError::MinExceedsMaxModelTurns {
                minimum: min_model_turns,
                maximum: max,
            });
        }
        self.min_model_turns = min_model_turns;
        Ok(self)
    }

    /// Replaces both model-turn bounds in one validated operation (`None` = unbounded max).
    pub fn with_model_turn_bounds(
        mut self,
        min_model_turns: u32,
        max_model_turns: Option<u32>,
    ) -> Result<Self, SubagentError> {
        if min_model_turns == 0 {
            return Err(SubagentError::ZeroMinModelTurns);
        }
        if let Some(max) = max_model_turns {
            if max == 0 {
                return Err(SubagentError::ZeroMaxModelTurns);
            }
            if min_model_turns > max {
                return Err(SubagentError::MinExceedsMaxModelTurns {
                    minimum: min_model_turns,
                    maximum: max,
                });
            }
        }
        self.min_model_turns = min_model_turns;
        self.max_model_turns = max_model_turns;
        Ok(self)
    }

    /// Validates one optional child budget against this runtime configuration.
    pub fn validate_task_max_model_turns(
        self,
        requested: Option<u32>,
    ) -> Result<(), SubagentError> {
        validate_task_max_model_turns(requested, self.min_model_turns, self.max_model_turns)
    }

    /// Returns the minimum model-turn budget accepted for an explicit child task.
    #[must_use]
    pub fn min_model_turns(self) -> u32 {
        self.min_model_turns
    }

    /// Returns the maximum number of child agents allowed to run concurrently.
    #[must_use]
    pub fn max_threads(self) -> usize {
        self.max_threads
    }

    /// Returns the maximum allowed child delegation depth.
    #[must_use]
    pub fn max_depth(self) -> u8 {
        self.max_depth
    }

    /// Returns the optional default maximum number of model turns for one child task.
    #[must_use]
    pub fn max_model_turns(self) -> Option<u32> {
        self.max_model_turns
    }

    /// Returns the optional default wall-clock timeout in seconds for child tasks.
    #[must_use]
    pub fn default_timeout_secs(self) -> Option<u64> {
        self.default_timeout_secs
    }

    /// Returns the foreground wait budget in seconds.
    #[must_use]
    pub fn foreground_wait_budget_secs(self) -> u64 {
        self.foreground_wait_budget_secs
    }

    /// Returns admission behavior when `max_threads` is full.
    #[must_use]
    pub fn limit_behavior(self) -> SubagentLimitBehavior {
        self.limit_behavior
    }

    /// Returns the optional per-child cumulative token circuit breaker.
    #[must_use]
    pub fn max_total_tokens(self) -> Option<u64> {
        self.max_total_tokens
    }
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            max_threads: DEFAULT_MAX_THREADS,
            max_depth: DEFAULT_MAX_DEPTH,
            min_model_turns: DEFAULT_MIN_MODEL_TURNS,
            max_model_turns: None,
            default_timeout_secs: None,
            foreground_wait_budget_secs: DEFAULT_FOREGROUND_WAIT_BUDGET_SECS,
            limit_behavior: SubagentLimitBehavior::Queue,
            max_total_tokens: None,
        }
    }
}

/// Parent-authored specification for a child agent task.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentTaskSpec {
    display_name: Option<String>,
    role: Option<String>,
    task: String,
    max_model_turns: Option<u32>,
    max_model_turns_explicit: bool,
    timeout_secs: Option<u64>,
    max_total_tokens: Option<u64>,
    allowed_tools: Vec<ToolName>,
    allowed_tools_explicit: bool,
    read_scope: Vec<PathBuf>,
    read_scope_explicit: bool,
    write_scope: Vec<PathBuf>,
    write_scope_explicit: bool,
    forbidden_paths: Vec<PathBuf>,
    forbidden_paths_explicit: bool,
    context_files: Vec<ContextFileRef>,
    expected_output: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    working_dir: Option<PathBuf>,
    persistence: SubagentPersistencePolicy,
    final_output_contract: Option<FinalOutputContract>,
}

pub(crate) fn validate_task_max_model_turns(
    requested: Option<u32>,
    minimum: u32,
    maximum: Option<u32>,
) -> Result<(), SubagentError> {
    if minimum == 0 {
        return Err(SubagentError::ZeroMinModelTurns);
    }
    if let Some(max) = maximum {
        if max == 0 {
            return Err(SubagentError::ZeroMaxModelTurns);
        }
        if minimum > max {
            return Err(SubagentError::MinExceedsMaxModelTurns {
                minimum,
                maximum: max,
            });
        }
    }
    let Some(requested) = requested else {
        return Ok(());
    };
    if requested == 0 {
        return Err(SubagentError::ZeroMaxModelTurns);
    }
    if requested < minimum {
        return Err(SubagentError::BelowConfiguredMinModelTurns { requested, minimum });
    }
    if let Some(maximum) = maximum
        && requested > maximum
    {
        return Err(SubagentError::ExceedsConfiguredMaxModelTurns { requested, maximum });
    }
    Ok(())
}

impl SubagentTaskSpec {
    /// Creates a child task specification from validated task text and optional model-turn bound.
    pub fn new(
        task: impl Into<String>,
        max_model_turns: Option<u32>,
    ) -> Result<Self, SubagentError> {
        let task = task.into();
        validate_task_text(&task)?;
        if max_model_turns == Some(0) {
            return Err(SubagentError::ZeroMaxModelTurns);
        }
        Ok(Self {
            display_name: None,
            role: None,
            task,
            max_model_turns,
            max_model_turns_explicit: max_model_turns.is_some(),
            timeout_secs: None,
            max_total_tokens: None,
            allowed_tools: Vec::new(),
            allowed_tools_explicit: false,
            read_scope: Vec::new(),
            read_scope_explicit: false,
            write_scope: Vec::new(),
            write_scope_explicit: false,
            forbidden_paths: Vec::new(),
            forbidden_paths_explicit: false,
            context_files: Vec::new(),
            expected_output: None,
            reasoning_effort: None,
            working_dir: None,
            persistence: SubagentPersistencePolicy::InheritParent,
            final_output_contract: None,
        })
    }

    pub(crate) fn with_max_model_turns_unchecked(mut self, max_model_turns: Option<u32>) -> Self {
        self.max_model_turns = max_model_turns;
        if max_model_turns.is_none() {
            self.max_model_turns_explicit = false;
        }
        self
    }

    /// Marks whether `max_model_turns` was explicitly requested by the parent
    /// (as opposed to filled from the runtime default).
    #[must_use]
    pub fn with_max_model_turns_explicit(mut self, explicit: bool) -> Self {
        self.max_model_turns_explicit = explicit && self.max_model_turns.is_some();
        self
    }

    /// Returns true when the parent explicitly requested `max_model_turns`.
    #[must_use]
    pub const fn max_model_turns_is_explicit(&self) -> bool {
        self.max_model_turns_explicit
    }

    /// Returns the optional cumulative token circuit breaker for this task.
    #[must_use]
    pub const fn max_total_tokens(&self) -> Option<u64> {
        self.max_total_tokens
    }

    /// Sets an optional cumulative token circuit breaker for this task.
    #[must_use]
    pub fn with_max_total_tokens(mut self, max_total_tokens: Option<u64>) -> Self {
        self.max_total_tokens = max_total_tokens.filter(|value| *value > 0);
        self
    }

    /// Returns the optional role name requested for this child task.
    #[must_use]
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// Returns the optional wall-clock timeout in seconds for this child task.
    #[must_use]
    pub const fn timeout_secs(&self) -> Option<u64> {
        self.timeout_secs
    }

    /// Returns the validated workspace-relative `context_files` references to preload.
    #[must_use]
    pub fn context_files(&self) -> &[ContextFileRef] {
        &self.context_files
    }

    /// Returns the child work description.
    ///
    /// Workspace capability belongs to the structured scope fields and the
    /// runtime-derived scope context, not this task text.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.task
    }

    /// Returns the optional maximum number of child model turns (`None` = unbounded).
    #[must_use]
    pub fn max_model_turns(&self) -> Option<u32> {
        self.max_model_turns
    }

    /// Returns the provider/tool names the child may use.
    #[must_use]
    pub fn allowed_tools(&self) -> &[ToolName] {
        &self.allowed_tools
    }

    #[must_use]
    pub fn allowed_tools_are_explicit(&self) -> bool {
        self.allowed_tools_explicit
    }

    pub(crate) fn read_scope_is_explicit(&self) -> bool {
        self.read_scope_explicit
    }

    /// Returns whether the parent explicitly supplied the write scope,
    /// including an explicit empty scope for a read-only child.
    #[must_use]
    pub fn write_scope_is_explicit(&self) -> bool {
        self.write_scope_explicit
    }

    pub(crate) fn forbidden_paths_are_explicit(&self) -> bool {
        self.forbidden_paths_explicit
    }

    /// Returns the optional compact display name.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Returns the workspace-relative read scope.
    #[must_use]
    pub fn read_scope(&self) -> &[PathBuf] {
        &self.read_scope
    }

    /// Returns the workspace-relative write scope.
    #[must_use]
    pub fn write_scope(&self) -> &[PathBuf] {
        &self.write_scope
    }

    /// Returns workspace-relative paths the child must not access.
    #[must_use]
    pub fn forbidden_paths(&self) -> &[PathBuf] {
        &self.forbidden_paths
    }

    /// Returns the optional expected-output instruction.
    #[must_use]
    pub fn expected_output(&self) -> Option<&str> {
        self.expected_output.as_deref()
    }

    /// Returns the optional reasoning-effort override for this child task.
    #[must_use]
    pub fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }

    /// Returns the optional workspace-relative default working directory for this child.
    #[must_use]
    pub fn working_dir(&self) -> Option<&Path> {
        self.working_dir.as_deref()
    }

    /// Returns the child session persistence policy.
    #[must_use]
    pub const fn persistence(&self) -> SubagentPersistencePolicy {
        self.persistence
    }

    /// Returns the optional structured final-output contract enforced on this child.
    #[must_use]
    pub fn final_output_contract(&self) -> Option<&FinalOutputContract> {
        self.final_output_contract.as_ref()
    }

    /// Replaces the child's allowed tool list.
    #[must_use]
    pub fn with_allowed_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = ToolName>,
    {
        self.allowed_tools = tools.into_iter().collect();
        self.allowed_tools_explicit = true;
        self
    }

    /// Populates inherited parent delegatable tools without marking the list as
    /// explicitly requested by the caller, so role-default tool profiles remain active.
    #[must_use]
    pub(crate) fn with_inherited_allowed_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = ToolName>,
    {
        self.allowed_tools = tools.into_iter().collect();
        self.allowed_tools_explicit = false;
        self
    }

    /// Replaces the optional display name, treating blank names as absent.
    #[must_use]
    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name.filter(|value| !value.trim().is_empty());
        self
    }

    /// Sets the optional role name after validating it contains safe identifier characters.
    pub fn with_role(mut self, role: Option<String>) -> Result<Self, SubagentError> {
        let Some(role) = role
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        else {
            self.role = None;
            return Ok(self);
        };
        if role.len() > 64
            || !role
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(SubagentError::InvalidRoleName { role });
        }
        self.role = Some(role);
        Ok(self)
    }

    /// Sets an optional wall-clock timeout in seconds for this child task.
    pub fn with_timeout_secs(mut self, timeout_secs: Option<u64>) -> Result<Self, SubagentError> {
        if timeout_secs == Some(0) {
            return Err(SubagentError::ZeroTimeoutSecs);
        }
        self.timeout_secs = timeout_secs;
        Ok(self)
    }

    /// Sets validated workspace-relative `context_files` to preload before turn 1.
    pub fn with_context_files<I, S>(mut self, entries: I) -> Result<Self, SubagentError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut parsed = Vec::new();
        for entry in entries {
            if parsed.len() >= MAX_CONTEXT_FILE_REFS {
                return Err(SubagentError::TooManyContextFiles {
                    maximum: MAX_CONTEXT_FILE_REFS,
                });
            }
            parsed.push(ContextFileRef::parse(entry.as_ref())?);
        }
        self.context_files = parsed;
        Ok(self)
    }

    /// Replaces the read scope after validating each path.
    pub fn with_read_scope<I, P>(mut self, paths: I) -> Result<Self, SubagentError>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.read_scope = validate_scope_paths(paths)?;
        self.read_scope_explicit = true;
        Ok(self)
    }

    /// Replaces the write scope after validating each path.
    pub fn with_write_scope<I, P>(mut self, paths: I) -> Result<Self, SubagentError>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.write_scope = validate_scope_paths(paths)?;
        self.write_scope_explicit = true;
        Ok(self)
    }

    /// Replaces the forbidden path scope after validating each path.
    pub fn with_forbidden_paths<I, P>(mut self, paths: I) -> Result<Self, SubagentError>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.forbidden_paths = validate_scope_paths(paths)?;
        self.forbidden_paths_explicit = true;
        Ok(self)
    }

    /// Replaces the optional expected-output instruction, treating blank text as absent.
    #[must_use]
    pub fn with_expected_output(mut self, expected_output: Option<String>) -> Self {
        self.expected_output = expected_output.filter(|value| !value.trim().is_empty());
        self
    }

    /// Replaces the optional reasoning-effort override for this child task.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Sets the optional workspace-relative default working directory after lexical validation.
    pub fn with_working_dir(mut self, working_dir: Option<PathBuf>) -> Result<Self, SubagentError> {
        self.working_dir = match working_dir {
            Some(path) => {
                let validated = validate_scope_path(path)?;
                if validated == Path::new(".") {
                    None
                } else {
                    Some(validated)
                }
            }
            None => None,
        };
        Ok(self)
    }

    /// Sets the child session persistence policy (`inherit_parent` or `ephemeral`).
    #[must_use]
    pub const fn with_persistence(mut self, persistence: SubagentPersistencePolicy) -> Self {
        self.persistence = persistence;
        self
    }

    /// Attaches an optional runtime-owned [`FinalOutputContract`] for this child task.
    ///
    /// Only the contract's JSON Schema and [`crate::StructuredOutputConfig`] are persisted
    /// across cold wakes; any in-process [`FinalOutputContract::with_output_decoder`]
    /// closure is not serialized.
    #[must_use]
    pub fn with_final_output_contract(mut self, contract: Option<FinalOutputContract>) -> Self {
        self.final_output_contract = contract;
        self
    }
}

fn validate_task_text(task: &str) -> Result<(), SubagentError> {
    if task.trim().is_empty() {
        return Err(SubagentError::BlankTask);
    }
    if task.len() > MAX_TASK_BYTES {
        return Err(SubagentError::TaskTooLong);
    }
    Ok(())
}

fn validate_scope_paths<I, P>(paths: I) -> Result<Vec<PathBuf>, SubagentError>
where
    I: IntoIterator<Item = P>,
    P: Into<PathBuf>,
{
    let paths = paths
        .into_iter()
        .map(|path| validate_scope_path(path.into()))
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(paths.into_iter().collect())
}

pub(super) fn validate_scope_path(path: PathBuf) -> Result<PathBuf, SubagentError> {
    let path_label = path.display().to_string();
    if !crate::workspace_scope::is_valid_workspace_scope(&path) {
        return Err(SubagentError::InvalidScopePath { path: path_label });
    }

    Ok(path)
}

/// Rejects child batches where two tasks have overlapping write scopes.
pub fn validate_no_write_scope_conflicts(tasks: &[SubagentTaskSpec]) -> Result<(), SubagentError> {
    for (first_index, first) in tasks.iter().enumerate() {
        for (second_offset, second) in tasks[first_index + 1..].iter().enumerate() {
            let second_index = first_index + 1 + second_offset;
            for first_path in first.write_scope() {
                for second_path in second.write_scope() {
                    if paths_overlap(first_path, second_path) {
                        return Err(SubagentError::OverlappingWriteScope {
                            first_index,
                            second_index,
                            path: first_path.display().to_string(),
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Returns true when two relative paths name the same path or parent/child trees.
#[must_use]
fn paths_overlap(first: &Path, second: &Path) -> bool {
    crate::workspace_scope::workspace_scopes_overlap(first, second)
}
