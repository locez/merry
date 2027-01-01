use crate::{
    CODING_LOOP_PROCESS_TOOL, project_capabilities::project_capability_summary_for_root,
    search_tools::SearchToolAvailability,
};
use merry_core::{HostPathPolicy, ToolName};
use merry_llm::ModelRetryPolicy;
use merry_process::{BrowserProcessSpawner, ProcessSession};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, DurableMemory, LivePolicyBaseline, LivePolicyHandle,
    MemoryWriteKind, NetworkAccessPolicy, PermissionAdmissionError,
    PermissionedProcessRunnerFactory, ProcessCommandToolError, ProcessRunner,
    ProcessSessionPermissions, RuntimeProfileBuilder, StaticPermissionedProcessRunnerFactory,
    ToolBuildError, WorkspaceAccessPolicy, process_command_tool, read_background_process_tool,
    request_permissions_tool, stop_background_process_tool,
};
use merry_tools::{
    BrowserConfig, BrowserLaunchSpec, BrowserLauncherFuture, BrowserNetworkTool,
    BrowserProcessHandle, BrowserProcessLauncher, BrowserSessionManager, BrowserTabTool,
    ExternalTreePolicy, ExternalWriteKind, WebFetchConfig, WebFetchTool, WorkspaceToolConfigError,
    WorkspaceToolLimits, WorkspaceTools, WorkspaceToolsConfig, child_browser_process_handle,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;

const PROJECT_CAPABILITY_CONTEXT_ID: &str = "project-capabilities";

#[derive(Clone)]
pub(crate) enum WorkspaceProcessRunnerConfig {
    ReadOnly(Arc<dyn ProcessRunner>),
    ReadOnlySession(ProcessSession),
    Accepted(ProcessSession),
}

/// Workspace tool and process-lane inputs used by the coding profile.
#[derive(Clone)]
pub(crate) struct WorkspaceCodingProfileBuilder {
    pub(crate) root: PathBuf,
    pub(crate) default_working_dir: Option<PathBuf>,
    pub(crate) readonly_resource_roots: Vec<PathBuf>,
    pub(crate) readonly_resource_symlink_targets: Vec<PathBuf>,
    pub(crate) limits: WorkspaceToolLimits,
    pub(crate) read_scope: Option<Vec<PathBuf>>,
    pub(crate) patch_write_scope: Option<Vec<PathBuf>>,
    pub(crate) forbidden_paths: Vec<PathBuf>,
    pub(crate) host_path_policy: HostPathPolicy,
    pub(crate) enable_patch_tool: bool,
    pub(crate) enable_web_tools: bool,
    pub(crate) process_runner: Option<WorkspaceProcessRunnerConfig>,
    pub(crate) browser_process_launcher: Option<Arc<dyn BrowserProcessLauncher>>,
    pub(crate) durable_memory: Option<Arc<DurableMemory>>,
}

impl WorkspaceCodingProfileBuilder {
    /// Creates a profile builder with one workspace root.
    #[must_use]
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            default_working_dir: None,
            readonly_resource_roots: Vec::new(),
            readonly_resource_symlink_targets: Vec::new(),
            limits: WorkspaceToolLimits::default(),
            read_scope: None,
            patch_write_scope: None,
            forbidden_paths: Vec::new(),
            host_path_policy: HostPathPolicy::new(),
            enable_patch_tool: false,
            enable_web_tools: false,
            process_runner: None,
            browser_process_launcher: None,
            durable_memory: None,
        }
    }

    pub(crate) fn durable_memory(mut self, memory: Arc<DurableMemory>) -> Self {
        self.durable_memory = Some(memory);
        self
    }

    /// Replaces the workspace root.
    pub(crate) fn root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    pub(crate) fn default_working_dir(mut self, working_dir: impl Into<PathBuf>) -> Self {
        self.default_working_dir = Some(working_dir.into());
        self
    }

    pub(crate) fn readonly_resource_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.readonly_resource_roots = roots.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn readonly_resource_symlink_targets<I, P>(mut self, targets: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.readonly_resource_symlink_targets = targets.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn limits(mut self, limits: WorkspaceToolLimits) -> Self {
        self.limits = limits;
        self
    }

    pub(crate) fn patch_tool(mut self) -> Self {
        self.enable_patch_tool = true;
        self
    }

    pub(crate) fn web_tools(mut self) -> Self {
        self.enable_web_tools = true;
        self
    }

    pub(crate) fn read_scope<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.read_scope = Some(paths.into_iter().map(Into::into).collect());
        self
    }

    pub(crate) fn patch_write_scope<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.patch_write_scope = Some(paths.into_iter().map(Into::into).collect());
        self
    }

    pub(crate) fn read_only_patch_scope(mut self) -> Self {
        self.patch_write_scope = Some(Vec::new());
        self
    }

    pub(crate) fn forbidden_paths<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.forbidden_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn host_path_policy(mut self, policy: HostPathPolicy) -> Self {
        self.host_path_policy = policy;
        self
    }

    pub(crate) fn read_only_process_runner(mut self, runner: Arc<dyn ProcessRunner>) -> Self {
        self.process_runner = Some(WorkspaceProcessRunnerConfig::ReadOnly(runner));
        self
    }

    pub(crate) fn read_only_process_session(mut self, session: ProcessSession) -> Self {
        self.process_runner = Some(WorkspaceProcessRunnerConfig::ReadOnlySession(session));
        self
    }

    pub(crate) fn accepted_process_session(mut self, session: ProcessSession) -> Self {
        self.process_runner = Some(WorkspaceProcessRunnerConfig::Accepted(session));
        self
    }

    pub(crate) fn browser_process_launcher(
        mut self,
        launcher: Arc<dyn BrowserProcessLauncher>,
    ) -> Self {
        self.browser_process_launcher = Some(launcher);
        self
    }

    pub(crate) fn project_capabilities_block_text(&self) -> String {
        let extra_commands = match &self.process_runner {
            Some(WorkspaceProcessRunnerConfig::ReadOnly(runner)) => runner.extra_commands(),
            Some(
                WorkspaceProcessRunnerConfig::ReadOnlySession(s)
                | WorkspaceProcessRunnerConfig::Accepted(s),
            ) => s.runner().extra_commands(),
            None => Vec::new(),
        };
        let search_tools = SearchToolAvailability::probe_action_path(&extra_commands);
        tracing::debug!(event = "coding.search_tools.probe", availability = ?search_tools);
        let facts = search_tools.summary_line();
        match project_capability_summary_for_root(&self.root) {
            Some(summary) => format!("{summary}\n{facts}"),
            None => facts,
        }
    }

    pub(crate) fn apply_to_runtime_profile(
        self,
        mut builder: RuntimeProfileBuilder,
    ) -> Result<RuntimeProfileBuilder, WorkspaceCodingProfileBuildError> {
        let workspace_writable = self
            .patch_write_scope
            .as_ref()
            .is_none_or(|scope| !scope.is_empty());
        let (live_policy, session_browser_spawner, session_permissions) = match &self.process_runner
        {
            Some(
                WorkspaceProcessRunnerConfig::Accepted(session)
                | WorkspaceProcessRunnerConfig::ReadOnlySession(session),
            ) => {
                let browser_spawner = Some(session.browser_spawner(&self.root));
                if let Some(permissions) = session.session_permissions() {
                    let live_policy = session.live_policy_handle(&self.root, workspace_writable);
                    (live_policy, browser_spawner, permissions)
                } else {
                    let permissions = ProcessSessionPermissions::new();
                    let live_policy = session
                        .live_policy_handle(&self.root, workspace_writable)
                        .with_session_permissions(permissions.view());
                    (live_policy, browser_spawner, permissions)
                }
            }
            _ => {
                let permissions = ProcessSessionPermissions::new();
                let workspace_access = WorkspaceAccessPolicy::new(&self.root, workspace_writable);
                let baseline = LivePolicyBaseline::new(
                    true,
                    Some(workspace_access),
                    Vec::new(),
                    NetworkAccessPolicy::default(),
                );
                let live_policy =
                    LivePolicyHandle::new(baseline).with_session_permissions(permissions.view());
                (live_policy, None, permissions)
            }
        };
        let mut config = WorkspaceToolsConfig::new(self.root.clone())
            .with_default_working_dir(self.default_working_dir)
            .with_readonly_resource_roots(self.readonly_resource_roots)
            .with_readonly_resource_symlink_targets(self.readonly_resource_symlink_targets)
            .with_limits(self.limits)
            .with_read_scope(self.read_scope)
            .with_patch_write_scope(self.patch_write_scope)
            .with_forbidden_paths(self.forbidden_paths)
            .with_write_forbidden_paths(vec![PathBuf::from(".git")])
            .with_host_path_policy(self.host_path_policy)
            .with_live_access_policy(live_policy.clone());
        if let Some(memory) = self.durable_memory.clone() {
            config = config.with_external_tree_policy(Arc::new(DurableMemoryTreePolicy(memory)));
        }
        builder = builder.session_permissions(session_permissions);
        let workspace_tools = WorkspaceTools::new(config)?;
        builder = builder
            .model_retry_policy(ModelRetryPolicy::coding_agent_default())
            .progress_commentary(true)
            .retire_context_summary(PROJECT_CAPABILITY_CONTEXT_ID);

        if self.enable_patch_tool {
            builder = builder.allow_low_risk_apply_patches();
        }

        if let Some(process_runner) = self.process_runner {
            let (runner, accepted_admission, permissioned_factory) = match process_runner {
                WorkspaceProcessRunnerConfig::ReadOnly(runner) => {
                    let permissioned_factory = Arc::new(
                        StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
                    );
                    (
                        runner,
                        None,
                        permissioned_factory as Arc<dyn PermissionedProcessRunnerFactory>,
                    )
                }
                WorkspaceProcessRunnerConfig::ReadOnlySession(session) => {
                    let runner = session.runner();
                    let permissioned_factory = Arc::new(
                        StaticPermissionedProcessRunnerFactory::new(Arc::clone(&runner)),
                    );
                    (
                        runner,
                        None,
                        permissioned_factory as Arc<dyn PermissionedProcessRunnerFactory>,
                    )
                }
                WorkspaceProcessRunnerConfig::Accepted(session) => {
                    let admission = session.admission();
                    let runner = session.runner();
                    let permissioned_factory = session.permissioned_factory();
                    (runner, Some(admission), permissioned_factory)
                }
            };

            let background_control = runner.background_control();
            builder = builder
                .allow_low_risk_process_actions(Arc::clone(&runner))
                .allow_read_only_shell_process_actions(Arc::clone(&runner))
                .permissioned_process_runner_factory(permissioned_factory);
            if let Some(admission) = accepted_admission {
                builder = builder.allow_accepted_local_workspace_process_actions(admission, runner);
            }

            let process_tool = process_command_tool(
                ToolName::new(CODING_LOOP_PROCESS_TOOL)?,
                "Run one shell command through Merry's configured process runner. Pass command as one string (never argv or a bash field); omit cwd or use \".\"/null for the workspace root. Workspace files and paths/host integrations enabled by trusted global config are already available; external paths, .git writes, network, and unconfigured integrations require permissions on this call (or request_permissions after a failure; Linux Unix sockets use exact paths; network is never granted implicitly and must be requested per action). Use background: true with display_name for long-lived services instead of shell `&`/setsid/nohup, and inspect/stop retained processes via read_background_process / stop_background_process.",
            )?;
            builder = builder
                .register_tool(process_tool)
                .register_tool(request_permissions_tool()?);
            if let Some(control) = background_control {
                builder = builder
                    .background_process_control(control)
                    .register_tool(read_background_process_tool()?)
                    .register_tool(stop_background_process_tool()?);
            }
        }

        let tools = if self.enable_patch_tool {
            workspace_tools.into_registered_tools_with_patch()
        } else {
            workspace_tools.into_registered_tools()
        };
        for tool in tools {
            builder = builder.register_tool(tool);
        }
        if self.enable_web_tools {
            // Route web and browser tools through the runtime's permissioned
            // network admission lane while keeping headless Chromium private to
            // `BrowserSessionManager` (never registered in the user-visible
            // background process supervisor). On desktop `--sandbox workspace`,
            // `SessionBrowserProcessLauncher` confines Chromium with
            // `BrowserSandboxProfile` (zero workspace / `$HOME` / `providers/`).
            // Hosts such as `rootshell` may still override or disable launching
            // by supplying an explicit `BrowserProcessLauncher`.
            let mut browser_config =
                BrowserConfig::default().with_live_network_policy(live_policy.clone());
            if let Some(launcher) = self.browser_process_launcher {
                browser_config = browser_config.with_process_launcher(launcher);
            } else if let Some(spawner) = session_browser_spawner {
                browser_config = browser_config
                    .with_process_launcher(Arc::new(SessionBrowserProcessLauncher::new(spawner)));
            }
            let browser_manager = Arc::new(BrowserSessionManager::new(browser_config));
            let web_fetch_config = WebFetchConfig::default().with_live_network_policy(live_policy);
            builder = builder
                .allow_permissioned_network_tools()
                .register_tool(WebFetchTool::new(web_fetch_config).into_registered_tool()?)
                .register_tool(
                    BrowserTabTool::new(Arc::clone(&browser_manager)).into_registered_tool()?,
                )
                .register_tool(BrowserNetworkTool::new(browser_manager).into_registered_tool()?);
        }

        Ok(builder)
    }

    pub(crate) fn hash_material(&self) -> Vec<u8> {
        let mut material = Vec::new();
        append_hash_field(
            &mut material,
            "workspace-root",
            &self.root.to_string_lossy(),
        );
        for root in &self.readonly_resource_roots {
            append_hash_field(
                &mut material,
                "readonly-resource-root",
                &root.to_string_lossy(),
            );
        }
        for target in &self.readonly_resource_symlink_targets {
            append_hash_field(
                &mut material,
                "readonly-resource-symlink-target",
                &target.to_string_lossy(),
            );
        }
        append_hash_field(
            &mut material,
            "patch-tool",
            if self.enable_patch_tool { "on" } else { "off" },
        );
        if self.enable_web_tools {
            append_hash_field(&mut material, "web-tools", "on");
        }
        match self.read_scope.as_ref() {
            None => append_hash_field(&mut material, "read-scope-state", "unrestricted"),
            Some(paths) => {
                append_hash_field(&mut material, "read-scope-state", "restricted");
                for path in paths {
                    append_hash_field(&mut material, "read-scope", &path.to_string_lossy());
                }
            }
        }
        match self.patch_write_scope.as_ref() {
            None => append_hash_field(&mut material, "patch-write-scope-state", "unrestricted"),
            Some(paths) => {
                append_hash_field(&mut material, "patch-write-scope-state", "restricted");
                for path in paths {
                    append_hash_field(&mut material, "patch-write-scope", &path.to_string_lossy());
                }
            }
        }
        for path in &self.forbidden_paths {
            append_hash_field(&mut material, "forbidden-path", &path.to_string_lossy());
        }
        for path in self.host_path_policy.denied() {
            append_hash_field(
                &mut material,
                "denied-absolute-path",
                &path.to_string_lossy(),
            );
        }
        for path in self.host_path_policy.product_readonly() {
            append_hash_field(
                &mut material,
                "readonly-product-path",
                &path.to_string_lossy(),
            );
        }
        for (name, value) in [
            ("max-read-bytes", self.limits.max_read_bytes),
            ("max-read-lines", self.limits.max_read_lines),
            ("max-write-bytes", self.limits.max_write_bytes),
            ("max-patch-bytes", self.limits.max_patch_bytes),
        ] {
            append_hash_field(&mut material, name, &value.to_string());
        }
        let process_runner_label = match &self.process_runner {
            None => "none",
            Some(
                WorkspaceProcessRunnerConfig::ReadOnly(_)
                | WorkspaceProcessRunnerConfig::ReadOnlySession(_),
            ) => "read-only",
            Some(WorkspaceProcessRunnerConfig::Accepted(session)) => {
                let admission = session.admission();
                append_hash_field(
                    &mut material,
                    "process-sandbox",
                    sandbox_profile_label(admission),
                );
                append_hash_field(
                    &mut material,
                    "process-permission-profile",
                    admission.permission_profile_id().as_str(),
                );
                "accepted-process-permissioned"
            }
        };
        append_hash_field(&mut material, "process-runner", process_runner_label);
        material
    }
}

fn sandbox_profile_label(admission: AcceptedLocalWorkspaceProcessAdmission) -> &'static str {
    admission.sandbox_profile().as_str()
}

fn append_hash_field(material: &mut Vec<u8>, name: &str, value: &str) {
    material.extend_from_slice(name.as_bytes());
    material.push(0);
    material.extend_from_slice(&(value.len() as u64).to_be_bytes());
    material.extend_from_slice(value.as_bytes());
}

#[derive(Debug)]
struct SessionBrowserProcessLauncher {
    spawner: BrowserProcessSpawner,
}

impl SessionBrowserProcessLauncher {
    fn new(spawner: BrowserProcessSpawner) -> Self {
        Self { spawner }
    }
}

impl BrowserProcessLauncher for SessionBrowserProcessLauncher {
    fn launch(
        &self,
        spec: BrowserLaunchSpec,
    ) -> BrowserLauncherFuture<'_, Result<Box<dyn BrowserProcessHandle>, String>> {
        Box::pin(async move {
            let child = self
                .spawner
                .spawn(&spec.executable, &spec.args, spec.profile_dir.as_deref())
                .await
                .map_err(|error| error.to_string())?;
            child_browser_process_handle(child)
        })
    }
}

#[derive(Debug)]
struct DurableMemoryTreePolicy(Arc<DurableMemory>);

impl ExternalTreePolicy for DurableMemoryTreePolicy {
    fn root(&self) -> &Path {
        self.0.layout().root()
    }

    fn governs_path(&self, path: &Path) -> bool {
        self.0.governs_path(path)
    }

    fn on_text_read(&self, path: &Path) -> Result<(), String> {
        self.0.note_read(path).map_err(|error| error.to_string())
    }

    fn authorize_write(
        &self,
        kind: ExternalWriteKind,
        path: &Path,
        byte_len: usize,
    ) -> Result<(), String> {
        let memory_kind = match kind {
            ExternalWriteKind::Create => MemoryWriteKind::Create,
            ExternalWriteKind::Update => MemoryWriteKind::Update,
            ExternalWriteKind::Delete => MemoryWriteKind::Delete,
        };
        self.0
            .authorize_write(memory_kind, path, byte_len)
            .map_err(|error| error.to_string())
    }

    fn on_writes_committed(&self, paths: &[PathBuf]) -> Result<(), String> {
        self.0
            .refresh_after_writes(paths)
            .map_err(|error| error.to_string())
    }
}

/// Errors raised while composing workspace tools into the coding profile.
#[derive(Debug, Error)]
pub(crate) enum WorkspaceCodingProfileBuildError {
    /// Workspace tool configuration was invalid.
    #[error(transparent)]
    WorkspaceTools(#[from] WorkspaceToolConfigError),
    /// The process command tool could not be constructed.
    #[error(transparent)]
    ProcessTool(#[from] ProcessCommandToolError),
    /// The permission request tool could not be constructed.
    #[error(transparent)]
    PermissionTool(#[from] PermissionAdmissionError),
    /// A static workspace tool name failed validation.
    #[error(transparent)]
    Core(#[from] merry_core::CoreError),
    /// A web or browser tool schema failed construction.
    #[error(transparent)]
    WebToolBuild(#[from] ToolBuildError),
}
