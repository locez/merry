use crate::cli::CliProviderOverrideArgs;
use crate::cli_error::{CliError, stdout_error, unexpected, usage_error};
use crate::coding::RuntimeRoleProviderConfig;
use crate::config::{EnvProviderConfig, MerryConfig, XdgPaths, load_global_instructions_async};
use crate::provider_config::{RuntimePrimaryProviderConfig, RuntimeProviderBundle};
use crate::runtime_config::host_path_policy_with_extra_denied;
use crate::runtime_selection::{
    ResolvedRuntimeSelection, load_tui_preferences, resolve_runtime_selection,
};
use merry::events::{ErrorInfo, PendingToolCall, SessionId, ToolInputSchema};
use merry::profiles::{CodingRuntime, CodingRuntimeBuilder, CodingRuntimeInput};
use merry::providers::{GenerationConfig, ModelName, ModelProvider, ModelRetryPolicy};
use merry::runtime::{
    RegisteredTool, Runtime, StepContext, StepInput, ToolExecutionContext, ToolExecutionOutcome,
    ToolExecutor, ToolExecutorFuture,
};
use merry::{AgentLoopConfig, AgentLoopStatus, CompactionConfig};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter,
};
use tokio::process::Command as TokioCommand;

#[cfg(test)]
mod tests;

pub(crate) const CHECK_COMMAND_TOOL_NAME: &str = "cmd_check_command";
const CHECK_COMMAND_INVALID_ARGUMENTS_CODE: &str = "cmd_check_command_invalid_arguments";

#[merry::tool(
    name = "cmd_check_command",
    description = "Check whether command names are available in this environment without executing them."
)]
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CmdCheckCommandInput {
    #[schemars(schema_with = "cmd_check_programs_schema")]
    programs: Vec<String>,
}

fn cmd_check_programs_schema(_: &mut SchemaGenerator) -> Schema {
    Schema::try_from(serde_json::json!({
        "type": "array",
        "minItems": 1,
        "description": "Program names to check in PATH before suggesting optional system commands.",
        "items": {
            "type": "string",
            "minLength": 1,
            "description": "Executable name or shell builtin to check. Use a name such as `cargo`, not a full command or path."
        }
    }))
    .expect("command check programs schema is valid")
}

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long, help = "Print only the structured CommandPlan JSON")]
    pub(crate) json: bool,

    #[arg(
        long = "no-prompt",
        help = "Do not ask to execute the generated shell command"
    )]
    pub(crate) no_prompt: bool,

    #[command(flatten)]
    pub(crate) provider_overrides: CliProviderOverrideArgs,

    #[arg(required = true, allow_hyphen_values = true, value_name = "REQUEST")]
    pub(crate) request: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandPlan {
    #[schemars(description = "The exact shell command string to show to the user for execution.")]
    pub(crate) shell_command: String,
    #[schemars(description = "Short user-facing notes explaining what the command does.")]
    pub(crate) notes: Vec<String>,
    #[schemars(
        description = "Execution risks, destructive effects, or assumptions to review first."
    )]
    pub(crate) cautions: Vec<String>,
}

pub(crate) async fn run(args: &Args, merry_config: Option<&MerryConfig>) -> Result<(), CliError> {
    let paths = XdgPaths::from_env().map_err(unexpected)?;
    let root = env::current_dir().map_err(unexpected)?;
    let env_provider = EnvProviderConfig::from_env(paths.home(), Some(&root))
        .map_err(|error| usage_error(error.to_string()))?;
    let preferences = load_tui_preferences(&paths).await?;
    let model_cards = merry_app::model_cards::ModelCardRegistry::for_xdg(
        &paths,
        &merry_app::model_cards::effective_sync_url(),
    );
    let ResolvedRuntimeSelection {
        bundle:
            RuntimeProviderBundle {
                primary,
                context_compaction,
                retry_policy,
                ..
            },
        generation,
        context_window_tokens,
        catalog_context_window,
        automatic_compaction,
        denied_secret_paths,
        ..
    } = resolve_runtime_selection(
        merry_config,
        Some(&preferences),
        &env_provider,
        &args.provider_overrides.to_runtime_overrides(),
        Some(&model_cards),
        Some(&paths),
        usage_error,
    )?;
    let RuntimePrimaryProviderConfig { provider, model } = primary;
    let environment = CommandGenerationEnvironment::detect(&root);
    let host_path_policy =
        host_path_policy_with_extra_denied(merry_config, Some(&paths), &denied_secret_paths)
            .map_err(unexpected)?;
    let global_instructions =
        load_global_instructions_async(merry_config, &paths, &host_path_policy).await?;
    let session_id = default_cmd_session_id();
    let runtime = build_runtime(RuntimeInput {
        session_id: session_id.as_str(),
        root: &root,
        environment: environment.clone(),
        provider,
        model,
        automatic_compaction,
        retry_policy,
        context_compaction,
        context_window_tokens,
        catalog_context_window,
        skill_roots: merry_config
            .map(MerryConfig::skill_roots)
            .transpose()
            .map_err(unexpected)?
            .unwrap_or_default(),
        global_instructions,
        host_path_policy,
    })?;
    let plan = generate_command_plan(&runtime, &args.request, &environment, generation).await?;
    if args.json {
        write_command_plan_json(&plan, tokio::io::stdout()).await?;
    } else {
        write_command_plan_summary(&plan, tokio::io::stdout()).await?;
    }
    if args.json || args.no_prompt {
        return Ok(());
    }

    if prompt_execute_command_plan(
        &plan,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await?
    {
        execute_shell_command_to_writer(&plan.shell_command, tokio::io::stdout()).await
    } else {
        Ok(())
    }
}

pub(crate) fn command_plan_final_output_contract()
-> Result<merry::runtime::FinalOutputContract, CliError> {
    let schema = ToolInputSchema::new(schemars::schema_for!(CommandPlan)).map_err(unexpected)?;
    merry::runtime::FinalOutputContract::new(schema).map_err(unexpected)
}

fn command_generation_loop_config() -> Result<AgentLoopConfig, CliError> {
    Ok(AgentLoopConfig::new(128)
        .map_err(unexpected)?
        .with_final_output_contract(command_plan_final_output_contract()?))
}

fn default_cmd_session_id() -> merry::events::SessionId {
    crate::session_id::new_ephemeral_session_id()
}

pub(crate) fn command_generation_prompt(
    request: &str,
    environment: &CommandGenerationEnvironment,
) -> String {
    format!(
        "\
You generate a shell command plan for the user's current workspace.

{environment}

Use only read-only workspace tools if you need to inspect files. Do not modify files. Do not run arbitrary commands.
Use `{check_tool}` to check whether optional programs exist before recommending them. This check only inspects PATH and shell builtins; it does not execute the program.
Return the final answer by calling the structured final output tool.

The shell_command field must contain exactly one shell command string for the human to review.
Prefer portable, explicit commands. Include notes for assumptions and cautions for risks.
Write notes and cautions in the user's current input language unless the user explicitly requests another language.
For file listing/search requests, interpret current directory, under this directory, and similar wording as recursive by default.
Use non-recursive limits such as find -maxdepth 1 only when the user explicitly asks for top-level files, direct children, or non-recursive search.
For multi-step read-only tasks, prefer a single shell pipeline or sh -c command that combines the steps when it is clearer than several separate commands.
Before using platform-specific or optional tools such as iostat, vmstat, ss, ip, ifconfig, nslookup, dig, lsof, jq, fd, rg, or git, call `{check_tool}` first unless the user explicitly asks for an unverified command string.
If a preferred optional command is unavailable, choose a reasonable fallback from available baseline commands and mention the tradeoff in notes.
Avoid interactive or unbounded commands. If a command samples repeatedly, include a finite count or timeout.

User request:
{request}",
        environment = environment.prompt_section(),
        check_tool = CHECK_COMMAND_TOOL_NAME,
    )
}

pub(crate) struct RuntimeInput<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) root: &'a Path,
    pub(crate) environment: CommandGenerationEnvironment,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) model: ModelName,
    pub(crate) automatic_compaction: CompactionConfig,
    pub(crate) retry_policy: Option<ModelRetryPolicy>,
    pub(crate) context_compaction: Option<RuntimeRoleProviderConfig>,
    pub(crate) context_window_tokens: Option<std::num::NonZeroU64>,
    pub(crate) catalog_context_window: Option<merry::coding::CatalogContextWindowHint>,
    pub(crate) skill_roots: Vec<PathBuf>,
    pub(crate) global_instructions: Option<merry::coding::GlobalInstructions>,
    pub(crate) host_path_policy: merry::paths::HostPathPolicy,
}

#[derive(Debug, Clone)]
pub(crate) struct CommandGenerationEnvironment {
    pub(crate) os: &'static str,
    pub(crate) arch: &'static str,
    pub(crate) family: &'static str,
    pub(crate) shell: String,
    pub(crate) cwd: PathBuf,
    pub(crate) path: Option<String>,
}

impl CommandGenerationEnvironment {
    pub(crate) fn detect(cwd: &Path) -> Self {
        Self {
            os: env::consts::OS,
            arch: env::consts::ARCH,
            family: env::consts::FAMILY,
            shell: env::var("SHELL").unwrap_or_else(|_| "sh".to_owned()),
            cwd: cwd.to_owned(),
            path: env::var("PATH").ok().filter(|path| !path.trim().is_empty()),
        }
    }

    fn prompt_section(&self) -> String {
        let path = self.path.as_deref().unwrap_or("<not set>");
        format!(
            "\
Runtime environment:
- os: {os}
- family: {family}
- arch: {arch}
- shell: {shell}
- cwd: {cwd}
- path: {path}
- baseline commands usually available on Unix-like systems: sh, test, printf, echo, pwd, cd, ls, find, grep, sed, awk, sort, uniq, wc, head, tail, cut, tr, xargs, cat, df, du, ps
",
            os = self.os,
            family = self.family,
            arch = self.arch,
            shell = self.shell,
            cwd = self.cwd.display(),
            path = path,
        )
    }

    fn command_availability(&self, program: &str) -> CommandAvailability {
        if is_shell_builtin(program) {
            return CommandAvailability {
                program: program.to_owned(),
                available: true,
                kind: "shell_builtin",
                path: None,
            };
        }

        let path = self
            .path
            .as_deref()
            .and_then(|paths| find_program_in_path(program, paths));
        CommandAvailability {
            program: program.to_owned(),
            available: path.is_some(),
            kind: "path",
            path,
        }
    }
}

pub(crate) fn build_runtime(input: RuntimeInput<'_>) -> Result<Runtime, CliError> {
    let session_id = SessionId::new(input.session_id).map_err(unexpected)?;
    let mut coding_input =
        CodingRuntimeInput::read_only(session_id, input.root, input.provider, input.model)
            .with_automatic_compaction(input.automatic_compaction)
            .with_skill_roots(input.skill_roots)
            .with_host_path_policy(input.host_path_policy)
            .with_extra_tools([cmd_check_command_tool(input.environment)?]);
    if let Some(global_instructions) = input.global_instructions {
        coding_input = coding_input.with_global_instructions(global_instructions);
    }
    if let Some(role_provider) = input.context_compaction {
        coding_input = coding_input.with_model_role(role_provider);
    }
    if let Some(policy) = input.retry_policy {
        coding_input = coding_input.with_retry_policy(policy);
    }
    if let Some(tokens) = input.context_window_tokens {
        coding_input = coding_input.with_context_window_tokens(tokens);
    }
    if let Some(hint) = input.catalog_context_window {
        coding_input = coding_input.with_catalog_context_window(hint);
    }
    let coding_input = merry::coding::attach_durable_memory_from_env(coding_input);
    CodingRuntimeBuilder::for_command_generation(coding_input)
        .build()
        .map(CodingRuntime::into_runtime)
        .map_err(|error| unexpected(error.to_string()))
}

pub(crate) async fn generate_command_plan(
    runtime: &Runtime,
    request: &str,
    environment: &CommandGenerationEnvironment,
    generation: GenerationConfig,
) -> Result<CommandPlan, CliError> {
    let agent = merry::runtime::RuntimeAgent::new(
        runtime.clone(),
        merry::AgentConfig::from_loop_config(command_generation_loop_config()?),
    );
    let result = agent
        .run_turn(merry::TurnRequest::new(
            StepInput::user_text(&command_generation_prompt(request, environment))
                .map_err(unexpected)?,
            StepContext::default().with_generation_config(generation),
        ))
        .await
        .map_err(unexpected)?;

    if !matches!(result.status(), AgentLoopStatus::Completed) {
        return Err(CliError::Unexpected(format!(
            "command generation did not complete: {:?}",
            result.status()
        )));
    }

    let final_output = result.final_output_json().ok_or_else(|| {
        CliError::Unexpected("command generation completed without structured output".to_owned())
    })?;
    serde_json::from_str::<CommandPlan>(final_output.json()).map_err(unexpected)
}

async fn write_command_plan_json<W>(plan: &CommandPlan, writer: W) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    let line = serde_json::to_string(plan).map_err(unexpected)?;
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(stdout_error)?;
    writer.write_all(b"\n").await.map_err(stdout_error)?;
    writer.flush().await.map_err(stdout_error)
}

async fn write_command_plan_summary<W>(plan: &CommandPlan, writer: W) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    writer
        .write_all(format!("command: {}\n", plan.shell_command).as_bytes())
        .await
        .map_err(stdout_error)?;
    if !plan.notes.is_empty() {
        writer.write_all(b"notes:\n").await.map_err(stdout_error)?;
        for note in &plan.notes {
            writer
                .write_all(format!("- {note}\n").as_bytes())
                .await
                .map_err(stdout_error)?;
        }
    }
    if !plan.cautions.is_empty() {
        writer
            .write_all(b"cautions:\n")
            .await
            .map_err(stdout_error)?;
        for caution in &plan.cautions {
            writer
                .write_all(format!("- {caution}\n").as_bytes())
                .await
                .map_err(stdout_error)?;
        }
    }
    writer.flush().await.map_err(stdout_error)
}

pub(crate) async fn prompt_execute_command_plan<R, W>(
    _plan: &CommandPlan,
    reader: R,
    writer: W,
) -> Result<bool, CliError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    writer
        .write_all(b"execute? [y/N] ")
        .await
        .map_err(stdout_error)?;
    writer.flush().await.map_err(stdout_error)?;

    let mut reader = reader;
    let mut answer = String::new();
    reader
        .read_line(&mut answer)
        .await
        .map_err(|error| CliError::Unexpected(error.to_string()))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "YES"))
}

pub(crate) async fn execute_shell_command_to_writer<W>(
    command: &str,
    writer: W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let mut child_command = TokioCommand::new("sh");
    merry::process::ProcessEnvIsolation::default().apply_to_tokio_command(&mut child_command);
    let mut child = child_command
        .arg("-c")
        .arg(command)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(unexpected)?;

    let mut writer = BufWriter::new(writer);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CliError::Unexpected("shell stdout pipe was not captured".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CliError::Unexpected("shell stderr pipe was not captured".to_owned()))?;

    let mut stdout = stdout;
    let mut stderr = stderr;
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut stdout_buffer = vec![0_u8; 8192];
    let mut stderr_buffer = vec![0_u8; 8192];

    while stdout_open || stderr_open {
        tokio::select! {
            result = stdout.read(&mut stdout_buffer), if stdout_open => {
                let read = result.map_err(unexpected)?;
                if read == 0 {
                    stdout_open = false;
                } else {
                    writer
                        .write_all(&stdout_buffer[..read])
                        .await
                        .map_err(stdout_error)?;
                    writer.flush().await.map_err(stdout_error)?;
                }
            }
            result = stderr.read(&mut stderr_buffer), if stderr_open => {
                let read = result.map_err(unexpected)?;
                if read == 0 {
                    stderr_open = false;
                } else {
                    writer
                        .write_all(&stderr_buffer[..read])
                        .await
                        .map_err(stdout_error)?;
                    writer.flush().await.map_err(stdout_error)?;
                }
            }
        }
    }
    writer.flush().await.map_err(stdout_error)?;

    let status = child.wait().await.map_err(unexpected)?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::Unexpected(format!(
            "shell command exited with status {status}"
        )))
    }
}

fn cmd_check_command_tool(
    environment: CommandGenerationEnvironment,
) -> Result<RegisteredTool, CliError> {
    let spec = CmdCheckCommandInput::tool_spec().map_err(|error| unexpected(error.to_string()))?;

    Ok(RegisteredTool::read_only(
        spec,
        Arc::new(CmdCheckCommandExecutor { environment }),
    ))
}

struct CmdCheckCommandExecutor {
    environment: CommandGenerationEnvironment,
}

impl ToolExecutor for CmdCheckCommandExecutor {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        _context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let programs = match cmd_check_programs_from_call(&call) {
                Ok(programs) => programs,
                Err(message) => return Ok(cmd_check_invalid_arguments_outcome(message)),
            };
            let results = programs
                .iter()
                .map(|program| self.environment.command_availability(program))
                .collect::<Vec<_>>();
            let payload = serde_json::json!({
                "ok": true,
                "tool": CHECK_COMMAND_TOOL_NAME,
                "results": results
            });
            Ok(ToolExecutionOutcome::succeeded_json(payload.to_string()))
        })
    }
}

fn cmd_check_programs_from_call(call: &PendingToolCall) -> Result<Vec<String>, String> {
    call.arguments()
        .deserialize_as::<CmdCheckCommandInput>()
        .map(|input| input.programs)
        .map_err(|error| {
            format!("cmd_check_command arguments must match the declared input schema: {error}")
        })
}

fn cmd_check_invalid_arguments_outcome(message: String) -> ToolExecutionOutcome {
    let diagnostic = ErrorInfo::new(CHECK_COMMAND_INVALID_ARGUMENTS_CODE, &message)
        .expect("static cmd check diagnostic code must be valid");
    let payload = serde_json::json!({
        "ok": false,
        "tool": CHECK_COMMAND_TOOL_NAME,
        "error": message
    });
    ToolExecutionOutcome::failed_json(payload.to_string(), diagnostic)
}

#[derive(Serialize)]
struct CommandAvailability {
    program: String,
    available: bool,
    kind: &'static str,
    path: Option<String>,
}

fn is_shell_builtin(program: &str) -> bool {
    matches!(
        program,
        "cd" | "echo" | "eval" | "exec" | "exit" | "export" | "printf" | "pwd" | "read" | "test"
    )
}

fn find_program_in_path(program: &str, path: &str) -> Option<String> {
    if program.contains('/') || program.trim().is_empty() {
        return None;
    }
    env::split_paths(path).find_map(|directory| {
        let candidate = directory.join(program);
        if is_executable_file(&candidate) {
            Some(candidate.display().to_string())
        } else {
            None
        }
    })
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}
