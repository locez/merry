use crate::{
    coding::{PermissionMode, SandboxMode},
    tui::{
        click_target::{StatusAction, status_action_label, status_actions, status_chips},
        config::TuiFlagOverrides,
        controller::{
            ControllerEffect, apply_preferences_and_sync_model, handle_key_event,
            handle_mouse_input,
        },
        keymap::Keymap,
        overlay::{Overlay, SettingItem},
        preferences::{TuiPreferences, TuiSettingsDefaults},
        render::{cockpit_rects, prepare_viewport, render_to_buffer, render_to_text},
        settings_overlay::SettingsCategory,
        state::TuiState,
        tests::rendered_buffer_text,
        text_interaction::MouseInput,
        theme::{SemanticColor, ThemePreset, TuiTheme},
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use merry::{
    events::AgentRunState,
    permissions::{
        ActivePermissionGrants, SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
    },
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Size},
    style::{Color, Modifier},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct VirtualCapture {
    bytes: Arc<Mutex<Vec<u8>>>,
    flushed: Arc<Notify>,
}

impl VirtualCapture {
    fn sink(&self) -> crate::tui::virtual_terminal::VirtualOutputSink {
        let bytes = Arc::clone(&self.bytes);
        let flushed = Arc::clone(&self.flushed);
        crate::tui::virtual_terminal::VirtualOutputSink::from_callback(move |chunk| {
            bytes.lock().expect("lock").extend_from_slice(&chunk);
            flushed.notify_one();
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().expect("lock")).into_owned()
    }

    async fn wait_for(&self, needle: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = self.flushed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.text().contains(needle) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got: {:?}", self.text()));
    }
}

fn select_setting(state: &mut TuiState, item: SettingItem) {
    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
        settings.select_item(item);
    }
}

fn find_in_status(buffer: &Buffer, needle: &str) -> Position {
    let y = buffer.area.y + buffer.area.height - 1;
    let row: String = (buffer.area.x..buffer.area.right())
        .map(|x| buffer[(x, y)].symbol())
        .collect();
    let byte_index = row.find(needle).unwrap_or_else(|| {
        panic!(
            "missing {needle:?} in status row {row:?} (full buffer:\n{})",
            rendered_buffer_text(buffer)
        )
    });
    let x = u16::try_from(row[..byte_index].chars().count()).expect("col");
    Position::new(x, y)
}

async fn save_and_close(
    mut session: crate::tui::runtime::TuiRuntimeSession,
) -> crate::tui::session_list::TuiSessionMetadata {
    session.control.close().await.expect("close session");
    session
        .stream
        .wait_until_closed()
        .await
        .expect("wait session stream closed");
    session.save_on_exit().await.expect("save session");
    session.metadata.clone()
}

fn state_with(defaults: TuiSettingsDefaults, theme: TuiTheme) -> TuiState {
    let mut state = TuiState::new("/repo".into(), "gpt-5".to_owned(), Keymap::default(), theme);
    state.configure_preferences(TuiPreferences::default(), defaults);
    state
}

#[test]
fn ambient_risk_badge_reflects_elevated_postures_and_stays_absent_in_safe_mode() {
    let safe_defaults = TuiSettingsDefaults {
        sandbox: SandboxMode::Workspace,
        permission_mode: PermissionMode::Ask,
        ..TuiSettingsDefaults::default()
    };

    // 1. Safe sandboxed ask/auto/deny modes with 0 grants display no risk or perms badge.
    for safe_mode in [
        PermissionMode::Ask,
        PermissionMode::Auto,
        PermissionMode::Deny,
    ] {
        let mut safe = state_with(
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: safe_mode,
                ..TuiSettingsDefaults::default()
            },
            TuiTheme::default(),
        );
        let size = Size::new(100, 24);
        prepare_viewport(&mut safe, size);
        assert_eq!(status_actions(&safe), [StatusAction::Commands]);
        let rendered = render_to_text(&safe, size.width, size.height);
        assert!(!rendered.contains("SANDBOX OFF"), "{rendered}");
        assert!(!rendered.contains("AUTO-APPROVE"), "{rendered}");
        assert!(!rendered.contains("[perms:"), "{rendered}");
    }

    // 2. CLI flags: both, sandbox-off only, and always-approve only with 0 session grants.
    let cases = [
        (
            TuiFlagOverrides {
                sandbox: Some(SandboxMode::Off),
                permission_mode: Some(PermissionMode::AlwaysApprove),
                auto_fallback: None,
            },
            "[SANDBOX OFF · AUTO-APPROVE]",
        ),
        (
            TuiFlagOverrides {
                sandbox: Some(SandboxMode::Off),
                permission_mode: None,
                auto_fallback: None,
            },
            "[SANDBOX OFF]",
        ),
        (
            TuiFlagOverrides {
                sandbox: None,
                permission_mode: Some(PermissionMode::AlwaysApprove),
                auto_fallback: None,
            },
            "[AUTO-APPROVE]",
        ),
    ];

    for (flags, expected_badge) in cases {
        let mut state = state_with(
            safe_defaults.clone().with_explicit_cli_flags(flags),
            TuiTheme::default(),
        );
        let size = Size::new(100, 24);
        prepare_viewport(&mut state, size);
        assert_eq!(
            status_actions(&state),
            [StatusAction::Commands, StatusAction::Permissions]
        );
        let buf = render_to_buffer(&state, size.width, size.height);
        let pos = find_in_status(&buf, expected_badge);
        let cell_style = buf[(pos.x, pos.y)].style();
        assert_eq!(cell_style.fg, state.theme().color(SemanticColor::Risk));
        assert!(cell_style.add_modifier.contains(Modifier::BOLD));
        assert!(cell_style.add_modifier.contains(Modifier::REVERSED));

        // Clicking the ambient risk badge opens Settings -> Permissions.
        assert_eq!(
            handle_mouse_input(MouseInput::Down(pos), size, &mut state),
            ControllerEffect::RefreshPermissions
        );
        let _ = handle_mouse_input(MouseInput::Up(pos), size, &mut state);
        assert!(matches!(
            state.overlay(),
            Some(Overlay::Settings(settings))
                if settings.category() == SettingsCategory::Permissions
        ));
    }

    // 3. Config defaults and active posture sync with session grants.
    let mut cfg_state = state_with(
        TuiSettingsDefaults {
            sandbox: SandboxMode::Off,
            permission_mode: PermissionMode::AlwaysApprove,
            ..TuiSettingsDefaults::default()
        },
        TuiTheme::default(),
    );
    assert!(
        render_to_text(&cfg_state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"),
        "config-driven elevated posture should display ambient risk badge"
    );

    cfg_state.sync_active_permission_posture(SandboxMode::Off, PermissionMode::Ask);
    cfg_state.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![SessionPermissionGrant::new(
            SessionGrantId::from_u64(7),
            SessionPermissionGrantKind::Network,
        )],
        Vec::new(),
    ));
    assert!(render_to_text(&cfg_state, 100, 24).contains("[SANDBOX OFF +1]"));

    // Returning to safe posture falls back to restrained `[perms: net]` (not REVERSED).
    cfg_state.sync_active_permission_posture(SandboxMode::Workspace, PermissionMode::Ask);
    let buf = render_to_buffer(&cfg_state, 100, 24);
    let pos = find_in_status(&buf, "[perms: net]");
    let style = buf[(pos.x, pos.y)].style();
    assert_eq!(style.fg, cfg_state.theme().color(SemanticColor::Warning));
    assert!(!style.add_modifier.contains(Modifier::REVERSED));

    // 4. Terminal (ANSI-safe) and PaperLight themes keep high-contrast styling without RGB leakage.
    for preset in [ThemePreset::Terminal, ThemePreset::PaperLight] {
        let state = state_with(
            safe_defaults
                .clone()
                .with_explicit_cli_flags(TuiFlagOverrides {
                    sandbox: Some(SandboxMode::Off),
                    permission_mode: Some(PermissionMode::AlwaysApprove),
                    auto_fallback: None,
                }),
            TuiTheme::from_preset(preset),
        );
        let buf = render_to_buffer(&state, 100, 24);
        let pos = find_in_status(&buf, "[SANDBOX OFF · AUTO-APPROVE]");
        let style = buf[(pos.x, pos.y)].style();
        assert_eq!(style.fg, state.theme().color(SemanticColor::Risk));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::REVERSED));
        if preset == ThemePreset::Terminal {
            assert!(!matches!(style.fg, Some(Color::Rgb(..))));
            assert!(!matches!(style.bg, Some(Color::Rgb(..))));
        }
    }
}

#[test]
fn settings_choice_preview_and_cancel_do_not_mutate_ambient_risk_badge() {
    let mut state = state_with(
        TuiSettingsDefaults {
            sandbox: SandboxMode::Off,
            permission_mode: PermissionMode::AlwaysApprove,
            ..TuiSettingsDefaults::default()
        },
        TuiTheme::default(),
    );
    assert!(render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));

    // 1. Moving highlight in Sandbox choice list mutates preview preferences only; badge stays unchanged.
    state.open_settings_category(SettingsCategory::Permissions);
    select_setting(&mut state, SettingItem::PermissionSandbox);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert_eq!(
        state.preferences().permissions.sandbox,
        Some(SandboxMode::Workspace),
        "choice preview should update pending preference"
    );
    assert!(
        render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"),
        "unconfirmed Sandbox preview must not alter or hide the ambient risk badge"
    );

    // 2. Cancelling choice menu with Esc leaves badge unchanged.
    assert_eq!(
        handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state),
        ControllerEffect::None
    );
    assert_eq!(state.preferences().permissions.sandbox, None);
    assert!(render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));

    // 3. Moving highlight in PermissionMode choice list and cancelling also leaves badge unchanged.
    select_setting(&mut state, SettingItem::PermissionMode);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::None
    );
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    assert_eq!(
        state.preferences().permissions.permission_mode,
        Some(PermissionMode::Ask)
    );
    assert!(
        render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"),
        "unconfirmed Permission mode preview must not alter the ambient risk badge"
    );
    let _ = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert_eq!(state.preferences().permissions.permission_mode, None);
    assert!(render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));

    // 4. Confirming emits ApplyRuntimePreferences without prematurely changing the badge until synced.
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    let effect = handle_key_event(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        effect,
        ControllerEffect::ApplyRuntimePreferences(ref prefs)
            if prefs.permissions.permission_mode == Some(PermissionMode::Ask)
    ));
    assert!(
        render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"),
        "badge must wait for confirmed runtime apply before updating"
    );
}

#[tokio::test]
async fn ambient_risk_badge_tracks_live_runtime_across_config_reload_apply_and_reopen() {
    use crate::{
        testing::{ScriptedProvider, model_name},
        tui::{
            config::{
                TuiConfig, TuiProcessConfig, TuiProviderConfig, settings_defaults_from_tui_config,
            },
            runtime::start_tui_runtime_session_with_config,
            session_list::TuiSessionStore,
            session_picker::SessionPickerSelection,
        },
    };
    use std::sync::Arc;

    let workspace = tempfile::tempdir().expect("workspace");
    let state_dir = tempfile::tempdir().expect("state");
    let store = TuiSessionStore::new(state_dir.path().join("sessions"));

    let build_config = |process: TuiProcessConfig, permission_mode: PermissionMode| {
        TuiConfig::new(
            workspace.path(),
            state_dir.path(),
            TuiProviderConfig::from_provider(
                Arc::new(ScriptedProvider::new(Vec::new())),
                model_name(),
            ),
        )
        .with_process(process)
        .with_permission_mode(permission_mode)
    };

    // 1. Start session with SandboxMode::Off (Disabled process) + AlwaysApprove.
    let initial_cfg = build_config(TuiProcessConfig::disabled(), PermissionMode::AlwaysApprove);
    let initial_prefs = TuiPreferences::default();
    let mut session = start_tui_runtime_session_with_config(
        &initial_cfg,
        store.clone(),
        SessionPickerSelection::New,
        &initial_prefs,
    )
    .await
    .ok()
    .expect("start runtime session");
    let mut state = TuiState::new(
        workspace.path().to_path_buf(),
        session.model_label.clone(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        initial_prefs.clone(),
        settings_defaults_from_tui_config(&initial_cfg),
    );
    state.sync_active_permission_posture(
        session.active_sandbox_mode(),
        session.active_permission_mode(),
    );
    assert!(render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));

    // 2. Provider Manager config reload replacing settings_defaults with safe values
    //    must NOT hide the badge while runtime posture is still elevated.
    state.replace_settings_defaults(TuiSettingsDefaults {
        sandbox: SandboxMode::Workspace,
        permission_mode: PermissionMode::Ask,
        ..TuiSettingsDefaults::default()
    });
    assert_eq!(session.active_sandbox_mode(), SandboxMode::Off);
    assert_eq!(
        session.active_permission_mode(),
        PermissionMode::AlwaysApprove
    );
    assert!(
        render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"),
        "config reload must not fabricate a false-safe badge"
    );

    // 3. Failed runtime apply (requesting Workspace sandbox on Disabled process) keeps badge intact.
    let mut bad_prefs = initial_prefs.clone();
    bad_prefs.permissions.sandbox = Some(SandboxMode::Workspace);
    assert!(
        apply_preferences_and_sync_model(&mut session, &mut state, &bad_prefs)
            .await
            .is_err(),
        "Workspace sandbox on Disabled process must fail"
    );
    state.restore_preferences(session.last_applied_preferences().clone());
    assert_eq!(session.active_sandbox_mode(), SandboxMode::Off);
    assert_eq!(
        session.active_permission_mode(),
        PermissionMode::AlwaysApprove
    );
    assert!(render_to_text(&state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));

    // 4. Confirmed runtime apply switching PermissionMode -> Ask updates badge to `[SANDBOX OFF]`.
    let mut ask_prefs = initial_prefs.clone();
    ask_prefs.permissions.permission_mode = Some(PermissionMode::Ask);
    apply_preferences_and_sync_model(&mut session, &mut state, &ask_prefs)
        .await
        .expect("live permission mode update should succeed");
    assert_eq!(session.active_sandbox_mode(), SandboxMode::Off);
    assert_eq!(session.active_permission_mode(), PermissionMode::Ask);
    let after_ask = render_to_text(&state, 100, 24);
    assert!(after_ask.contains("[SANDBOX OFF]"), "{after_ask}");
    assert!(!after_ask.contains("AUTO-APPROVE"), "{after_ask}");

    // 5. Provider reload flipping settings_defaults to AlwaysApprove must NOT fabricate false risk.
    state.replace_settings_defaults(TuiSettingsDefaults {
        sandbox: SandboxMode::Off,
        permission_mode: PermissionMode::AlwaysApprove,
        ..TuiSettingsDefaults::default()
    });
    let after_risky_reload = render_to_text(&state, 100, 24);
    assert!(
        after_risky_reload.contains("[SANDBOX OFF]")
            && !after_risky_reload.contains("AUTO-APPROVE"),
        "config reload must not fabricate a false-risk badge: {after_risky_reload}"
    );

    // 6. Resuming a saved session hydrates badge from the resumed session's true active posture.
    let saved_meta = save_and_close(session).await;

    let reopened_cfg = build_config(
        TuiProcessConfig::local(SandboxMode::Off),
        PermissionMode::AlwaysApprove,
    );
    let reopened = start_tui_runtime_session_with_config(
        &reopened_cfg,
        store,
        SessionPickerSelection::Resume(saved_meta),
        &initial_prefs,
    )
    .await
    .ok()
    .expect("resume session");
    assert!(reopened.resumed);
    let mut reopened_state = TuiState::new(
        workspace.path().to_path_buf(),
        reopened.model_label.clone(),
        Keymap::default(),
        TuiTheme::default(),
    );
    reopened_state.configure_preferences(
        initial_prefs,
        TuiSettingsDefaults {
            sandbox: SandboxMode::Workspace,
            permission_mode: PermissionMode::Ask,
            ..TuiSettingsDefaults::default()
        },
    );
    reopened_state.sync_active_permission_posture(
        reopened.active_sandbox_mode(),
        reopened.active_permission_mode(),
    );
    assert!(render_to_text(&reopened_state, 100, 24).contains("[SANDBOX OFF · AUTO-APPROVE]"));
    let _ = save_and_close(reopened).await;
}

#[tokio::test]
async fn resumed_custom_host_runner_reports_sandbox_off_despite_persisted_workspace_preference() {
    use crate::{
        testing::{ScriptedProvider, model_name},
        tui::{
            LaunchMode,
            config::{
                TuiConfig, TuiProcessConfig, TuiProviderConfig, settings_defaults_from_tui_config,
            },
            preferences::TuiPreferencesStore,
            run_with_config,
            runtime::start_tui_runtime_session_with_config,
            session_list::TuiSessionStore,
            session_picker::SessionPickerSelection,
            terminal::TerminalSession,
            virtual_terminal::VirtualTerminalConfig,
        },
    };
    use merry::process::{
        ProcessActionIntent, ProcessExitStatus, ProcessRunner, ProcessRunnerContext,
        ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
    };

    struct CustomHostRunner;

    impl ProcessRunner for CustomHostRunner {
        fn run<'a>(
            &'a self,
            intent: ProcessActionIntent,
            _context: ProcessRunnerContext,
        ) -> ProcessRunnerFuture<'a> {
            Box::pin(async move {
                ProcessRunnerOutput::new(
                    &intent,
                    ProcessExitStatus::Exited(0),
                    String::new(),
                    false,
                    String::new(),
                    false,
                )
                .map_err(|error| ProcessRunnerError::infrastructure(error.to_string()))
            })
        }
    }

    let workspace = tempfile::tempdir().expect("workspace");
    let state_dir = tempfile::tempdir().expect("state");
    let store = TuiSessionStore::new(state_dir.path().join("sessions"));
    let prefs_store = TuiPreferencesStore::new(state_dir.path().join("tui-preferences.toml"));

    // 1. Persist `permissions.sandbox = Workspace` in the state directory.
    let mut persisted_prefs = TuiPreferences::default();
    persisted_prefs.permissions.sandbox = Some(SandboxMode::Workspace);
    prefs_store
        .save(&persisted_prefs)
        .await
        .expect("save persisted Workspace preference");
    let loaded_prefs = prefs_store.load().await.expect("load persisted prefs");
    assert_eq!(
        loaded_prefs.permissions.sandbox,
        Some(SandboxMode::Workspace)
    );

    // 2. Create and save an existing session in the store.
    let custom_cfg = || {
        TuiConfig::new(
            workspace.path(),
            state_dir.path(),
            TuiProviderConfig::from_provider(
                Arc::new(ScriptedProvider::new(Vec::new())),
                model_name(),
            ),
        )
        .with_process(TuiProcessConfig::from_runner(Arc::new(CustomHostRunner)))
        .with_permission_mode(PermissionMode::Ask)
    };
    let initial_cfg = custom_cfg();
    let seed = start_tui_runtime_session_with_config(
        &initial_cfg,
        store.clone(),
        SessionPickerSelection::New,
        &loaded_prefs,
    )
    .await
    .ok()
    .expect("start seed session");
    let saved_meta = save_and_close(seed).await;
    let saved_id = saved_meta.session_id.clone();

    // 3. Resume the saved session with `TuiProcessConfig::from_runner` (`accept_host()`):
    //    no local Workspace sandbox is enforced, so `active_sandbox_mode()` and badge report `SANDBOX OFF`.
    let resume_cfg = custom_cfg();
    let resumed = start_tui_runtime_session_with_config(
        &resume_cfg,
        store,
        SessionPickerSelection::Resume(saved_meta),
        &loaded_prefs,
    )
    .await
    .ok()
    .expect("resume saved session with custom host runner");
    assert!(resumed.resumed);
    assert_eq!(resumed.metadata.session_id, saved_id);
    assert_eq!(resumed.active_sandbox_mode(), SandboxMode::Off);
    assert_eq!(resumed.active_permission_mode(), PermissionMode::Ask);

    let mut state = TuiState::new(
        workspace.path().to_path_buf(),
        resumed.model_label.clone(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        loaded_prefs.clone(),
        settings_defaults_from_tui_config(&resume_cfg),
    );
    state.sync_active_permission_posture(
        resumed.active_sandbox_mode(),
        resumed.active_permission_mode(),
    );
    let rendered = render_to_text(&state, 100, 24);
    assert!(rendered.contains("[SANDBOX OFF]"), "{rendered}");
    assert!(!rendered.contains("AUTO-APPROVE"), "{rendered}");
    let _ = save_and_close(resumed).await;

    // 4. Resume the same saved session end-to-end through `run_with_config` + `LaunchMode::ResumeSession`
    //    on a virtual terminal and verify the live screen renders `[SANDBOX OFF]`.
    let vt_cfg = custom_cfg().with_launch_mode(LaunchMode::ResumeSession(saved_id));
    let capture = VirtualCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture.sink())
            .expect("enter virtual terminal");
    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, vt_cfg).await });
    capture
        .wait_for("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    capture.wait_for("[SANDBOX OFF]").await;
    let vt_text = capture.text();
    assert!(vt_text.contains("[commands]"), "{vt_text}");
    assert!(!vt_text.contains("AUTO-APPROVE"), "{vt_text}");

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");
}

#[tokio::test(start_paused = true)]
async fn clipboard_feedback_preserves_ambient_risk_badge_and_click_target() {
    let flags = TuiFlagOverrides {
        sandbox: Some(SandboxMode::Off),
        permission_mode: Some(PermissionMode::AlwaysApprove),
        auto_fallback: None,
    };

    for size in [Size::new(60, 20), Size::new(100, 24)] {
        let mut state = state_with(
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: PermissionMode::Ask,
                ..TuiSettingsDefaults::default()
            }
            .with_explicit_cli_flags(flags),
            TuiTheme::default(),
        );
        state.show_clipboard_feedback(
            "Copied a long assistant reply to the clipboard".to_owned(),
            false,
        );

        prepare_viewport(&mut state, size);
        let during_buf = render_to_buffer(&state, size.width, size.height);
        let _ = find_in_status(&during_buf, "Copied");
        let badge_pos = find_in_status(&during_buf, "[SANDBOX OFF · AUTO-APPROVE]");
        let style = during_buf[(badge_pos.x, badge_pos.y)].style();
        assert_eq!(style.fg, state.theme().color(SemanticColor::Risk));
        assert!(style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(
            handle_mouse_input(MouseInput::Down(badge_pos), size, &mut state),
            ControllerEffect::RefreshPermissions,
            "ambient risk badge must remain clickable during toast at {size:?}"
        );
        let _ = handle_mouse_input(MouseInput::Up(badge_pos), size, &mut state);
        assert!(matches!(
            state.overlay(),
            Some(Overlay::Settings(settings))
                if settings.category() == SettingsCategory::Permissions
        ));
        state.close_overlay();

        // Advance past the 4s feedback expiry and verify normal status + clickability remain intact.
        tokio::time::advance(Duration::from_secs(5)).await;
        state.expire_clipboard_feedback();
        assert!(state.clipboard_feedback().is_none());

        prepare_viewport(&mut state, size);
        let after_buf = render_to_buffer(&state, size.width, size.height);
        let _ = find_in_status(&after_buf, "[commands]");
        let after_pos = find_in_status(&after_buf, "[SANDBOX OFF · AUTO-APPROVE]");
        assert_eq!(
            handle_mouse_input(MouseInput::Down(after_pos), size, &mut state),
            ControllerEffect::RefreshPermissions,
            "ambient risk badge must remain clickable after toast expiry at {size:?}"
        );
    }

    // Safe mode still suppresses status chips during transient clipboard feedback.
    let mut safe = state_with(
        TuiSettingsDefaults {
            sandbox: SandboxMode::Workspace,
            permission_mode: PermissionMode::Ask,
            ..TuiSettingsDefaults::default()
        },
        TuiTheme::default(),
    );
    safe.show_clipboard_feedback("Copied".to_owned(), false);
    let size = Size::new(100, 24);
    prepare_viewport(&mut safe, size);
    let safe_buf = render_to_buffer(&safe, size.width, size.height);
    let status_row: String = (0..size.width)
        .map(|x| safe_buf[(x, size.height - 1)].symbol())
        .collect();
    assert!(status_row.contains("Copied"), "{status_row}");
    assert!(!status_row.contains("[commands]"), "{status_row}");
}

#[test]
fn ambient_risk_badge_renders_cleanly_and_stays_clickable_across_pty_sizes() {
    let flags = TuiFlagOverrides {
        sandbox: Some(SandboxMode::Off),
        permission_mode: Some(PermissionMode::AlwaysApprove),
        auto_fallback: None,
    };
    let sizes = [
        Size::new(60, 20),
        Size::new(80, 24),
        Size::new(120, 36),
        Size::new(200, 60),
    ];

    for size in sizes {
        // Idle screen: full badge and [commands] both fit cleanly without clipping left status.
        let mut state = state_with(
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: PermissionMode::Ask,
                ..TuiSettingsDefaults::default()
            }
            .with_explicit_cli_flags(flags),
            TuiTheme::default(),
        );
        prepare_viewport(&mut state, size);
        let idle_buf = render_to_buffer(&state, size.width, size.height);
        let _ = find_in_status(&idle_buf, "Merry");
        let _ = find_in_status(&idle_buf, "[commands]");
        let badge_pos = find_in_status(&idle_buf, "[SANDBOX OFF · AUTO-APPROVE]");
        assert_eq!(
            handle_mouse_input(MouseInput::Down(badge_pos), size, &mut state),
            ControllerEffect::RefreshPermissions,
            "risk badge click should hit Permissions at {size:?}"
        );
        let _ = handle_mouse_input(MouseInput::Up(badge_pos), size, &mut state);
        state.close_overlay();

        // Active run with Stop chip: stays visible & clickable without hardcoding stop label text.
        state.set_run_state(AgentRunState::RunningModel);
        prepare_viewport(&mut state, size);
        let status_rect = cockpit_rects(size, &state).status;
        let chips = status_chips(&state, status_rect, &status_actions(&state));
        let chip_actions: Vec<StatusAction> = chips.iter().map(|(a, _)| *a).collect();
        assert!(
            chip_actions.contains(&StatusAction::Stop),
            "Stop chip must stay visible at {size:?}: {chip_actions:?}"
        );
        assert!(
            chip_actions.contains(&StatusAction::Permissions),
            "AmbientRisk chip must stay visible at {size:?}: {chip_actions:?}"
        );
        let running_buf = render_to_buffer(&state, size.width, size.height);
        let stop_chip = format!("[{}]", status_action_label(&state, &StatusAction::Stop));
        let _ = find_in_status(&running_buf, &stop_chip);
        let expected_running_badge = if size.width <= 60 {
            "[SANDBOX OFF+AUTO]"
        } else {
            "[SANDBOX OFF · AUTO-APPROVE]"
        };
        let running_badge_pos = find_in_status(&running_buf, expected_running_badge);
        assert_eq!(
            handle_mouse_input(MouseInput::Down(running_badge_pos), size, &mut state),
            ControllerEffect::RefreshPermissions,
            "running risk badge click should hit Permissions at {size:?}"
        );
    }

    // Tight running width where [commands] must be evicted: AmbientRisk and Stop both survive & click.
    let tight = Size::new(53, 20);
    let mut state = state_with(
        TuiSettingsDefaults {
            sandbox: SandboxMode::Workspace,
            permission_mode: PermissionMode::Ask,
            ..TuiSettingsDefaults::default()
        }
        .with_explicit_cli_flags(flags),
        TuiTheme::default(),
    );
    state.set_run_state(AgentRunState::RunningModel);
    prepare_viewport(&mut state, tight);
    let tight_rect = cockpit_rects(tight, &state).status;
    let tight_chips = status_chips(&state, tight_rect, &status_actions(&state));
    let tight_actions: Vec<StatusAction> = tight_chips.iter().map(|(a, _)| *a).collect();
    assert_eq!(
        tight_actions,
        [StatusAction::Permissions, StatusAction::Stop]
    );
    let tight_buf = render_to_buffer(&state, tight.width, tight.height);
    let badge_pos = find_in_status(&tight_buf, "[SANDBOX OFF+AUTO]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(badge_pos), tight, &mut state),
        ControllerEffect::RefreshPermissions
    );
}

#[tokio::test]
async fn virtual_terminal_renders_ambient_risk_badge_on_live_startup() {
    use crate::{
        testing::{ScriptedProvider, model_name},
        tui::{
            config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
            run_with_config,
            terminal::TerminalSession,
            virtual_terminal::VirtualTerminalConfig,
        },
    };

    for (cols, rows) in [(60, 20), (80, 24)] {
        let workspace = tempfile::tempdir().expect("workspace");
        let state_dir = tempfile::tempdir().expect("state");
        let config = TuiConfig::new(
            workspace.path(),
            state_dir.path(),
            TuiProviderConfig::from_provider(
                Arc::new(ScriptedProvider::new(Vec::new())),
                model_name(),
            ),
        )
        .with_process(TuiProcessConfig::local(SandboxMode::Off))
        .with_permission_mode(PermissionMode::AlwaysApprove);

        let capture = VirtualCapture::default();
        let (mut terminal, handle) =
            TerminalSession::enter_virtual(VirtualTerminalConfig::new(cols, rows), capture.sink())
                .expect("enter virtual terminal");

        let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });
        capture
            .wait_for("\x1b]7501;state=idle:app=merry\x1b\\")
            .await;
        capture.wait_for("[SANDBOX OFF · AUTO-APPROVE]").await;
        assert!(
            capture.text().contains("[commands]"),
            "commands chip should remain intact at {cols}x{rows}"
        );

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(5), run_task)
            .await
            .expect("TUI shutdown must not hang")
            .expect("join")
            .expect("TUI clean exit");
    }
}
