use crate::{
    coding::{AutoFallback, PermissionMode, SandboxMode},
    tui::{
        config::TuiFlagOverrides,
        controller::{ControllerEffect, handle_key_event},
        keymap::Keymap,
        overlay::{Overlay, SettingItem},
        preferences::{TuiPreferences, TuiSettingsDefaults},
        render::render_to_text,
        resolve_effective_auto_fallback, resolve_effective_permission_mode,
        resolve_effective_sandbox,
        settings_overlay::SettingsCategory,
        state::TuiState,
        theme::TuiTheme,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn select_setting(state: &mut TuiState, item: SettingItem) {
    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
        settings.select_item(item);
    }
}

#[test]
fn settings_permissions_toggles_respect_cli_flag_precedence_and_keep_config_only_fields_in_config_toml()
 {
    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-5".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults::default().with_explicit_cli_flags(TuiFlagOverrides {
            sandbox: Some(SandboxMode::Off),
            permission_mode: None,
            auto_fallback: None,
        }),
    );
    state.open_settings();

    // Explicit CLI flag displays [CLI flag] badge and wins over TUI override.
    assert!(
        state
            .setting_value(SettingItem::PermissionSandbox)
            .contains("[CLI flag]")
    );
    select_setting(&mut state, SettingItem::PermissionSandbox);
    let sandbox_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        sandbox_effect,
        ControllerEffect::ApplyRuntimePreferences(_)
    ));
    let rendered_sandbox = render_to_text(&state, 104, 28);
    assert!(!rendered_sandbox.contains("Next session ·"));
    assert_eq!(
        state.preferences().permissions.sandbox,
        Some(SandboxMode::Workspace)
    );
    assert_eq!(
        resolve_effective_sandbox(
            TuiFlagOverrides {
                sandbox: Some(SandboxMode::Off),
                permission_mode: None,
                auto_fallback: None,
            },
            state.preferences(),
            SandboxMode::Workspace,
        ),
        SandboxMode::Off
    );
    assert_eq!(
        resolve_effective_sandbox(
            TuiFlagOverrides::default(),
            state.preferences(),
            SandboxMode::Off,
        ),
        SandboxMode::Workspace
    );

    // Permission mode & auto fallback apply live and override config defaults when no CLI flag.
    select_setting(&mut state, SettingItem::PermissionMode);
    let mode_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        mode_effect,
        ControllerEffect::ApplyRuntimePreferences(_)
    ));
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert_eq!(
        resolve_effective_permission_mode(
            TuiFlagOverrides::default(),
            state.preferences(),
            PermissionMode::Auto,
        ),
        PermissionMode::Ask
    );

    select_setting(&mut state, SettingItem::PermissionAutoFallback);
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert_eq!(
        resolve_effective_auto_fallback(
            TuiFlagOverrides::default(),
            state.preferences(),
            AutoFallback::Ask,
        ),
        AutoFallback::Deny
    );

    // Host integrations & network apply live cleanly and reset with 'r'.
    for item in [
        SettingItem::PermissionNetwork,
        SettingItem::PermissionGpgAgent,
        SettingItem::PermissionDbus,
    ] {
        select_setting(&mut state, item);
        let effect = handle_key_event(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &mut state,
        );
        assert!(
            matches!(effect, ControllerEffect::ApplyRuntimePreferences(_)),
            "{item:?} should apply live via ApplyRuntimePreferences"
        );
        assert!(
            !render_to_text(&state, 104, 28).contains("Next session ·"),
            "{item:?} should not display a next-session notice"
        );
    }
    select_setting(&mut state, SettingItem::PermissionSshAgent);
    let ssh_effect = handle_key_event(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &mut state,
    );
    assert!(matches!(
        ssh_effect,
        ControllerEffect::ApplyRuntimePreferences(_)
    ));
    assert!(!render_to_text(&state, 104, 28).contains("Next session ·"));
    assert_eq!(
        state.preferences().permissions.ssh_agent,
        Some(merry::permissions::CapabilityPolicy::Deny)
    );
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
        &mut state,
    );
    assert_eq!(state.preferences().permissions.ssh_agent, None);

    // Permissions pane keeps only concise toggles and points list/table config to config.toml.
    if let Some(Overlay::Settings(settings)) = state.overlay_mut() {
        settings.select_category(SettingsCategory::Permissions);
    }
    let rendered = render_to_text(&state, 104, 24);
    assert!(rendered.contains("Sandbox"));
    assert!(rendered.contains("Session D-Bus"));
    assert!(rendered.contains("config.toml"));
    assert!(!rendered.contains("Read-only paths"));
    assert!(!rendered.contains("Review: allow rules"));
}

#[test]
fn permissions_slash_command_lists_active_and_saved_grants_supports_revocation_and_status_badge() {
    use crate::{
        tui::{
            controller::handle_mouse_input,
            render::{prepare_viewport, render_to_buffer},
            settings_permissions::SavedWorkspacePermissionItem,
            tests::rendered_buffer_text,
            text_interaction::MouseInput,
        },
        workspace_permissions::{WorkspaceExtraPath, WorkspacePathAccess, WorkspacePermissions},
    };
    use merry::permissions::{
        ActivePermissionGrants, CapabilityPolicy, HostIntegration, PathAccess,
        ReviewGuidanceDecision, ReviewGuidanceEntry, ReviewGuidanceId, SessionGrantId,
        SessionPermissionGrant, SessionPermissionGrantKind,
    };
    use ratatui::layout::{Position, Size};
    use std::path::PathBuf;

    fn find_text(buffer: &ratatui::buffer::Buffer, needle: &str) -> Position {
        let area = buffer.area;
        for y in area.y..area.y + area.height {
            let mut row = String::new();
            for x in area.x..area.x + area.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            if let Some(byte_index) = row.find(needle) {
                let x = u16::try_from(row[..byte_index].chars().count()).expect("col");
                return Position::new(x, y);
            }
        }
        panic!("missing {needle:?} in:\n{}", rendered_buffer_text(buffer));
    }

    fn type_line(state: &mut TuiState, text: &str) -> ControllerEffect {
        for ch in text.chars() {
            let _ = handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), state);
        }
        handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), state)
    }

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-5".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            sandbox: SandboxMode::Workspace,
            permission_mode: PermissionMode::Ask,
            ..TuiSettingsDefaults::default()
        },
    );
    let size = Size::new(112, 34);

    // 1. With no active grants, the restrained status-bar badge is absent.
    prepare_viewport(&mut state, size);
    let initial_text = rendered_buffer_text(&render_to_buffer(&state, size.width, size.height));
    assert!(!initial_text.contains("[perms:"), "{initial_text}");

    // 2. Populate active session grants, review notes, and saved workspace permissions.
    let net_id = SessionGrantId::from_u64(1);
    let ssh_id = SessionGrantId::from_u64(2);
    let path_id = SessionGrantId::from_u64(3);
    let note_id = ReviewGuidanceId::from_u64(10);
    state.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![
            SessionPermissionGrant::new(net_id, SessionPermissionGrantKind::Network),
            SessionPermissionGrant::new(
                ssh_id,
                SessionPermissionGrantKind::HostIntegration(HostIntegration::SshAgent),
            ),
            SessionPermissionGrant::new(
                path_id,
                SessionPermissionGrantKind::Path {
                    path: PathBuf::from("/opt/shared-docs"),
                    access: PathAccess::ReadOnly,
                },
            ),
        ],
        vec![ReviewGuidanceEntry::new(
            note_id,
            ReviewGuidanceDecision::Allow,
            "Allow docs.rs fetches for this session",
            "request_permissions",
            "curl https://docs.rs",
            r#"{"network":true}"#,
        )],
    ));
    state.sync_saved_workspace_permissions(WorkspacePermissions {
        extra_paths: vec![WorkspaceExtraPath {
            path: PathBuf::from("/opt/workspace-cache"),
            access: WorkspacePathAccess::Rw,
        }],
        network: Some(CapabilityPolicy::Allow),
        allowed_domains: vec!["docs.rs".to_owned()],
        review_notes: vec!["Cargo registry reads are safe".to_owned()],
    });

    // 3. Status bar shows restrained badge `[perms: net,ssh +1]`, clickable to jump to Permissions.
    prepare_viewport(&mut state, size);
    let buf = render_to_buffer(&state, size.width, size.height);
    let badge_pos = find_text(&buf, "[perms: net,ssh +1]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(badge_pos), size, &mut state),
        ControllerEffect::RefreshPermissions
    );
    let _ = handle_mouse_input(MouseInput::Up(badge_pos), size, &mut state);
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(settings))
            if settings.category() == SettingsCategory::Permissions
    ));

    // Close (Esc twice: Items -> Categories -> Close) and verify `/permissions` and `/perms`.
    let _ = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    let _ = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert!(state.overlay().is_none());
    assert_eq!(
        type_line(&mut state, "/permissions"),
        ControllerEffect::RefreshPermissions
    );
    assert!(matches!(
        state.overlay(),
        Some(Overlay::Settings(settings))
            if settings.category() == SettingsCategory::Permissions
    ));
    let _ = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    let _ = handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut state);
    assert_eq!(
        type_line(&mut state, "/perms"),
        ControllerEffect::RefreshPermissions
    );

    // 4. Move past the 7 static toggles into managed rows and verify Backspace/Delete revocation.
    for _ in 0..SettingsCategory::Permissions.items().len() {
        let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    }
    let rendered_active = render_to_text(&state, size.width, size.height);
    assert!(rendered_active.contains("ACTIVE SESSION GRANTS (3)"));
    assert!(rendered_active.contains("SESSION REVIEW NOTES (1)"));
    assert!(rendered_active.contains("[× Revoke]"));
    assert!(rendered_active.contains("[Del Revoke]"));

    // First managed entry is network grant -> Backspace revokes it.
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::RevokeSessionGrant(net_id)
    );

    // Advance to ClearAllSessionGrants (index 3 in managed items) -> Delete clears all.
    for _ in 0..3 {
        let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    }
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::ClearSessionGrants
    );

    // Advance to SessionReviewNote -> Delete revokes review guidance.
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::RevokeReviewGuidance(note_id)
    );

    // Advance to SavedWorkspace(Network) -> Delete removes saved network rule.
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    let rendered_saved = render_to_text(&state, size.width, size.height);
    assert!(rendered_saved.contains("SAVED WORKSPACE PERMISSIONS (4)"));
    assert!(rendered_saved.contains("[× Delete]"));
    assert!(rendered_saved.contains("[Del Delete]"));
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::DeleteSavedWorkspacePermission(SavedWorkspacePermissionItem::Network(
            CapabilityPolicy::Allow
        ))
    );

    // 5. Clicking footer `[Del Delete]` and inline `[× Delete]` both trigger deletion.
    let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    prepare_viewport(&mut state, size);
    let buf = render_to_buffer(&state, size.width, size.height);
    let footer_chip = find_text(&buf, "[Del Delete]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(footer_chip), size, &mut state),
        ControllerEffect::DeleteSavedWorkspacePermission(SavedWorkspacePermissionItem::ExtraPath {
            path: PathBuf::from("/opt/workspace-cache"),
            access: WorkspacePathAccess::Rw,
        })
    );
    let _ = handle_mouse_input(MouseInput::Up(footer_chip), size, &mut state);
    let inline_chip = find_text(&buf, "[× Delete]");
    assert_eq!(
        handle_mouse_input(MouseInput::Down(inline_chip), size, &mut state),
        ControllerEffect::DeleteSavedWorkspacePermission(SavedWorkspacePermissionItem::Network(
            CapabilityPolicy::Allow
        ))
    );
}

#[test]
fn session_domain_grants_render_in_permissions_workbench_and_status_badge() {
    use crate::tui::render::{prepare_viewport, render_to_buffer};
    use merry::permissions::{
        ActivePermissionGrants, SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
    };
    use ratatui::layout::Size;

    let mut state = TuiState::new(
        "/repo".into(),
        "gpt-5".to_owned(),
        Keymap::default(),
        TuiTheme::default(),
    );
    state.configure_preferences(
        TuiPreferences::default(),
        TuiSettingsDefaults {
            sandbox: SandboxMode::Workspace,
            permission_mode: PermissionMode::Ask,
            ..TuiSettingsDefaults::default()
        },
    );
    let size = Size::new(112, 34);
    let domain_id = SessionGrantId::from_u64(42);
    state.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![SessionPermissionGrant::new(
            domain_id,
            SessionPermissionGrantKind::NetworkDomain("docs.rs".to_owned()),
        )],
        Vec::new(),
    ));

    prepare_viewport(&mut state, size);
    let rendered = render_to_text(&state, size.width, size.height);
    assert!(rendered.contains("[perms: 1 domain]"), "{rendered}");

    // Open Permissions workbench and verify the domain grant row and revocation effect.
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        &mut state,
    );
    state.open_settings_category(SettingsCategory::Permissions);
    for _ in 0..SettingsCategory::Permissions.items().len() {
        let _ = handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut state);
    }
    let modal = render_to_text(&state, size.width, size.height);
    assert!(modal.contains("ACTIVE SESSION GRANTS (1)"), "{modal}");
    assert!(modal.contains("Domain: docs.rs"), "{modal}");
    assert_eq!(
        handle_key_event(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &mut state
        ),
        ControllerEffect::RevokeSessionGrant(domain_id)
    );
    let _ = render_to_buffer(&state, size.width, size.height);
}

#[test]
fn ambient_risk_badge_reflects_elevated_postures_and_stays_absent_in_safe_mode() {
    use crate::tui::{
        click_target::{StatusAction, status_actions},
        controller::handle_mouse_input,
        render::{prepare_viewport, render_to_buffer},
        tests::rendered_buffer_text,
        text_interaction::MouseInput,
        theme::{SemanticColor, ThemePreset},
    };
    use merry::permissions::{
        ActivePermissionGrants, SessionGrantId, SessionPermissionGrant, SessionPermissionGrantKind,
    };
    use ratatui::{
        buffer::Buffer,
        layout::{Position, Size},
        style::{Color, Modifier},
    };

    fn find_text(buffer: &Buffer, needle: &str) -> Position {
        let area = buffer.area;
        for y in area.y..area.y + area.height {
            let mut row = String::new();
            for x in area.x..area.x + area.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            if let Some(byte_index) = row.find(needle) {
                let x = u16::try_from(row[..byte_index].chars().count()).expect("col");
                return Position::new(x, y);
            }
        }
        panic!("missing {needle:?} in:\n{}", rendered_buffer_text(buffer));
    }

    fn state_with(defaults: TuiSettingsDefaults, theme: TuiTheme) -> TuiState {
        let mut state = TuiState::new("/repo".into(), "gpt-5".to_owned(), Keymap::default(), theme);
        state.configure_preferences(TuiPreferences::default(), defaults);
        state
    }

    let safe_defaults = TuiSettingsDefaults {
        sandbox: SandboxMode::Workspace,
        permission_mode: PermissionMode::Ask,
        ..TuiSettingsDefaults::default()
    };

    // 1. Safe sandboxed ask/auto modes with 0 grants display no risk or perms badge.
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
        let pos = find_text(&buf, expected_badge);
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

    // 3. Config defaults and live runtime Settings toggles update the badge immediately.
    let cfg_state = state_with(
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

    let mut live = state_with(safe_defaults.clone(), TuiTheme::default());
    assert!(!render_to_text(&live, 100, 24).contains("SANDBOX OFF"));
    live.open_settings_category(SettingsCategory::Permissions);
    select_setting(&mut live, SettingItem::PermissionSandbox);
    // Cycle Inherit -> Workspace -> Off.
    let _ = handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &mut live);
    let _ = handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &mut live);
    live.close_overlay();
    assert!(render_to_text(&live, 100, 24).contains("[SANDBOX OFF]"));

    // Add active session grant alongside sandbox-off posture.
    live.sync_active_permission_grants(ActivePermissionGrants::new(
        vec![SessionPermissionGrant::new(
            SessionGrantId::from_u64(7),
            SessionPermissionGrantKind::Network,
        )],
        Vec::new(),
    ));
    assert!(render_to_text(&live, 100, 24).contains("[SANDBOX OFF +1]"));

    // Reset sandbox back to Inherit (Workspace) -> falls back to restrained `[perms: net]` (not REVERSED).
    live.open_settings_category(SettingsCategory::Permissions);
    select_setting(&mut live, SettingItem::PermissionSandbox);
    let _ = handle_key_event(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
        &mut live,
    );
    live.close_overlay();
    let buf = render_to_buffer(&live, 100, 24);
    let pos = find_text(&buf, "[perms: net]");
    let style = buf[(pos.x, pos.y)].style();
    assert_eq!(style.fg, live.theme().color(SemanticColor::Warning));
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
        let pos = find_text(&buf, "[SANDBOX OFF · AUTO-APPROVE]");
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
fn ambient_risk_badge_renders_cleanly_and_stays_clickable_across_pty_sizes() {
    use crate::tui::{
        controller::handle_mouse_input,
        render::{prepare_viewport, render_to_buffer},
        tests::rendered_buffer_text,
        text_interaction::MouseInput,
    };
    use merry::events::AgentRunState;
    use ratatui::layout::{Position, Size};

    fn find_in_status(buffer: &ratatui::buffer::Buffer, needle: &str) -> Position {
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
        let mut state = TuiState::new(
            "/repo".into(),
            "gpt-5".to_owned(),
            Keymap::default(),
            TuiTheme::default(),
        );
        state.configure_preferences(
            TuiPreferences::default(),
            TuiSettingsDefaults {
                sandbox: SandboxMode::Workspace,
                permission_mode: PermissionMode::Ask,
                ..TuiSettingsDefaults::default()
            }
            .with_explicit_cli_flags(flags),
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

        // Active run with [stop]: compacts gracefully at 60x20 so risk badge stays visible & clickable.
        state.set_run_state(AgentRunState::RunningModel);
        prepare_viewport(&mut state, size);
        let running_buf = render_to_buffer(&state, size.width, size.height);
        let _ = find_in_status(&running_buf, "[commands]");
        let _ = find_in_status(&running_buf, "[stop]");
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
}

#[tokio::test]
async fn virtual_terminal_renders_ambient_risk_badge_on_live_startup() {
    use crate::{
        testing::{ScriptedProvider, model_name},
        tui::{
            config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
            run_with_config,
            terminal::TerminalSession,
            virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
        },
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    #[derive(Clone, Default)]
    struct Capture {
        bytes: Arc<Mutex<Vec<u8>>>,
        flushed: Arc<Notify>,
    }

    impl Capture {
        fn sink(&self) -> VirtualOutputSink {
            let bytes = Arc::clone(&self.bytes);
            let flushed = Arc::clone(&self.flushed);
            VirtualOutputSink::from_callback(move |chunk| {
                bytes.lock().expect("lock").extend_from_slice(&chunk);
                flushed.notify_one();
            })
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.bytes.lock().expect("lock")).into_owned()
        }

        async fn wait_for(&self, needle: &str) {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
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

        let capture = Capture::default();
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
        tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
            .await
            .expect("TUI shutdown must not hang")
            .expect("join")
            .expect("TUI clean exit");
    }
}
