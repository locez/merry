//! Sandboxed [`ProcessRunner`] execution for [`WorkspaceProcessRunner`].

use super::environment::check_process_cwd as cwd_ok;
use super::{
    background::BackgroundSupervisor, execution::run_spawned_process_with_stdin,
    permissions::WorkspaceProcessRunner,
};
use crate::confinement::{self, SandboxLaunch};
use crate::gpg::StagedGpgHome;
use merry_runtime::{
    BackgroundProcessControl, ProcessActionIntent, ProcessRunner, ProcessRunnerContext,
    ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
};
use std::{process::Stdio, sync::Arc};

impl ProcessRunner for WorkspaceProcessRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ProcessRunnerError::Cancelled);
            }
            let runner = self.clone();
            let plan_intent = intent.clone();
            let mut launch = tokio::task::spawn_blocking(move || runner.plan_for(&plan_intent))
                .await
                .map_err(|error| {
                    ProcessRunnerError::infrastructure(format!("sandbox planning failed: {error}"))
                })??;
            let wd = self.default_working_dir.as_deref();
            if let Some(o) = cwd_ok(&intent, launch.cwd().as_ref(), wd).await? {
                return Ok(o);
            }
            let mut gpg = None;
            if let Some(spec) = launch.gpg_staging.take() {
                let s = tokio::task::spawn_blocking(move || StagedGpgHome::create(&spec)).await;
                let s = s.map_err(|e| ProcessRunnerError::infrastructure(e.to_string()))??;
                launch.apply_staged_gpg(&s)?;
                gpg = Some(s);
            }
            run_sandbox_launch(launch, gpg, intent, context, self.background.clone()).await
        })
    }

    fn background_control(&self) -> Option<Arc<dyn BackgroundProcessControl>> {
        Some(Arc::new(self.background.clone()))
    }
}

async fn run_sandbox_launch(
    launch: SandboxLaunch,
    staged_gpg_home: Option<StagedGpgHome>,
    intent: ProcessActionIntent,
    context: ProcessRunnerContext,
    background: BackgroundSupervisor,
) -> Result<ProcessRunnerOutput, ProcessRunnerError> {
    if context.cancellation_token().is_cancelled() {
        return Err(ProcessRunnerError::Cancelled);
    }
    // On macOS, invoke `/usr/bin/sandbox-exec` directly instead of re-execing
    // the running `merry` binary. Overwriting the running binary on disk
    // (for example `cp -p target/release/merry ~/.cargo/bin/merry`) invalidates
    // its kernel code signature cache on macOS and causes any re-exec of
    // `current_exe()` to die immediately with SIGKILL.
    #[cfg(target_os = "macos")]
    if confinement::explicit_helper_program().is_none() {
        let command = confinement::direct_seatbelt_command(&launch);
        return run_spawned_process_with_stdin(
            command,
            None,
            staged_gpg_home,
            intent,
            context,
            "/usr/bin/sandbox-exec".to_owned(),
            background,
        )
        .await;
    }
    let helper = confinement::helper_program()?;
    let policy_bytes = confinement::encode_policy(&launch)?;
    let mut command = tokio::process::Command::new(&helper);
    // Strip isolated environment variables (such as MERRY_* provider secrets)
    // before spawning the helper so they never enter the helper process's
    // environment or `/proc/<pid>/environ`.
    for name in launch.remove_env() {
        if name != confinement::helper_env_name() && name != confinement::policy_env_name() {
            command.env_remove(name);
        }
    }
    command
        .env(confinement::helper_env_name(), "1")
        .env(
            confinement::policy_env_name(),
            confinement::policy_stdin_sentinel(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let backend_program = helper.to_string_lossy().into_owned();
    run_spawned_process_with_stdin(
        command,
        Some(policy_bytes),
        staged_gpg_home,
        intent,
        context,
        backend_program,
        background,
    )
    .await
}
