//! Headless command setup; settlement and durable saving are owned by child modules.

use crate::{
    cli::{CliProviderOverrideArgs, ExplicitCliFlags},
    cli_error::{CliError, unexpected, usage_error},
    coding::{
        AutoFallback, CodingPermissionPolicy, ConfiguredWorkspaceRequest,
        HeadlessCodingRuntimeInput, PermissionMode, PreparedWorkspaceInputs, SandboxMode,
        action_process_runner_for_mode, build_coding_session_builder,
        coding_agent_process_admission, prepare_configured_workspace_inputs,
    },
    config::{EnvProviderConfig, MerryConfig, XdgPaths},
    headless_review::{HeadlessPermissionReviewer, ReviewInputChannel},
    mcp_tools::write_startup_warnings,
    preferences::{
        TuiPreferences, resolve_effective_auto_fallback, resolve_effective_permission_mode,
        resolve_effective_sandbox,
    },
    program_status::{ProgramStatusHandle, ProgramStatusKind, ProgramStatusReport},
    provider_config::{RuntimePrimaryProviderConfig, RuntimeProviderBundle},
    run::persistence::{
        HeadlessRunPersistence, headless_session_metadata, run_agent_loop_with_persistence,
    },
    runtime_selection::{
        ResolvedRuntimeSelection, load_tui_preferences, resolve_runtime_selection,
    },
    workspace_trust::{self, TrustWorkspace},
};
use merry::coding::{AgentTurnResult, CodingSessionOpenError, CodingSessionOpenMode};
use merry::events::{SessionId, ToolInputSchema};
use merry::media::{UserMediaInput, UserMessageInput};
use merry::{AgentLoopConfig, AgentLoopStatus, FileSessionStore, TaskInput};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

mod output;

mod persistence;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunExitStatus {
    Completed,
    Incomplete,
    /// The workspace dialog was closed before the task started.
    Declined,
}

impl RunExitStatus {
    fn from_agent_loop_result(result: &AgentTurnResult) -> Self {
        match result.status() {
            AgentLoopStatus::Completed => Self::Completed,
            AgentLoopStatus::Failed { .. }
            | AgentLoopStatus::Cancelled { .. }
            | AgentLoopStatus::Blocked { .. }
            | _ => Self::Incomplete,
        }
    }
}

/// `TASK` value that reads the task text from stdin instead of argv.
pub(crate) const STDIN_TASK: &str = "-";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long, help = "Print runtime events and final result as JSONL")]
    pub(crate) events_jsonl: bool,

    #[arg(
        long,
        value_name = "SESSION_ID",
        conflicts_with = "resume",
        help = "Save the run under this session id instead of a generated one"
    )]
    pub(crate) session_id: Option<String>,

    #[arg(
        long,
        value_name = "SESSION_ID",
        help = "Continue the saved session with this id instead of starting a new one"
    )]
    pub(crate) resume: Option<String>,

    #[arg(
        short = 'C',
        long = "cwd",
        value_name = "DIR",
        help = "Run in this workspace directory instead of the current directory"
    )]
    pub(crate) cwd: Option<PathBuf>,

    #[arg(
        long,
        value_name = "TURNS",
        help = "Maximum number of model turns before stopping"
    )]
    pub(crate) max_turns: Option<usize>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Path to a JSON Schema file enforcing structured final output"
    )]
    pub(crate) output_schema: Option<PathBuf>,

    #[arg(
        long,
        help = "Ignore persisted TUI preferences (tui-preferences.toml) for this run"
    )]
    pub(crate) no_preferences: bool,

    #[command(flatten)]
    pub(crate) provider_overrides: CliProviderOverrideArgs,

    #[arg(
        long = "attach",
        value_name = "PATH",
        help = "Attach an image, audio, video, or PDF file to the task (repeatable)"
    )]
    pub(crate) attach: Vec<PathBuf>,

    #[arg(
        required_unless_present = "attach",
        allow_hyphen_values = true,
        value_name = "TASK",
        help = "Task text, or `-` to read the task from stdin (optional when --attach is provided)"
    )]
    pub(crate) task: Option<String>,
}

/// Session a run writes to, and whether it continues state saved by an
/// earlier run.
#[derive(Debug, PartialEq, Eq)]
enum RunSession {
    New(SessionId),
    Resumed(SessionId),
}

impl RunSession {
    fn from_args(args: &Args) -> Result<Self, CliError> {
        match (args.session_id.as_deref(), args.resume.as_deref()) {
            (Some(_), Some(_)) => Err(usage_error(
                "--session-id and --resume cannot be used together",
            )),
            (None, Some(resumed)) => Ok(Self::Resumed(parse_session_id("--resume", resumed)?)),
            (Some(requested), None) => Ok(Self::New(parse_session_id("--session-id", requested)?)),
            (None, None) => Ok(Self::New(default_run_session_id())),
        }
    }

    const fn id(&self) -> &SessionId {
        match self {
            Self::New(id) | Self::Resumed(id) => id,
        }
    }
}

fn parse_session_id(flag: &str, value: &str) -> Result<SessionId, CliError> {
    SessionId::new(value).map_err(|error| usage_error(format!("{flag}: {error}")))
}

/// Refuses starting a new run under a session id that already has saved state.
///
/// Checked before reading stdin so a colliding `--session-id` fails fast
/// without consuming the task payload. Exclusive lock acquisition still happens
/// inside [`merry::coding::CodingSessionBuilder::open`].
async fn ensure_new_session_available(
    session: &RunSession,
    store: &FileSessionStore,
) -> Result<(), CliError> {
    if matches!(session, RunSession::New(_))
        && store
            .contains_session(session.id())
            .await
            .map_err(unexpected)?
    {
        return Err(session_already_exists_error(session.id()));
    }
    Ok(())
}

fn session_already_exists_error(session_id: &SessionId) -> CliError {
    usage_error(format!(
        "session {session_id} already has saved state; pass --resume {session_id} to continue it, \
         or choose a different --session-id"
    ))
}

/// Reads the task from argv, or from `reader` when `TASK` is `-`.
///
/// Reading the task from stdin keeps a large task off argv, where it would be
/// visible to every process listing on the host and bounded by the kernel's
/// per-argument limit.
async fn resolve_task<R>(task: &str, mut reader: R) -> Result<String, CliError>
where
    R: AsyncRead + Unpin,
{
    if task != STDIN_TASK {
        return Ok(task.to_owned());
    }

    let mut text = String::new();
    reader
        .read_to_string(&mut text)
        .await
        .map_err(|error| unexpected(format!("could not read the task from stdin: {error}")))?;
    if text.trim().is_empty() {
        return Err(usage_error("the task read from stdin is empty"));
    }
    Ok(text)
}

async fn build_run_task_input<R>(
    task: Option<&str>,
    attach: &[PathBuf],
    reader: R,
) -> Result<TaskInput, CliError>
where
    R: AsyncRead + Unpin,
{
    let text = match task {
        Some(raw) => resolve_task(raw, reader).await?,
        None => String::new(),
    };
    if attach.is_empty() {
        return Ok(TaskInput::Text(text));
    }
    let mut media = Vec::with_capacity(attach.len());
    for (idx, path) in attach.iter().enumerate() {
        if !path.is_file() {
            return Err(usage_error(format!(
                "--attach `{}` is not a readable regular file",
                path.display()
            )));
        }
        let label = format!("[Attachment #{}]", idx + 1);
        let item = UserMediaInput::from_file_path(&label, path, None)
            .map_err(|e| usage_error(format!("--attach `{}`: {e}", path.display())))?;
        media.push(item);
    }
    let message =
        UserMessageInput::new(&text, media).map_err(|e| usage_error(format!("--attach: {e}")))?;
    Ok(TaskInput::Message(message))
}

/// Chooses the channel that answers permission review for a run.
///
/// An argv task leaves stdin untouched, so review keeps reading it. A `-` task
/// consumes stdin to end-of-file before the runtime starts, so review must ask
/// somewhere else or report that it cannot ask at all.
fn review_input_channel_for_task(task: &str) -> ReviewInputChannel {
    if task == STDIN_TASK {
        ReviewInputChannel::ControllingTerminal
    } else {
        ReviewInputChannel::Stdin
    }
}

async fn load_output_schema_contract(
    path: &Path,
) -> Result<merry::runtime::FinalOutputContract, CliError> {
    let text = tokio::fs::read_to_string(path).await.map_err(|error| {
        usage_error(format!(
            "--output-schema failed to read `{}`: {error}",
            path.display()
        ))
    })?;
    let schema = serde_json::from_str::<ToolInputSchema>(&text).map_err(|error| {
        usage_error(format!(
            "--output-schema `{}` is not a valid JSON Schema: {error}",
            path.display()
        ))
    })?;
    merry::runtime::FinalOutputContract::new(schema).map_err(|error| {
        usage_error(format!(
            "--output-schema `{}` is invalid: {error}",
            path.display()
        ))
    })
}

fn apply_run_loop_overrides(
    mut loop_config: AgentLoopConfig,
    max_turns: Option<std::num::NonZeroUsize>,
    final_output_contract: Option<merry::runtime::FinalOutputContract>,
) -> Result<AgentLoopConfig, CliError> {
    if let Some(turns) = max_turns {
        let retry_policy = loop_config.structured_output_retry_policy();
        let existing_contract = loop_config.final_output_contract().cloned();
        loop_config = AgentLoopConfig::new(turns.get())
            .map_err(|error| usage_error(format!("--max-turns: {error}")))?
            .with_structured_output_retry_policy(retry_policy);
        if let Some(contract) = existing_contract {
            loop_config = loop_config.with_final_output_contract(contract);
        }
    }
    if let Some(contract) = final_output_contract {
        loop_config = loop_config.with_final_output_contract(contract);
    }
    Ok(loop_config)
}

struct ShutdownSignalGuard {
    stop: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl ShutdownSignalGuard {
    fn spawn(run_cancellation: CancellationToken) -> Self {
        let stop = CancellationToken::new();
        let stop_signal = stop.clone();
        let handle = tokio::spawn(async move {
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    () = stop_signal.cancelled() => {}
                    result = tokio::signal::ctrl_c() => {
                        if result.is_ok() {
                            run_cancellation.cancel();
                        }
                    }
                    _ = async {
                        if let Some(stream) = sigterm.as_mut() {
                            stream.recv().await
                        } else {
                            std::future::pending::<Option<()>>().await
                        }
                    } => {
                        run_cancellation.cancel();
                    }
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    () = stop_signal.cancelled() => {}
                    result = tokio::signal::ctrl_c() => {
                        if result.is_ok() {
                            run_cancellation.cancel();
                        }
                    }
                }
            }
        });
        Self { stop, handle }
    }

    async fn finish(self) {
        self.stop.cancel();
        let _ = self.handle.await;
    }
}

struct RunOptions<'a> {
    args: &'a Args,
    merry_config: Option<&'a MerryConfig>,
    sandbox_mode: SandboxMode,
    permission_mode: PermissionMode,
    auto_fallback: AutoFallback,
    explicit_flags: ExplicitCliFlags,
    trust_workspace: Option<TrustWorkspace>,
}

pub(crate) async fn run(
    args: &Args,
    merry_config: Option<&MerryConfig>,
    sandbox_mode: SandboxMode,
    permission_mode: PermissionMode,
    auto_fallback: AutoFallback,
    explicit_flags: ExplicitCliFlags,
    trust_workspace: Option<TrustWorkspace>,
) -> Result<RunExitStatus, CliError> {
    let program_status = ProgramStatusHandle::for_stderr_tty();
    let result = run_with_status(
        RunOptions {
            args,
            merry_config,
            sandbox_mode,
            permission_mode,
            auto_fallback,
            explicit_flags,
            trust_workspace,
        },
        &program_status,
    )
    .await;
    if program_status.has_emitted() {
        match &result {
            Ok(RunExitStatus::Completed) => {
                program_status.report(ProgramStatusReport::done());
            }
            Ok(RunExitStatus::Incomplete) => {
                program_status.report(ProgramStatusReport::error("Run did not complete"));
            }
            Ok(RunExitStatus::Declined) => {
                program_status.clear();
            }
            Err(error) => {
                program_status.report(ProgramStatusReport::error(&error.to_string()));
            }
        }
    }
    result
}

async fn run_with_status(
    options: RunOptions<'_>,
    program_status: &ProgramStatusHandle,
) -> Result<RunExitStatus, CliError> {
    let RunOptions {
        args,
        merry_config,
        sandbox_mode,
        permission_mode,
        auto_fallback,
        explicit_flags,
        trust_workspace,
    } = options;
    let paths = XdgPaths::from_env().map_err(unexpected)?;
    let preferences = if args.no_preferences {
        TuiPreferences::default()
    } else {
        load_tui_preferences(&paths).await?
    };
    let effective_sandbox = resolve_effective_sandbox(explicit_flags, &preferences, sandbox_mode);
    let effective_permission_mode =
        resolve_effective_permission_mode(explicit_flags, &preferences, permission_mode);
    let effective_auto_fallback =
        resolve_effective_auto_fallback(explicit_flags, &preferences, auto_fallback);
    if effective_sandbox == SandboxMode::Workspace
        && let Err(error) = merry::process::probe_workspace_sandbox()
    {
        return Err(unexpected(format!(
            "{error}\nSee SANDBOX.md (https://github.com/locez/merry/blob/main/SANDBOX.md)."
        )));
    }

    let workspace = match workspace_trust::prepare_product_workspace_at(
        args.cwd.as_deref(),
        effective_sandbox,
        trust_workspace,
        &paths,
    )? {
        workspace_trust::WorkspaceLaunch::Ready(workspace) => workspace,
        workspace_trust::WorkspaceLaunch::Ask(pending) => {
            let message = "Waiting for workspace trust confirmation";
            program_status.report(ProgramStatusReport::blocked(
                ProgramStatusKind::Permission,
                message,
            ));
            let choice = merry_tui::prompt_workspace_trust(pending.root()).await?;
            let Some(workspace) = pending.complete(choice)? else {
                return Ok(RunExitStatus::Declined);
            };
            workspace
        }
    };
    let root = workspace.root;
    let env_provider = EnvProviderConfig::from_env(paths.home(), Some(&root))
        .map_err(|error| usage_error(error.to_string()))?;
    let final_output_contract = match args.output_schema.as_deref() {
        Some(path) => Some(load_output_schema_contract(path).await?),
        None => None,
    };
    let max_turns = args
        .max_turns
        .map(|turns| {
            std::num::NonZeroUsize::new(turns).ok_or_else(|| {
                usage_error("--max-turns: agent loop max_model_turns must be greater than zero")
            })
        })
        .transpose()?;

    let session = RunSession::from_args(args)?;
    let session_store = FileSessionStore::default_store().map_err(unexpected)?;
    ensure_new_session_available(&session, &session_store).await?;

    let model_cards = merry_app::model_cards::ModelCardRegistry::for_xdg(
        &paths,
        &merry_app::model_cards::effective_sync_url(),
    );
    let ResolvedRuntimeSelection {
        bundle:
            RuntimeProviderBundle {
                primary,
                context_compaction,
                approval_review,
                retry_policy,
            },
        generation,
        context_window_tokens,
        catalog_context_window,
        automatic_compaction,
        history_retention,
        max_parallel_tool_calls,
        subagents: subagents_cfg,
        permission_preferences,
        denied_secret_paths,
        siwc_pool,
    } = resolve_runtime_selection(
        merry_config,
        (!args.no_preferences).then_some(&preferences),
        &env_provider,
        &args.provider_overrides.to_runtime_overrides(),
        Some(&model_cards),
        Some(&paths),
        usage_error,
    )?;

    let task = build_run_task_input(args.task.as_deref(), &args.attach, tokio::io::stdin()).await?;
    let _admission = coding_agent_process_admission(effective_sandbox);
    let RuntimePrimaryProviderConfig { provider, model } = primary;
    let model_label = model.as_str().to_owned();
    let reasoning_effort_label = generation
        .reasoning_effort()
        .map(|effort| effort.as_str().to_owned());

    let PreparedWorkspaceInputs {
        workspace_permissions_store,
        workspace_permissions,
        host_path_policy: resolved_host_path_policy,
        backend_options,
        mcp_tools: mcp,
        coding_subagents,
        skill_roots,
        skill_catalog,
        skill_sandbox_rules: _,
        global_instructions,
        permission_review_rules,
    } = prepare_configured_workspace_inputs(
        ConfiguredWorkspaceRequest {
            merry_config,
            paths: &paths,
            workspace_root: &root,
            workspace_writable: workspace.writable,
            sandbox_mode: effective_sandbox,
            permission_preferences: &permission_preferences,
            denied_secret_paths: &denied_secret_paths,
            subagents: &subagents_cfg,
            runtime_controlled_subagents: false,
            preferences: (!args.no_preferences).then_some(&preferences),
            model_cards: Some(&model_cards),
            siwc_pool: &siwc_pool,
        },
        usage_error,
    )
    .await?;
    let backend = action_process_runner_for_mode(&root, backend_options, effective_sandbox)?;
    let mut headless_metadata = headless_session_metadata(&session_store, &session, &root).await?;
    headless_metadata.model = Some(model_label);
    headless_metadata.reasoning_effort = reasoning_effort_label;
    write_startup_warnings(&mut tokio::io::stderr(), mcp.warnings())
        .await
        .map_err(unexpected)?;
    let runtime_input = HeadlessCodingRuntimeInput {
        session_id: session.id().as_str(),
        root: &root,
        provider,
        model,
        process_backend: backend,
        extra_tools: Vec::new(),
        automatic_compaction,
        history_retention,
        retry_policy,
        context_compaction,
        approval_review,
        context_window_tokens,
        catalog_context_window,
        skill_roots,
        skill_catalog,
        global_instructions,
        host_path_policy: resolved_host_path_policy.clone(),
        subagents: coding_subagents,
        workspace_tool_limits: None,
        workspace_writable: workspace.writable,
    };
    let headless_reviewer = HeadlessPermissionReviewer::new()
        .with_program_status(program_status.clone())
        .with_workspace_persistence(
            workspace_permissions_store,
            root.clone(),
            resolved_host_path_policy,
        )
        .with_presentation(
            crate::permission_prompt::PermissionReviewPresentation::new(
                Some(
                    crate::permission_prompt::PermissionSandboxSummary::from_mode(
                        effective_sandbox,
                        workspace.writable,
                    ),
                ),
                matches!(effective_permission_mode, PermissionMode::Auto),
            )
            .with_workspace_persistence(true),
        );
    let permission_policy = CodingPermissionPolicy::for_permission_mode(
        effective_permission_mode.coding_mode(),
        effective_auto_fallback.coding_fallback(),
        Some(headless_reviewer.source()),
    )
    .map_err(unexpected)?;
    let open_mode = match &session {
        RunSession::New(_) => CodingSessionOpenMode::New,
        RunSession::Resumed(_) => CodingSessionOpenMode::Resume,
    };
    let coding_session = build_coding_session_builder(
        runtime_input,
        permission_policy,
        permission_review_rules,
        max_parallel_tool_calls,
    )?
    .headless()
    .with_workspace_review_notes(workspace_permissions.review_notes.clone())
    .mcp_tools(mcp)
    .open(session_store.clone(), open_mode)
    .await
    .map_err(|error| match error {
        CodingSessionOpenError::SessionAlreadyExists { session_id } => {
            session_already_exists_error(&session_id)
        }
        other => unexpected(other),
    })?;
    let loop_config = apply_run_loop_overrides(
        coding_session.loop_config(),
        max_turns,
        final_output_contract,
    )?;
    let session_handle = coding_session.handle();
    program_status.report(ProgramStatusReport::working());
    let review_task = headless_reviewer.start(review_input_channel_for_task(
        args.task.as_deref().unwrap_or(""),
    ));
    let run_cancellation = CancellationToken::new();
    let signal_guard = ShutdownSignalGuard::spawn(run_cancellation.clone());
    let result = run_agent_loop_with_persistence(
        &session_handle,
        task,
        tokio::io::stdout(),
        async { review_task.finish().await.map_err(unexpected) },
        HeadlessRunPersistence {
            loop_config,
            generation,
            events_jsonl: args.events_jsonl,
            session_store,
            session_id: session.id(),
            metadata: headless_metadata,
        },
        run_cancellation,
    )
    .await;
    signal_guard.finish().await;
    result
}

fn default_run_session_id() -> merry::events::SessionId {
    crate::session_id::new_ephemeral_session_id()
}

#[cfg(test)]
mod persistence_tests;

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod output_tests;
