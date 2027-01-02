use crate::cli_error::{CliError, unexpected, usage_error};
use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
use crate::config::{MerryConfig, TuiUiConfig, XdgPaths};
use crate::program_status::{ProgramStatusKind, ProgramStatusReport};
use crate::provider_management::ProviderManagementService;
use crate::workspace_trust::{self, TrustWorkspace, WorkspaceLaunch};

use config::{TuiConfig, TuiFlagOverrides};
use input_history_store::InputHistoryStore;
use keymap::Keymap;
use merry::events::SessionId;
use merry_app::preferences::{TuiPreferences, TuiPreferencesStore, TuiSettingsDefaults};
pub(crate) use merry_app::preferences::{
    resolve_effective_auto_fallback, resolve_effective_permission_mode, resolve_effective_sandbox,
};
use merry_app::session_list::{TuiSessionMetadata, TuiSessionStore, now_unix_ms};
pub(crate) use merry_app::{preferences, session_list};
use projector::TuiProjector;
use session_picker::SessionPickerSelection;
use state::TuiState;
use terminal::TerminalSession;
use theme::TuiTheme;

mod click_target;
mod clipboard;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod clipboard_image;
mod command;
mod command_controller;
mod command_details;
mod completion;
pub mod config;
mod controller;
mod controller_provider;
mod copy_controls;
mod fuzzy;
pub mod glyphs;
mod handoff_launch;
mod handoff_view;
mod highlight;
#[cfg(feature = "syntax-highlight")]
mod highlight_syntect;
mod input;
mod input_history_store;
mod input_layout;
pub mod keymap;
mod layout;
mod links;
mod markdown;
mod media_paste;
mod modal_frame;
mod motion;
mod output_rate;
mod overlay;
mod overlay_render;
mod paste_burst;
mod permission_dock;
mod permission_render;
mod plan_controller;
mod plan_view;
mod process_output;
mod projector;
mod provider_overlay;
mod provider_render;
mod provider_selection;
mod provider_setup;
mod reasoning_picker;
mod render;
mod runtime;
mod session_picker;
mod settings_overlay;
mod settings_permissions;
mod settings_render;
mod skills_overlay;
mod state;
mod status;
mod subagent_view;
mod task_dock;
mod tasks;
pub mod terminal;
mod text_interaction;
mod text_wrap;
pub mod theme;
mod tips;
mod todo_dock;
mod tool_error;
mod transcript;
pub mod trust_dialog;
mod user_shell;
pub mod virtual_terminal;
mod vt_input;

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod handoff_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(test)]
mod slash_stop_tests;
#[cfg(test)]
mod slash_tests;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trust_persistence_tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    New,
    ResumePicker,
    ResumeSession(SessionId),
}

async fn open_workspace(
    terminal: &mut TerminalSession,
    launch: WorkspaceLaunch,
    theme: &TuiTheme,
) -> Result<Option<workspace_trust::ResolvedWorkspace>, CliError> {
    match launch {
        WorkspaceLaunch::Ready(workspace) => Ok(Some(workspace)),
        WorkspaceLaunch::Ask(pending) => {
            let message = "Waiting for workspace trust confirmation";
            terminal.report_program_status(ProgramStatusReport::blocked(
                ProgramStatusKind::Permission,
                message,
            ));
            let choice = trust_dialog::ask(terminal, pending.root(), theme).await?;
            pending.complete(choice)
        }
    }
}

async fn resolve_direct_resume_selection(
    store: &TuiSessionStore,
    session_id: &SessionId,
    workspace_root: &std::path::Path,
) -> Result<SessionPickerSelection, CliError> {
    let exists = store
        .session_state_store()
        .contains_session(session_id)
        .await
        .map_err(unexpected)?;
    if !exists {
        return Err(usage_error(format!(
            "session {session_id} was not found; run `merry resume` to list saved sessions"
        )));
    }
    let metadata = store
        .read_metadata_async(session_id)
        .await?
        .unwrap_or_else(|| {
            TuiSessionMetadata::new(
                session_id.clone(),
                workspace_root.to_path_buf(),
                now_unix_ms(),
            )
        });
    Ok(SessionPickerSelection::Resume(metadata))
}

/// Launch parameters for Merry's desktop interactive TUI (`run_desktop`).
pub use controller_provider::model_cards::ModelCardsHost;

pub struct DesktopRunOptions<'a> {
    pub merry_config: Option<&'a MerryConfig>,
    pub launch_mode: LaunchMode,
    pub sandbox_mode: SandboxMode,
    pub permission_mode: PermissionMode,
    pub auto_fallback: AutoFallback,
    pub flag_overrides: TuiFlagOverrides,
    pub trust_workspace: Option<TrustWorkspace>,
    pub update_notice: Option<tokio::sync::watch::Receiver<Option<String>>>,
    pub model_cards: Option<controller_provider::model_cards::ModelCardsHost>,
}

pub async fn run(options: DesktopRunOptions<'_>) -> Result<(), CliError> {
    run_desktop_session(options).await
}

/// Runs Merry's interactive TUI on an already-initialized [`TerminalSession`]
/// using explicit [`TuiConfig`] without touching desktop XDG paths, disk
/// provider config, or process-global environment variables.
pub async fn run_with_config(
    terminal: &mut TerminalSession,
    config: TuiConfig,
) -> Result<(), CliError> {
    let ui = config.ui().clone();
    crate::config::validate_tui_config(&ui).map_err(|error| usage_error(error.to_string()))?;
    let keymap = Keymap::from_config(&ui.keymap).map_err(unexpected)?;
    let configured_theme = TuiTheme::from_config_opaque(&ui.theme).map_err(unexpected)?;
    let workspace_root = config.workspace_root().to_path_buf();
    let state_dir = config.state_dir().to_path_buf();

    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    let preferences_store = TuiPreferencesStore::new(state_dir.join("tui-preferences.toml"));
    let input_history_store = InputHistoryStore::for_workspace(&state_dir, &workspace_root);
    let settings_defaults = config::settings_defaults_from_tui_config(&config);
    let preferences = preferences_store.load().await.map_err(unexpected)?;
    let startup_theme = resolve_picker_theme(&preferences, &settings_defaults, &configured_theme);

    let effective_config = if config.skip_workspace_trust() {
        config
    } else {
        let (trust_root, stored) =
            workspace_trust::lookup_stored_trust_async(workspace_root.clone(), state_dir.clone())
                .await?;
        match stored {
            Some(TrustWorkspace::Yes) => config.with_workspace_writable(true),
            Some(TrustWorkspace::No) => config.with_workspace_writable(false),
            None => {
                terminal.report_program_status(ProgramStatusReport::blocked(
                    ProgramStatusKind::Permission,
                    "Waiting for workspace trust confirmation",
                ));
                match trust_dialog::ask(terminal, &trust_root, &startup_theme).await? {
                    workspace_trust::PromptedChoice::Exit => return Ok(()),
                    workspace_trust::PromptedChoice::Open { writable, remember } => {
                        if remember {
                            let choice = if writable {
                                TrustWorkspace::Yes
                            } else {
                                TrustWorkspace::No
                            };
                            workspace_trust::remember_trust_async(trust_root, state_dir, choice)
                                .await?;
                        }
                        config.with_workspace_writable(writable)
                    }
                }
            }
        }
    };

    let launch_mode = effective_config.launch_mode().clone();
    run_session_loop(
        terminal,
        SessionLoopContext {
            ui_config: ui,
            keymap,
            configured_theme,
            session_store,
            preferences_store,
            input_history_store,
            workspace_root,
            preferences,
            settings_defaults,
            launch_mode,
        },
        SessionLoopHost::Direct {
            config: &effective_config,
        },
    )
    .await
}

async fn run_desktop_session(options: DesktopRunOptions<'_>) -> Result<(), CliError> {
    let DesktopRunOptions {
        merry_config,
        launch_mode,
        sandbox_mode,
        permission_mode,
        auto_fallback,
        flag_overrides,
        trust_workspace,
        update_notice,
        model_cards,
    } = options;
    let model_cards_registry = model_cards
        .as_ref()
        .map(|host| std::sync::Arc::clone(&host.registry))
        .unwrap_or_else(|| std::sync::Arc::new(merry_app::model_cards::ModelCardRegistry::empty()));
    let model_cards_sync = model_cards.and_then(|host| host.sync);
    let ui_config = merry_config
        .map(MerryConfig::tui_config)
        .transpose()
        .map_err(crate::cli_error::unexpected)?
        .unwrap_or_default();
    let keymap = Keymap::from_config(&ui_config.keymap).map_err(crate::cli_error::unexpected)?;
    let configured_theme =
        TuiTheme::from_config_opaque(&ui_config.theme).map_err(crate::cli_error::unexpected)?;
    let paths = XdgPaths::from_env().map_err(crate::cli_error::unexpected)?;
    let mut provider_management =
        ProviderManagementService::new(paths.clone()).map_err(crate::cli_error::unexpected)?;
    let preferences_store = TuiPreferencesStore::new(paths.tui_preferences_file());
    let mut active_config = provider_management
        .config()
        .cloned()
        .or_else(|| merry_config.cloned());
    let mut settings_defaults = settings_defaults_for_desktop(
        active_config.as_ref(),
        sandbox_mode,
        permission_mode,
        auto_fallback,
        flag_overrides,
    )
    .map_err(crate::cli_error::unexpected)?;
    let mut preferences = preferences_store
        .load()
        .await
        .map_err(crate::cli_error::unexpected)?;
    let startup_sandbox = resolve_effective_sandbox(flag_overrides, &preferences, sandbox_mode);
    if startup_sandbox == SandboxMode::Workspace
        && let Err(error) = merry::process::probe_workspace_sandbox()
    {
        return Err(crate::cli_error::unexpected(format!(
            "{error}\nSee SANDBOX.md (https://github.com/locez/merry/blob/main/SANDBOX.md)."
        )));
    }
    let startup_theme = resolve_picker_theme(&preferences, &settings_defaults, &configured_theme);
    let launch =
        workspace_trust::prepare_product_workspace(startup_sandbox, trust_workspace, &paths)?;
    let mut terminal = match TerminalSession::enter() {
        Ok(terminal) => terminal,
        Err(error) => {
            return Err(match &launch {
                WorkspaceLaunch::Ask(pending) => {
                    workspace_trust::prompt_unavailable(pending.root())
                }
                WorkspaceLaunch::Ready(_) => crate::cli_error::unexpected(error),
            });
        }
    };
    let Some(workspace) = open_workspace(&mut terminal, launch, &startup_theme).await? else {
        return Ok(());
    };
    let workspace_root = workspace.root;
    let workspace_writable = workspace.writable;
    let session_store = TuiSessionStore::new(paths.sessions_dir());
    if !provider_setup::has_runtime_selection(active_config.as_ref(), &preferences) {
        let message = "Waiting for provider setup";
        terminal.report_program_status(ProgramStatusReport::blocked(
            ProgramStatusKind::Auth,
            message,
        ));
        let mut setup_state = TuiState::new(
            workspace_root.clone(),
            "Provider setup".to_owned(),
            keymap.clone(),
            configured_theme.clone(),
        );
        setup_state.configure_preferences(preferences.clone(), settings_defaults.clone());
        let Some(configured) = provider_setup::run_provider_setup(
            &mut terminal,
            &mut setup_state,
            &mut provider_management,
            &preferences_store,
            preferences,
        )
        .await?
        else {
            return Ok(());
        };
        preferences = configured;
        active_config = provider_management.config().cloned();
        settings_defaults = settings_defaults_for_desktop(
            active_config.as_ref(),
            sandbox_mode,
            permission_mode,
            auto_fallback,
            flag_overrides,
        )
        .map_err(crate::cli_error::unexpected)?;
    }
    let input_history_store = InputHistoryStore::for_workspace(paths.data_dir(), &workspace_root);
    run_session_loop(
        &mut terminal,
        SessionLoopContext {
            ui_config,
            keymap,
            configured_theme,
            session_store,
            preferences_store,
            input_history_store,
            workspace_root,
            preferences,
            settings_defaults,
            launch_mode,
        },
        SessionLoopHost::Desktop(Box::new(DesktopSessionHost {
            merry_config,
            active_config,
            paths,
            provider_management,
            workspace_writable,
            sandbox_mode,
            permission_mode,
            auto_fallback,
            flag_overrides,
            update_notice,
            model_cards_registry,
            model_cards_sync,
        })),
    )
    .await
}

struct SessionLoopContext {
    ui_config: TuiUiConfig,
    keymap: Keymap,
    configured_theme: TuiTheme,
    session_store: TuiSessionStore,
    preferences_store: TuiPreferencesStore,
    input_history_store: InputHistoryStore,
    workspace_root: std::path::PathBuf,
    preferences: TuiPreferences,
    settings_defaults: TuiSettingsDefaults,
    launch_mode: LaunchMode,
}

struct DesktopSessionHost<'a> {
    merry_config: Option<&'a MerryConfig>,
    active_config: Option<MerryConfig>,
    paths: XdgPaths,
    provider_management: ProviderManagementService,
    workspace_writable: bool,
    sandbox_mode: SandboxMode,
    permission_mode: PermissionMode,
    auto_fallback: AutoFallback,
    flag_overrides: TuiFlagOverrides,
    update_notice: Option<tokio::sync::watch::Receiver<Option<String>>>,
    model_cards_registry: std::sync::Arc<merry_app::model_cards::ModelCardRegistry>,
    model_cards_sync: Option<merry_app::model_cards::ModelCardsSyncService>,
}

enum SessionLoopHost<'a> {
    Direct { config: &'a TuiConfig },
    Desktop(Box<DesktopSessionHost<'a>>),
}

async fn run_session_loop(
    terminal: &mut TerminalSession,
    mut ctx: SessionLoopContext,
    mut host: SessionLoopHost<'_>,
) -> Result<(), CliError> {
    let allow_cross_workspace_resume = matches!(host, SessionLoopHost::Desktop(_));
    let mut current_picker_theme = resolve_picker_theme(
        &ctx.preferences,
        &ctx.settings_defaults,
        &ctx.configured_theme,
    );
    let mut current_picker_brand = ctx
        .preferences
        .brand_mark
        .unwrap_or(ctx.ui_config.brand_mark);
    let mut selection = match ctx.launch_mode {
        LaunchMode::New => SessionPickerSelection::New,
        LaunchMode::ResumePicker => {
            let opts = session_picker::SessionPickerLaunchOptions::new(
                current_picker_brand,
                allow_cross_workspace_resume,
            );
            pick_session_idle(
                terminal,
                &ctx.session_store,
                &ctx.workspace_root,
                &current_picker_theme,
                opts,
            )
            .await?
        }
        LaunchMode::ResumeSession(session_id) => {
            resolve_direct_resume_selection(&ctx.session_store, &session_id, &ctx.workspace_root)
                .await?
        }
    };

    let mut announce_new_session = false;
    let mut pending_resume_hint: Option<(runtime::ResumeFailureKind, String, std::path::PathBuf)> =
        None;
    let mut pending_handoff: Option<handoff_launch::HandoffLaunchSpec> = None;
    loop {
        if matches!(selection, SessionPickerSelection::Quit) {
            terminal.clear_program_resume();
            return Ok(());
        }

        if let SessionLoopHost::Desktop(desktop) = &mut host
            && let SessionPickerSelection::Resume(ref mut metadata) = selection
            && metadata.workspace_root != ctx.workspace_root
        {
            let effective_sandbox = resolve_effective_sandbox(
                desktop.flag_overrides,
                &ctx.preferences,
                desktop.sandbox_mode,
            );
            let target_dir = metadata.workspace_root.clone();
            let switch_paths = desktop.paths.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                if !target_dir.is_dir() {
                    return Err(format!("Directory not found: {}", target_dir.display()));
                }
                workspace_trust::prepare_product_workspace_at(
                    Some(&target_dir),
                    effective_sandbox,
                    None,
                    &switch_paths,
                )
                .map_err(|error| error.to_string())
            })
            .await
            .map_err(unexpected)?;
            let feedback = match prepared {
                Ok(launch) => {
                    match open_workspace(terminal, launch, &current_picker_theme).await? {
                        Some(next) => {
                            metadata.workspace_root = next.root.clone();
                            ctx.workspace_root = next.root;
                            desktop.workspace_writable = next.writable;
                            ctx.input_history_store = InputHistoryStore::for_workspace(
                                desktop.paths.data_dir(),
                                &ctx.workspace_root,
                            );
                            None
                        }
                        None => Some(("Directory switch cancelled".to_owned(), false)),
                    }
                }
                Err(message) => Some((message, true)),
            };
            if let Some(feedback) = feedback {
                let mut opts =
                    session_picker::SessionPickerLaunchOptions::new(current_picker_brand, true);
                opts.feedback = Some(feedback);
                selection = pick_session_idle(
                    terminal,
                    &ctx.session_store,
                    &ctx.workspace_root,
                    &current_picker_theme,
                    opts,
                )
                .await?;
                continue;
            }
        }

        let start_result = match &host {
            SessionLoopHost::Direct { config } => {
                runtime::start_tui_runtime_session_with_config(
                    config,
                    ctx.session_store.clone(),
                    selection,
                    &ctx.preferences,
                )
                .await
            }
            SessionLoopHost::Desktop(desktop) => {
                let effective_sandbox = resolve_effective_sandbox(
                    desktop.flag_overrides,
                    &ctx.preferences,
                    desktop.sandbox_mode,
                );
                let effective_permission_mode = resolve_effective_permission_mode(
                    desktop.flag_overrides,
                    &ctx.preferences,
                    desktop.permission_mode,
                );
                let effective_auto_fallback = resolve_effective_auto_fallback(
                    desktop.flag_overrides,
                    &ctx.preferences,
                    desktop.auto_fallback,
                );
                runtime::start_tui_runtime_session(
                    desktop.active_config.as_ref(),
                    ctx.session_store.clone(),
                    selection,
                    &ctx.preferences,
                    runtime::TuiSessionLaunch {
                        sandbox_mode: effective_sandbox,
                        configured_sandbox_mode: desktop.sandbox_mode,
                        permission_mode: effective_permission_mode,
                        auto_fallback: effective_auto_fallback,
                        configured_permission_mode: desktop.permission_mode,
                        configured_auto_fallback: desktop.auto_fallback,
                        flag_overrides: desktop.flag_overrides,
                        workspace_root: ctx.workspace_root.clone(),
                        workspace_writable: desktop.workspace_writable,
                        siwc_pool: desktop.provider_management.siwc_pool().clone(),
                        model_cards: std::sync::Arc::clone(&desktop.model_cards_registry),
                    },
                )
                .await
            }
        };

        let mut session = match start_result {
            Ok(session) => session,
            Err(runtime::TuiSessionStartError::ResumeUnavailable {
                kind,
                session_id,
                session_dir,
            }) => {
                let old_id = session_id.as_str().to_owned();
                let mut opts = session_picker::SessionPickerLaunchOptions::new(
                    current_picker_brand,
                    allow_cross_workspace_resume,
                );
                opts.notice = Some(session_picker::SessionPickerNotice {
                    kind,
                    session_dir: session_dir.clone(),
                });
                selection = pick_session_idle(
                    terminal,
                    &ctx.session_store,
                    &ctx.workspace_root,
                    &current_picker_theme,
                    opts,
                )
                .await?;
                if matches!(selection, SessionPickerSelection::New) {
                    announce_new_session = true;
                    pending_resume_hint = Some((kind, old_id, session_dir));
                }
                continue;
            }
            Err(runtime::TuiSessionStartError::Fatal(error)) => return Err(error),
        };

        let hydration = TuiHydrationContext {
            ui_config: &ctx.ui_config,
            keymap: &ctx.keymap,
            configured_theme: &ctx.configured_theme,
            input_history_store: &ctx.input_history_store,
            preferences: &ctx.preferences,
            settings_defaults: &ctx.settings_defaults,
        };
        let mut state = hydrate_tui_state(
            &session,
            &hydration,
            announce_new_session,
            &mut pending_resume_hint,
        )
        .await?;
        if let Some(spec) = pending_handoff.take()
            && let Err(error) =
                handoff_launch::apply_handoff_to_new_session(&mut session, &mut state, spec).await
        {
            state.show_error_dialog("Handoff launch failed", error.to_string());
        }
        let controller_host = match &mut host {
            SessionLoopHost::Direct { .. } => controller::ControllerHost {
                preferences_store: &ctx.preferences_store,
                input_history_store: &ctx.input_history_store,
                provider_management: None,
                allow_cross_workspace_resume: false,
                update_notice: None,
                model_cards_sync: None,
            },
            SessionLoopHost::Desktop(desktop) => controller::ControllerHost {
                preferences_store: &ctx.preferences_store,
                input_history_store: &ctx.input_history_store,
                provider_management: Some(&mut desktop.provider_management),
                allow_cross_workspace_resume: true,
                update_notice: desktop.update_notice.as_mut(),
                model_cards_sync: desktop.model_cards_sync.as_ref(),
            },
        };
        let exit = controller::run_controller(terminal, session, state, controller_host).await?;

        if let SessionLoopHost::Desktop(desktop) = &mut host {
            desktop.active_config = desktop
                .provider_management
                .config()
                .cloned()
                .or_else(|| desktop.merry_config.cloned());
            ctx.settings_defaults = settings_defaults_for_desktop(
                desktop.active_config.as_ref(),
                desktop.sandbox_mode,
                desktop.permission_mode,
                desktop.auto_fallback,
                desktop.flag_overrides,
            )
            .map_err(unexpected)?;
        }
        ctx.preferences = ctx.preferences_store.load().await.map_err(unexpected)?;
        current_picker_theme = resolve_picker_theme(
            &ctx.preferences,
            &ctx.settings_defaults,
            &ctx.configured_theme,
        );
        current_picker_brand = ctx
            .preferences
            .brand_mark
            .unwrap_or(ctx.ui_config.brand_mark);

        match exit {
            controller::ControllerExit::Quit => {
                terminal.clear_program_resume();
                return Ok(());
            }
            controller::ControllerExit::TerminalClosed => return Ok(()),
            controller::ControllerExit::NewSession => {
                terminal.clear_program_resume();
                terminal.report_program_status(ProgramStatusReport::idle());
                announce_new_session = true;
                selection = SessionPickerSelection::New;
            }
            controller::ControllerExit::SwitchSession(metadata) => {
                terminal.report_program_status(ProgramStatusReport::idle());
                announce_new_session = false;
                selection = SessionPickerSelection::Resume(metadata);
            }
            controller::ControllerExit::Handoff(spec) => {
                terminal.clear_program_resume();
                terminal.report_program_status(ProgramStatusReport::idle());
                announce_new_session = false;
                selection = SessionPickerSelection::New;
                pending_handoff = Some(spec);
            }
        }
    }
}

async fn pick_session_idle(
    terminal: &mut TerminalSession,
    store: &TuiSessionStore,
    workspace_root: &std::path::Path,
    theme: &TuiTheme,
    options: session_picker::SessionPickerLaunchOptions,
) -> Result<SessionPickerSelection, CliError> {
    terminal.clear_program_resume();
    terminal.report_program_status(ProgramStatusReport::idle());
    session_picker::pick_session(terminal, store, workspace_root, theme, options).await
}

fn settings_defaults_for_desktop(
    active_config: Option<&MerryConfig>,
    sandbox_mode: SandboxMode,
    permission_mode: PermissionMode,
    auto_fallback: AutoFallback,
    flag_overrides: TuiFlagOverrides,
) -> Result<TuiSettingsDefaults, crate::config::ConfigError> {
    let mut defaults =
        TuiSettingsDefaults::from_config(active_config)?.with_explicit_cli_flags(flag_overrides);
    if active_config.is_none() {
        if flag_overrides.sandbox.is_none() {
            defaults.sandbox = sandbox_mode;
        }
        if flag_overrides.permission_mode.is_none() {
            defaults.permission_mode = permission_mode;
        }
        if flag_overrides.auto_fallback.is_none() {
            defaults.auto_fallback = auto_fallback;
        }
    }
    Ok(defaults)
}

fn resolve_picker_theme(
    preferences: &TuiPreferences,
    settings_defaults: &TuiSettingsDefaults,
    configured_theme: &TuiTheme,
) -> TuiTheme {
    let transparent = preferences
        .transparent_background
        .unwrap_or(settings_defaults.transparent_background);
    preferences
        .theme_preset
        .map(TuiTheme::from_preset)
        .unwrap_or_else(|| configured_theme.clone())
        .with_transparent_background(transparent)
}

struct TuiHydrationContext<'a> {
    ui_config: &'a TuiUiConfig,
    keymap: &'a Keymap,
    configured_theme: &'a TuiTheme,
    input_history_store: &'a InputHistoryStore,
    preferences: &'a TuiPreferences,
    settings_defaults: &'a TuiSettingsDefaults,
}

async fn hydrate_tui_state(
    session: &runtime::TuiRuntimeSession,
    ctx: &TuiHydrationContext<'_>,
    announce_new_session: bool,
    pending_resume_hint: &mut Option<(runtime::ResumeFailureKind, String, std::path::PathBuf)>,
) -> Result<TuiState, CliError> {
    let ui_config = ctx.ui_config;
    let mut state = TuiState::new(
        session.workspace_root.clone(),
        session.model_label.clone(),
        ctx.keymap.clone(),
        ctx.configured_theme.clone(),
    )
    .with_successful_command_output(ui_config.show_successful_command_output)
    .with_show_tips(ui_config.show_tips)
    .with_copy_button_position(ui_config.copy_button_position)
    .with_mouse_scroll_lines(ui_config.mouse_scroll_lines)
    .with_animations(ui_config.animations)
    .with_max_reading_width(ui_config.max_reading_width)
    .with_brand_mark(ui_config.brand_mark)
    .with_header_items(ui_config.header_items.clone())
    .with_session_topic(session.metadata.topic.clone());
    state.set_input_history(ctx.input_history_store.load().await);
    state.set_model(session.model_identity());
    state.set_completion_skills(session.skills.clone());
    state.configure_preferences(ctx.preferences.clone(), ctx.settings_defaults.clone());
    state.sync_active_permission_posture(
        session.active_sandbox_mode(),
        session.active_permission_mode(),
    );
    let plan_snapshot = session.plan_session_snapshot().await;
    let plan_docs = session.plan_documents().await;
    state.plan_mut().hydrate(plan_snapshot, plan_docs);
    let todo_items = session.todo_items().await;
    state.todo_dock_mut().set_items(todo_items);
    if session.resumed {
        let transcript = session.session_transcript().await?;
        if transcript.is_empty() {
            state.push_timeline_item(state::TimelineItem::Muted {
                title: "Resumed".to_owned(),
                detail: session.metadata.session_id.as_str().to_owned(),
            });
        } else {
            let mut projector = TuiProjector::default();
            for item in transcript {
                projector.apply_transcript_item(item, &mut state);
            }
        }
        if let Ok(archived_segments) = session.handle().archived_segment_numbers().await {
            state.set_unloaded_archive_segments(archived_segments);
        }
        if let Some(subagents) = session.handle().subagent_tree_snapshot().await {
            state.apply_subagent_status_views(&subagents);
        }
        if let Some(usage) = session.handle().usage().await {
            state.set_usage(usage);
            state.invalidate_usage_context_if_window_mismatch();
        }
    } else if announce_new_session {
        state.push_timeline_item(state::TimelineItem::Muted {
            title: "New session".to_owned(),
            detail: session.metadata.session_id.as_str().to_owned(),
        });
    }
    if !session.resumed
        && let Some((kind, old_id, old_dir)) = pending_resume_hint.take()
    {
        let (title, lead) = match kind {
            runtime::ResumeFailureKind::IncompatibleFormat => (
                "Previous session format incompatible",
                format!(
                    "Session {old_id} uses a different format and could not be resumed directly."
                ),
            ),
            runtime::ResumeFailureKind::AlreadyOpen => (
                "Previous session is open elsewhere",
                format!("Session {old_id} is currently open in another window."),
            ),
        };
        state.push_timeline_item(state::TimelineItem::LocalCommand {
            title: title.to_owned(),
            body: format!(
                "{lead}\nYou can ask this new session to read important context from:\n{}",
                old_dir.display()
            ),
        });
    }
    project_mcp_startup_warnings(&mut state, &session.startup_warnings);
    Ok(state)
}

fn project_mcp_startup_warnings(
    state: &mut TuiState,
    warnings: &[merry::mcp::McpServerDiagnostic],
) {
    for warning in warnings {
        state.push_timeline_item(state::TimelineItem::Diagnostic {
            title: "MCP startup warning".to_owned(),
            body: crate::mcp_tools::format_mcp_warning(warning),
        });
    }
}

#[cfg(test)]
mod direct_resume_tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn direct_resume_loads_existing_metadata_or_synthesizes_and_rejects_missing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = TuiSessionStore::new(temp.path().to_path_buf());
        let workspace = std::path::PathBuf::from("/repo");

        let missing = SessionId::new("missing-session").expect("valid session id");
        let error = resolve_direct_resume_selection(&store, &missing, &workspace)
            .await
            .expect_err("missing session should fail");
        assert!(
            matches!(error, CliError::Usage(ref msg) if msg.contains("missing-session")),
            "unexpected error: {error:?}"
        );

        let saved_id = SessionId::new("saved-session").expect("valid session id");
        let journal_dir = store.session_dir(&saved_id);
        fs::create_dir_all(&journal_dir).expect("session dir");
        fs::write(journal_dir.join("journal.jsonl"), "{}\n").expect("journal placeholder");
        let mut meta = TuiSessionMetadata::new(saved_id.clone(), workspace.clone(), 42);
        meta.topic = Some("Existing topic".to_owned());
        store.write_metadata(&meta).expect("write metadata");

        let loaded = resolve_direct_resume_selection(&store, &saved_id, &workspace)
            .await
            .expect("saved session should resolve");
        assert_eq!(loaded, SessionPickerSelection::Resume(meta));

        let headless_id = SessionId::new("headless-no-meta").expect("valid session id");
        let headless_dir = store.session_dir(&headless_id);
        fs::create_dir_all(&headless_dir).expect("headless dir");
        fs::write(headless_dir.join("journal.jsonl"), "{}\n").expect("journal placeholder");
        let synthesized = resolve_direct_resume_selection(&store, &headless_id, &workspace)
            .await
            .expect("session without meta.json should synthesize metadata");
        match synthesized {
            SessionPickerSelection::Resume(metadata) => {
                assert_eq!(metadata.session_id, headless_id);
                assert_eq!(metadata.workspace_root, workspace);
            }
            other => panic!("expected Resume selection, got {other:?}"),
        }
    }
}
