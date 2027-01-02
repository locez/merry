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
