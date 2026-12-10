//! The session reports the context window the runtime resolves, so the TUI
//! shows the same effective window a request receives.

use super::*;
use merry::providers::OpenAiProtocol;

#[tokio::test]
async fn session_context_window_follows_provider_metadata_then_preferences() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let sessions = tempfile::tempdir().expect("sessions tempdir");
    // `gpt-4.1-mini` is in the bundled catalog; a window declared by the
    // provider itself outranks it. The provider builder takes the validated
    // non-zero token type the preference resolver returns.
    let mut declared = TuiPreferences::default();
    declared.context_window_tokens = Some(32_000);
    let declared_window =
        crate::runtime_selection::context_window_tokens_with_preferences(Some(&declared))
            .expect("declared window is valid")
            .expect("declared window is set");
    let provider_cfg = TuiProviderConfig::openai_compatible(
        "sk-test",
        Some("https://example.invalid/v1"),
        OpenAiProtocol::Responses,
        "gpt-4.1-mini",
    )
    .expect("valid provider config")
    .with_context_window_tokens(declared_window);
    let config = crate::TuiConfig::new(workspace.path(), sessions.path(), provider_cfg)
        .with_process(crate::TuiProcessConfig::local(SandboxMode::Off))
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .with_skip_workspace_trust(false);
    let session_store = TuiSessionStore::new(sessions.path().join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .map_err(|_| "start failed")
    .expect("local TUI session starts");

    // 95% of the provider-declared window, not of the bundled catalog.
    assert_eq!(session.model_identity().context_window_tokens, Some(30_400));

    let mut override_preferences = TuiPreferences::default();
    override_preferences.context_window_tokens = Some(100_000);
    session
        .apply_preferences(&override_preferences)
        .await
        .expect("apply preferences");
    // An explicit preference outranks the provider-declared window.
    assert_eq!(session.model_identity().context_window_tokens, Some(95_000));

    session.control.close().await.expect("close session");
}
