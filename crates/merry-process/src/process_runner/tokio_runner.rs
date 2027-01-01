use super::{
    background::BackgroundSupervisor,
    env_isolation::ProcessEnvIsolation,
    environment::{process_current_dir, validate_environment_name, validate_os_string},
    execution::run_spawned_process,
};
use merry_runtime::{
    BackgroundProcessControl, ProcessActionIntent, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerError, ProcessRunnerFuture,
};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Host-process runner backed by [`tokio::process::Command`].
///
/// The runner executes the exact validated argv supplied by
/// [`ProcessActionIntent`], inherits the current process environment minus
/// variables excluded by [`ProcessEnvIsolation`] (`MERRY_*` by default), closes
/// stdin, captures bounded stdout/stderr through the shared process IO path,
/// and cooperatively cancels by killing the child process. Permission profiles
/// and sandbox constraints are selected by the owning backend, not by this
/// executor.
#[derive(Debug, Default, Clone)]
pub struct TokioProcessRunner {
    cwd_root: Option<PathBuf>,
    default_working_dir: Option<PathBuf>,
    environment_overrides: Vec<(OsString, OsString)>,
    env_isolation: ProcessEnvIsolation,
    background: BackgroundSupervisor,
}

impl TokioProcessRunner {
    /// Creates a Tokio-backed process runner.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cwd_root: None,
            default_working_dir: None,
            environment_overrides: Vec::new(),
            env_isolation: ProcessEnvIsolation::default(),
            background: BackgroundSupervisor::new(),
        }
    }

    /// Creates a Tokio-backed process runner whose process cwd values are
    /// resolved under a stable workspace root.
    #[must_use]
    pub fn new_at_workspace_root(root: impl Into<PathBuf>) -> Self {
        Self {
            cwd_root: Some(root.into()),
            default_working_dir: None,
            environment_overrides: Vec::new(),
            env_isolation: ProcessEnvIsolation::default(),
            background: BackgroundSupervisor::new(),
        }
    }

    pub(crate) fn with_default_working_dir(mut self, working_dir: Option<PathBuf>) -> Self {
        self.default_working_dir = working_dir;
        self
    }

    pub(crate) fn with_background(mut self, background: BackgroundSupervisor) -> Self {
        self.background = background;
        self
    }

    /// Sets the environment isolation policy applied before spawning child
    /// processes.
    pub fn with_env_isolation(
        mut self,
        env_isolation: ProcessEnvIsolation,
    ) -> Result<Self, ProcessRunnerError> {
        env_isolation.validate_overrides(&self.environment_overrides)?;
        self.env_isolation = env_isolation;
        Ok(self)
    }

    /// Validates and applies environment assignments while preserving all
    /// other non-isolated variables inherited from the Merry process.
    pub fn with_environment_overrides(
        mut self,
        overrides: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ProcessRunnerError> {
        let mut names = BTreeSet::new();
        let mut validated = Vec::new();
        for (name, value) in overrides {
            validate_environment_name(&name)?;
            validate_os_string(&value, "host process environment value")?;
            if !names.insert(name.clone()) {
                return Err(ProcessRunnerError::infrastructure(
                    "host process environment contains a duplicate variable",
                ));
            }
            validated.push((name, value));
        }
        self.env_isolation.validate_overrides(&validated)?;
        self.environment_overrides = validated;
        Ok(self)
    }
}

impl ProcessRunner for TokioProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        let cwd_root = self.cwd_root.clone();
        let default_working_dir = self.default_working_dir.clone();
        let environment_overrides = self.environment_overrides.clone();
        let env_isolation = self.env_isolation.clone();
        let background = self.background.clone();
        Box::pin(async move {
            run_tokio_process(
                intent,
                context,
                cwd_root.as_deref(),
                default_working_dir.as_deref(),
                &environment_overrides,
                &env_isolation,
                background,
            )
            .await
        })
    }

    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        Some(Arc::new(self.background.clone()))
    }
}

async fn run_tokio_process(
    intent: ProcessActionIntent,
    context: ProcessRunnerContext,
    cwd_root: Option<&Path>,
    default_working_dir: Option<&Path>,
    environment_overrides: &[(OsString, OsString)],
    env_isolation: &ProcessEnvIsolation,
    background: BackgroundSupervisor,
) -> Result<merry_runtime::ProcessRunnerOutput, ProcessRunnerError> {
    let Some((program, args)) = intent.argv().split_first() else {
        return Err(ProcessRunnerError::infrastructure(
            "validated process argv was unexpectedly empty",
        ));
    };
    let program = program.clone();
    let program_for_error = program.clone();
    let args = args.to_vec();

    if context.cancellation_token().is_cancelled() {
        return Err(ProcessRunnerError::Cancelled);
    }

    let (cwd, wd) = (process_current_dir(cwd_root, &intent), default_working_dir);
    if let Some(o) = super::environment::check_process_cwd(&intent, &cwd, wd).await? {
        return Ok(o);
    }
    let mut command = tokio::process::Command::new(&program);
    #[cfg(windows)]
    let args = prepare_windows_spawn_command(&mut command, &program, args);
    env_isolation.apply_to_tokio_command(&mut command);
    command
        .args(&args)
        .current_dir(&cwd)
        .envs(
            environment_overrides
                .iter()
                .map(|(name, value)| (name, value)),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    run_spawned_process(command, intent, context, program_for_error, background).await
}

/// Applies Windows-specific UTF-8 and shell-invocation defaults before caller
/// environment overrides so `intent.argv()` stays untainted for classification,
/// permissions, and trajectory logging.
#[cfg(windows)]
fn prepare_windows_spawn_command(
    command: &mut tokio::process::Command,
    program: &str,
    mut args: Vec<String>,
) -> Vec<String> {
    // Prevent Python/CLI tools from falling back to legacy Windows ANSI codepages.
    command
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8:surrogateescape");

    let lower = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();

    // Disable MSYS2 path conversion when invoking Git Bash so `/flag` arguments
    // for native Windows toolchains (MSBuild, cl.exe) pass through unchanged.
    if lower == "bash" || lower == "bash.exe" {
        command
            .env("MSYS_NO_PATHCONV", "1")
            .env("MSYS2_ARG_CONV_EXCL", "*");
        return args;
    }

    // Force UTF-8 console output for PowerShell piped stdout/stderr without
    // modifying `$LASTEXITCODE`.
    if matches!(
        lower.as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    ) && let Some(command_index) = args
        .iter()
        .position(|arg| arg.eq_ignore_ascii_case("-Command"))
        && let Some(script) = args.get_mut(command_index + 1)
    {
        const UTF8_PREAMBLE: &str = "$OutputEncoding = [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false; ";
        if !script.starts_with(UTF8_PREAMBLE) {
            script.insert_str(0, UTF8_PREAMBLE);
        }
    }

    args
}
