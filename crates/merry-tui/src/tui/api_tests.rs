use super::{
    LaunchMode,
    config::{TuiConfig, TuiProcessConfig, TuiProviderConfig},
    preferences::{RoleModelOverride, TuiPreferences},
    run_with_config,
    runtime::{
        configured_primary_provider_with_preferences, start_tui_runtime_session_with_config,
    },
    session_list::TuiSessionStore,
    session_picker::SessionPickerSelection,
    terminal::TerminalSession,
    virtual_terminal::{VirtualOutputSink, VirtualTerminalConfig},
};
use crate::{
    coding::{AutoFallback, PermissionMode, RuntimeRoleProviderConfig, SandboxMode},
    config::TuiUiConfig,
    testing::{ScriptedProvider, model_name, process_tool_call, workspace_tool_call},
};
use merry::{
    process::{
        ProcessActionIntent, ProcessBackendOptions, ProcessExitStatus, ProcessRunner,
        ProcessRunnerContext, ProcessRunnerError, ProcessRunnerFuture, ProcessRunnerOutput,
    },
    providers::{
        FinishReason, GenerationConfig, ModelEvent, ModelOutput, ModelResponse, ModelRetryPolicy,
        OpenAiProtocol, ReasoningEffort,
    },
};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Clone, Default)]
pub(super) struct VirtualScreenCapture {
    bytes: Arc<Mutex<Vec<u8>>>,
    flushed: Arc<Notify>,
}

impl VirtualScreenCapture {
    pub(super) fn sink(&self) -> VirtualOutputSink {
        let bytes = Arc::clone(&self.bytes);
        let flushed = Arc::clone(&self.flushed);
        VirtualOutputSink::from_callback(move |chunk| {
            bytes
                .lock()
                .expect("capture lock")
                .extend_from_slice(&chunk);
            flushed.notify_one();
        })
    }

    pub(super) fn snapshot(&self) -> String {
        let guard = self.bytes.lock().expect("capture lock");
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn snapshot_from(&self, byte_offset: usize) -> String {
        let guard = self.bytes.lock().expect("capture lock");
        let slice = guard.get(byte_offset..).unwrap_or_default();
        String::from_utf8_lossy(slice).into_owned()
    }

    fn byte_len(&self) -> usize {
        self.bytes.lock().expect("capture lock").len()
    }

    pub(super) async fn wait_until_contains(&self, needle: &str) {
        self.wait_until_contains_after(0, needle).await;
    }

    async fn wait_until_contains_after(&self, byte_offset: usize, needle: &str) {
        let timeout = std::time::Duration::from_secs(10);
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.flushed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.snapshot_from(byte_offset).contains(needle) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for virtual terminal output after offset {byte_offset} to contain {needle:?}; got: {:?}",
                self.snapshot_from(byte_offset)
            )
        });
    }
}

#[derive(Clone, Default)]
struct CustomShellRunner {
    commands: Arc<Mutex<Vec<Vec<String>>>>,
    stdout: String,
}

impl CustomShellRunner {
    fn new(stdout: impl Into<String>) -> Self {
        Self {
            commands: Arc::new(Mutex::new(Vec::new())),
            stdout: stdout.into(),
        }
    }

    fn recorded_commands(&self) -> Vec<Vec<String>> {
        self.commands.lock().expect("commands lock").clone()
    }
}

impl ProcessRunner for CustomShellRunner {
    fn run<'a>(
        &'a self,
        intent: ProcessActionIntent,
        context: ProcessRunnerContext,
    ) -> ProcessRunnerFuture<'a> {
        let commands = Arc::clone(&self.commands);
        let stdout = self.stdout.clone();
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ProcessRunnerError::Cancelled);
            }
            commands
                .lock()
                .expect("commands lock")
                .push(intent.argv().to_vec());
            ProcessRunnerOutput::new(
                &intent,
                ProcessExitStatus::Exited(0),
                stdout,
                false,
                String::new(),
                false,
            )
            .map_err(|error| ProcessRunnerError::infrastructure(error.to_string()))
        })
    }
}

pub(super) fn final_text_step(text: &str) -> Vec<Result<ModelEvent, merry::providers::ModelError>> {
    vec![Ok(ModelEvent::Completed {
        response: ModelResponse::new(vec![ModelOutput::text(text)], FinishReason::Stop, None),
    })]
}

#[tokio::test]
async fn tui_api_runs_full_turn_with_custom_shell_runner_and_separate_memory_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    let memory_dir = temp.path().join("memory");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-proc-1",
            &["echo", "from-custom-shell"],
            None,
        )
        .expect("process tool call"))],
        final_text_step("custom-shell-turn-finished"),
    ]);
    let shell_runner = CustomShellRunner::new("custom-shell-output\n");

    let provider_cfg = TuiProviderConfig::from_provider(Arc::new(provider.clone()), model_name())
        .with_alias("rootshell")
        .expect("valid provider alias")
        .with_generation(
            GenerationConfig::default()
                .with_reasoning_effort(Some(ReasoningEffort::new("medium").expect("effort"))),
        )
        .with_retry_policy(ModelRetryPolicy::default());
    let config = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_memory_dir(&memory_dir)
        .with_workspace_writable(true)
        .with_mcp_servers(Vec::new())
        .with_ui(TuiUiConfig::default())
        .with_launch_mode(LaunchMode::New)
        .with_permission_mode(PermissionMode::AlwaysApprove)
        .with_auto_fallback(AutoFallback::Deny)
        .with_process(TuiProcessConfig::from_runner(Arc::new(
            shell_runner.clone(),
        )))
        .with_skip_workspace_trust(true);

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual terminal");

    let run_task = tokio::spawn(async move {
        let result = run_with_config(&mut terminal, config).await;
        drop(terminal);
        result
    });

    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    handle
        .send_input(b"run custom shell\r".to_vec())
        .expect("send prompt");
    capture
        .wait_until_contains("\x1b]7501;state=done:app=merry\x1b\\")
        .await;
    capture
        .wait_until_contains("custom-shell-turn-finished")
        .await;

    let recorded = shell_runner.recorded_commands();
    assert_eq!(recorded.len(), 1, "expected 1 custom shell call");
    assert!(
        recorded[0]
            .iter()
            .any(|arg| arg.contains("from-custom-shell")),
        "expected custom shell runner to receive command, got {recorded:?}"
    );
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2, "expected tool-call turn + final turn");
    let continuation_json = serde_json::to_string(&requests[1]).expect("serialize request");
    assert!(
        continuation_json.contains("custom-shell-output"),
        "expected custom shell output in continuation"
    );

    // State and durable memory stay isolated in their configured directories.
    assert!(state_dir.join("sessions").is_dir());
    assert!(state_dir.join("input-history").is_dir());
    assert!(!state_dir.join("memory").exists());
    assert!(memory_dir.join("global").is_dir());

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("TUI task join")
        .expect("TUI clean exit");

    let output = capture.snapshot();
    assert!(output.contains("\x1b]7501;state=working:app=merry\x1b\\"));
    assert!(output.contains("\x1b]7501;state=clear\x1b\\"));
    assert!(output.contains("\x1b[?1049l"));
}

#[tokio::test]
async fn tui_api_with_local_process_config_executes_real_local_command() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-local-1",
            &["echo", "from-local-process-backend"],
            None,
        )
        .expect("process tool call"))],
        final_text_step("local-process-turn-finished"),
    ]);

    let config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider.clone()), model_name()),
    )
    .with_process(TuiProcessConfig::local_with_options(
        SandboxMode::Off,
        ProcessBackendOptions::new().with_network_requests_allowed(false),
    ))
    .with_permission_mode(PermissionMode::AlwaysApprove);

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual");

    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });

    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    handle.send_input(b"run local\r".to_vec()).expect("input");
    capture
        .wait_until_contains("local-process-turn-finished")
        .await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    let continuation_json = serde_json::to_string(&requests[1]).expect("serialize req");
    assert!(
        continuation_json.contains("from-local-process-backend"),
        "expected local LiveProcessBackend command output in continuation, got {continuation_json}"
    );

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");
}

#[tokio::test]
async fn tui_api_default_disabled_process_fails_shell_cleanly_while_read_file_works() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");
    std::fs::write(workspace_root.join("note.txt"), "hello-from-in-process-fs")
        .expect("write note");

    let provider = ScriptedProvider::new(vec![
        vec![Ok(workspace_tool_call(
            "call-read-1",
            "read_file",
            [("path", serde_json::json!("note.txt"))],
        )
        .expect("read_file call"))],
        vec![Ok(process_tool_call(
            "call-proc-disabled",
            &["echo", "blocked"],
            None,
        )
        .expect("process call"))],
        final_text_step("read-ok-shell-disabled"),
    ]);

    let config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider.clone()), model_name()),
    )
    .with_permission_mode(PermissionMode::AlwaysApprove);

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual");

    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });

    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    handle.send_input(b"check tools\r".to_vec()).expect("input");
    capture.wait_until_contains("read-ok-shell-disabled").await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 3);
    let after_read = serde_json::to_string(&requests[1]).expect("serialize req 1");
    assert!(
        after_read.contains("hello-from-in-process-fs"),
        "in-process read_file must succeed without a process backend"
    );
    let after_proc = serde_json::to_string(&requests[2]).expect("serialize req 2");
    assert!(
        after_proc.contains("shell process execution is disabled"),
        "disabled process config must surface a clear error to the model, got {after_proc}"
    );

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");
}

#[tokio::test]
async fn tui_api_validates_provider_aliases_ui_config_and_disables_durable_memory() {
    let openai = TuiProviderConfig::openai_compatible(
        "sk-test-in-memory",
        Some("https://api.example.com/v1"),
        OpenAiProtocol::Responses,
        "gpt-5",
    )
    .expect("valid openai provider")
    .with_proxy_policy(merry::HttpProxyPolicy::Disabled)
    .with_alias("my-openai")
    .expect("valid alias");
    assert_eq!(openai.alias(), "my-openai");
    assert_eq!(
        openai
            .primary_provider()
            .expect("openai provider")
            .name()
            .as_str(),
        "my-openai"
    );
    assert!(
        TuiProviderConfig::openai_compatible("", None, OpenAiProtocol::ChatCompletions, "gpt-5")
            .is_err()
    );
    assert!(openai.clone().with_alias("Invalid Alias!").is_err());
    assert!(openai.with_alias("   ").is_err());

    let anthropic = TuiProviderConfig::anthropic(
        "sk-ant-in-memory",
        Some("https://api.anthropic.com"),
        "claude-sonnet-4-5",
    )
    .expect("valid anthropic provider")
    .with_proxy_policy(
        merry::HttpProxyPolicy::explicit("socks5h://127.0.0.1:1080").expect("valid socks5h proxy"),
    )
    .with_alias("my-claude")
    .expect("valid alias");
    assert_eq!(anthropic.alias(), "my-claude");
    assert_eq!(
        anthropic
            .primary_provider()
            .expect("anthropic provider")
            .name()
            .as_str(),
        "my-claude"
    );
    assert!(TuiProviderConfig::anthropic("", None, "claude-sonnet-4-5").is_err());

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    // Invalid TuiUiConfig must be rejected at run_with_config entry.
    let invalid_ui = TuiUiConfig {
        mouse_scroll_lines: 0,
        ..TuiUiConfig::default()
    };
    let invalid_config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(ScriptedProvider::new(Vec::new())), model_name()),
    )
    .with_ui(invalid_ui);
    let capture_invalid = VirtualScreenCapture::default();
    let (mut invalid_terminal, _invalid_handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(80, 24), capture_invalid.sink())
            .expect("enter virtual");
    assert!(
        run_with_config(&mut invalid_terminal, invalid_config)
            .await
            .is_err(),
        "invalid TuiUiConfig must fail validation"
    );

    // Valid config with durable memory disabled + host-managed /providers notice.
    let provider = ScriptedProvider::new(Vec::new());
    let config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider), model_name()),
    )
    .without_durable_memory();

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual");
    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });

    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    assert!(
        !state_dir.join("memory").exists(),
        "without_durable_memory must not create a memory directory"
    );
    handle
        .send_input(b"/providers\r".to_vec())
        .expect("send /providers");
    capture
        .wait_until_contains("Providers are managed by the host")
        .await;

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");
}

#[tokio::test]
async fn tui_api_with_local_workspace_sandbox_honors_platform_probe() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = ScriptedProvider::new(vec![
        vec![Ok(process_tool_call(
            "call-sandbox-1",
            &["echo", "inside-workspace-sandbox"],
            None,
        )
        .expect("process tool call"))],
        final_text_step("sandbox-turn-finished"),
    ]);

    let config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider.clone()), model_name()),
    )
    .with_process(TuiProcessConfig::local(SandboxMode::Workspace))
    .with_permission_mode(PermissionMode::AlwaysApprove);

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual");

    if merry::process::probe_workspace_sandbox().is_err() {
        let result = run_with_config(&mut terminal, config).await;
        assert!(
            result.is_err(),
            "Workspace sandbox mode must fail closed when platform sandbox is unavailable"
        );
        return;
    }

    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });
    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    handle
        .send_input(b"run sandboxed\r".to_vec())
        .expect("input");
    capture.wait_until_contains("sandbox-turn-finished").await;

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    let continuation_json = serde_json::to_string(&requests[1]).expect("serialize req");
    assert!(
        continuation_json.contains("inside-workspace-sandbox"),
        "expected sandboxed command output in continuation, got {continuation_json}"
    );

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");
}

#[test]
fn tui_api_configured_provider_applies_live_tier_overrides_for_openai_chatgpt_and_anthropic() {
    use crate::config::ConfiguredProviderKind as K;
    use merry::providers::{
        BearerTokenFuture, BearerTokenProvider, BearerTokenRefresh, OpenAiProtocol as P,
    };
    struct Dummy;
    impl BearerTokenProvider for Dummy {
        fn bearer_token<'a>(&'a self, _: BearerTokenRefresh) -> BearerTokenFuture<'a> {
            Box::pin(async { Ok("tok".into()) })
        }
    }
    let eff = |c: &TuiProviderConfig, p: &TuiPreferences| {
        let base = c.primary_provider().unwrap();
        configured_primary_provider_with_preferences(c, &base, p).map(|m| m.active_tier())
    };
    let mut prefs = TuiPreferences::default();
    for (a, k, pr, t) in [
        ("c", K::Anthropic, None, "fast"),
        ("chat", K::OpenAiCompatible, Some(P::Responses), "ultrafast"),
        ("resp", K::OpenAiCompatible, Some(P::Responses), "ultrafast"),
        ("cg", K::ChatGptPlan, None, "ultrafast"),
    ] {
        prefs.set_tier_for_provider(a, k, pr, Some(t)).unwrap();
    }
    let ant = TuiProviderConfig::anthropic("sk", None, "claude-sonnet-4-5")
        .unwrap()
        .with_alias("c")
        .unwrap()
        .with_tier(Some("standard"))
        .unwrap();
    assert_eq!(eff(&ant, &prefs).unwrap(), Some("fast"));
    assert_eq!(
        eff(&ant, &TuiPreferences::default()).unwrap(),
        Some("standard")
    );

    let oai = |p, a| {
        TuiProviderConfig::openai_compatible("sk", None, p, "gpt-5")
            .unwrap()
            .with_alias(a)
            .unwrap()
    };
    let chat = oai(P::ChatCompletions, "chat");
    assert_eq!(eff(&chat, &prefs).unwrap(), None);
    prefs
        .set_tier_for_provider(
            "chat",
            K::OpenAiCompatible,
            Some(P::ChatCompletions),
            Some("fast"),
        )
        .unwrap();
    assert_eq!(eff(&chat, &prefs).unwrap(), Some("fast"));
    assert_eq!(
        eff(&oai(P::Responses, "resp"), &prefs).unwrap(),
        Some("ultrafast")
    );
    let cg = TuiProviderConfig::chatgpt_plan(Arc::new(Dummy), "gpt-5.4")
        .unwrap()
        .with_alias("cg")
        .unwrap();
    assert_eq!(eff(&cg, &prefs).unwrap(), Some("ultrafast"));
}

async fn start_disabled_session(
    cfg: &TuiConfig,
    state_dir: &std::path::Path,
) -> super::runtime::TuiRuntimeSession {
    let store = TuiSessionStore::new(state_dir.join("sessions"));
    match start_tui_runtime_session_with_config(
        cfg,
        store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    {
        Ok(session) => session,
        Err(_) => panic!("disabled session starts"),
    }
}

#[tokio::test]
async fn tui_api_apply_provider_tier_rolls_back_on_failure_and_applies_live_on_success() {
    use crate::config::ConfiguredProviderKind as K;
    use crate::tui::{
        config::settings_defaults_from_tui_config, controller::apply_provider_tier_effect as apply,
        keymap::Keymap, preferences::TuiPreferencesStore, state::*, theme::TuiTheme,
    };
    let tmp = tempfile::tempdir().unwrap();
    let (ws, sd) = (tmp.path().join("ws"), tmp.path().join("st"));
    std::fs::create_dir_all(&ws).unwrap();

    // 1. Async session.apply_preferences failure (with_tier -> Err) rolls back memory & disk.
    struct FailingTier(ScriptedProvider);
    impl merry::providers::ModelProvider for FailingTier {
        fn name(&self) -> &merry::events::ProviderName {
            self.0.name()
        }
        fn capabilities(&self) -> &merry::providers::ModelCapabilities {
            self.0.capabilities()
        }
        fn tier_spec(&self) -> Option<merry::providers::ProviderTierSpec> {
            Some(OpenAiProtocol::Responses.tier_spec())
        }
        fn stream_model<'a>(
            &'a self,
            r: merry::providers::ModelRequest,
            c: merry::providers::ModelStreamContext,
        ) -> merry::providers::ModelProviderFuture<
            'a,
            Result<merry::providers::ModelEventStream, merry::providers::ModelError>,
        > {
            self.0.stream_model(r, c)
        }
    }
    let sp = TuiProviderConfig::from_provider(
        Arc::new(FailingTier(ScriptedProvider::new(vec![]))),
        model_name(),
    )
    .with_alias("custom")
    .unwrap();
    let scfg = TuiConfig::new(&ws, &sd, sp).with_process(TuiProcessConfig::disabled());
    let mut ssess = start_disabled_session(&scfg, &sd).await;
    let prefs_path = sd.join("tui-preferences.toml");
    let store = TuiPreferencesStore::new(prefs_path.clone());
    let mut sst = TuiState::new(
        ws.clone(),
        ssess.model_label.clone(),
        Keymap::default(),
        TuiTheme::default(),
    );
    sst.configure_preferences(Default::default(), settings_defaults_from_tui_config(&scfg));
    let resp = OpenAiProtocol::Responses.tier_spec();
    // A failed apply still mirrors the session's model: the runtime may already
    // have switched models by the time the failure surfaces.
    sst.set_model(SessionModel {
        label: "stale-model".to_owned(),
        reasoning_effort_label: None,
        context_window_tokens: None,
    });
    apply(&mut sst, &mut ssess, &store, "custom", Some("fast"), resp)
        .await
        .unwrap();
    assert_eq!(sst.model_display_label(), ssess.model_label);
    assert_eq!(
        sst.context_window_tokens(),
        ssess.model_identity().context_window_tokens
    );
    assert_eq!(
        sst.preferences()
            .tier_for_provider("custom", K::OpenAiCompatible, None),
        None
    );
    assert!(!prefs_path.exists());
    assert!(
        matches!(sst.timeline().last(), Some(TimelineItem::Muted { title, .. }) if title == "Service tier not applied")
    );

    // 2. Live apply & clear succeed and persist on a tier-capable provider.
    let url = Some("https://example.invalid/v1");
    let p =
        TuiProviderConfig::openai_compatible("sk-t", url, OpenAiProtocol::ChatCompletions, "gpt-5")
            .unwrap()
            .with_alias("chat")
            .unwrap();
    let cfg = TuiConfig::new(&ws, &sd, p).with_process(TuiProcessConfig::disabled());
    let mut sess = start_disabled_session(&cfg, &sd).await;
    let mut st = TuiState::new(
        ws,
        sess.model_label.clone(),
        Keymap::default(),
        TuiTheme::default(),
    );
    st.configure_preferences(Default::default(), settings_defaults_from_tui_config(&cfg));
    let chat = OpenAiProtocol::ChatCompletions.tier_spec();
    apply(&mut st, &mut sess, &store, "chat", Some("fast"), chat)
        .await
        .unwrap();
    assert_eq!(st.active_tier(), Some("fast"));
    assert!(
        std::fs::read_to_string(&prefs_path)
            .unwrap()
            .contains("service_tier = \"fast\"")
    );
    assert!(
        matches!(st.timeline().last(), Some(TimelineItem::LocalCommand { title, body }) if title == "Service tier" && body.contains("fast"))
    );

    apply(&mut st, &mut sess, &store, "chat", None, chat)
        .await
        .unwrap();
    assert_eq!(st.active_tier(), None);
}

#[tokio::test]
async fn tui_api_live_preferences_update_roles_and_enforce_process_backend_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = ScriptedProvider::new(vec![final_text_step("updated-effort-ok")]);
    let role_provider = ScriptedProvider::new(Vec::new());
    let provider_cfg = TuiProviderConfig::from_provider(Arc::new(provider.clone()), model_name())
        .with_alias("custom")
        .expect("alias")
        .with_context_compaction(
            RuntimeRoleProviderConfig::new(
                merry::RuntimeModelRole::ContextCompaction,
                Arc::new(role_provider.clone()),
                model_name(),
            )
            .expect("compaction role"),
        )
        .with_approval_review(
            RuntimeRoleProviderConfig::new(
                merry::RuntimeModelRole::ApprovalReview,
                Arc::new(role_provider),
                model_name(),
            )
            .expect("approval role"),
        );

    // 1. Non-local (Disabled) process config: rejects sandbox/network toggles,
    //    while applying reasoning effort and role reasoning updates live.
    let disabled_cfg = TuiConfig::new(&workspace_root, &state_dir, provider_cfg.clone())
        .with_permission_mode(PermissionMode::AlwaysApprove);
    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    let mut session = start_disabled_session(&disabled_cfg, &state_dir).await;

    let mut bad_sandbox = TuiPreferences::default();
    bad_sandbox.permissions.sandbox = Some(SandboxMode::Workspace);
    assert!(
        session.apply_preferences(&bad_sandbox).await.is_err(),
        "non-local process config must reject enabling local workspace sandbox"
    );

    let mut bad_network = TuiPreferences::default();
    bad_network.permissions.network = Some(merry::permissions::CapabilityPolicy::Deny);
    assert!(
        session.apply_preferences(&bad_network).await.is_err(),
        "non-local process config must reject local sandbox network toggle"
    );

    let mut updated = TuiPreferences::default();
    updated
        .set_reasoning_effort_for_model(
            "custom",
            model_name().as_str(),
            Some(ReasoningEffort::new("high").expect("high")),
        )
        .expect("set primary effort");
    updated.context_compaction_model = Some(RoleModelOverride {
        provider: Some("custom".to_owned()),
        model: Some(model_name().as_str().to_owned()),
        reasoning_effort: Some(ReasoningEffort::new("low").expect("low")),
    });
    updated.approval_review_model = Some(RoleModelOverride {
        provider: Some("custom".to_owned()),
        model: Some(model_name().as_str().to_owned()),
        reasoning_effort: Some(ReasoningEffort::new("minimal").expect("minimal")),
    });
    session
        .apply_preferences(&updated)
        .await
        .expect("reasoning + role updates must succeed");
    assert_eq!(session.reasoning_effort_label.as_deref(), Some("high"));

    session
        .submit_message(
            merry::events::UserMessageInput::text_only("hi").expect("text message"),
            "hi",
        )
        .await
        .expect("submit message");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = session.stream.next_event().await.expect("stream") {
            if matches!(event, merry::RuntimeEvent::StepCompleted { .. }) {
                break;
            }
        }
    })
    .await
    .expect("turn completes");
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .generation()
            .reasoning_effort()
            .map(ReasoningEffort::as_str),
        Some("high"),
        "live reasoning_effort update must reach subsequent model requests"
    );

    session.stream.request_cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.stream.wait_until_closed(),
    )
    .await
    .expect("close must not hang")
    .expect("clean close");

    // 2. Local process config: accepts live network preference toggles cleanly.
    let local_cfg = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_process(TuiProcessConfig::local(SandboxMode::Off))
        .with_permission_mode(PermissionMode::AlwaysApprove);
    let mut local_session = start_tui_runtime_session_with_config(
        &local_cfg,
        session_store,
        SessionPickerSelection::New,
        &TuiPreferences::default(),
    )
    .await
    .map_err(|_| "start failed")
    .expect("local session starts");

    let mut toggle_network = TuiPreferences::default();
    toggle_network.permissions.network = Some(merry::permissions::CapabilityPolicy::Deny);
    local_session
        .apply_preferences(&toggle_network)
        .await
        .expect("Local process config must support toggling network preference");
    toggle_network.permissions.network = None;
    local_session
        .apply_preferences(&toggle_network)
        .await
        .expect("Local process config must support resetting network preference");

    local_session.stream.request_cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        local_session.stream.wait_until_closed(),
    )
    .await
    .expect("close must not hang")
    .expect("clean close");
}

#[tokio::test]
async fn host_managed_custom_provider_supports_manual_model_selection_without_catalog() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = ScriptedProvider::new(Vec::new());
    let config = TuiConfig::new(
        &workspace_root,
        &state_dir,
        TuiProviderConfig::from_provider(Arc::new(provider), model_name()),
    )
    .with_skip_workspace_trust(true)
    .without_durable_memory();

    let capture = VirtualScreenCapture::default();
    let (mut terminal, handle) =
        TerminalSession::enter_virtual(VirtualTerminalConfig::new(100, 30), capture.sink())
            .expect("enter virtual");
    let run_task = tokio::spawn(async move { run_with_config(&mut terminal, config).await });

    capture
        .wait_until_contains("\x1b]7501;state=idle:app=merry\x1b\\")
        .await;
    handle
        .send_input(b"/model\r".to_vec())
        .expect("send /model");
    capture
        .wait_until_contains("Search models or type custom ID")
        .await;
    assert!(
        !capture
            .snapshot()
            .contains("Refreshing models from provider API"),
        "custom provider without ModelCatalogProvider must not stall on loading"
    );
    let before_confirm = capture.byte_len();
    handle
        .send_input(b"custom-manual-model\r".to_vec())
        .expect("enter manual model");
    capture
        .wait_until_contains_after(before_confirm, "custom-manual-model")
        .await;

    handle.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(5), run_task)
        .await
        .expect("TUI shutdown must not hang")
        .expect("join")
        .expect("TUI clean exit");

    let persisted = std::fs::read_to_string(state_dir.join("tui-preferences.toml"))
        .expect("preferences file should persist manual model");
    assert!(persisted.contains("custom-manual-model"));
}

#[tokio::test]
async fn configured_session_falls_back_on_invalid_persisted_model_and_applies_role_overrides() {
    use crate::tui::{
        preferences::{RoleModelOverride, TuiPreferences},
        session_list::TuiSessionStore,
        session_picker::SessionPickerSelection,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace_root = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(&workspace_root).expect("workspace dir");

    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider_cfg = TuiProviderConfig::from_provider(provider, model_name());
    let config = TuiConfig::new(&workspace_root, &state_dir, provider_cfg)
        .with_process(TuiProcessConfig::disabled());

    // Corrupt persisted primary and role models must warn and fall back rather than bricking startup.
    let corrupt_prefs: TuiPreferences = serde_json::from_value(serde_json::json!({
        "provider_states": { "primary": { "model": "   " } },
        "context_compaction_model": { "provider": "primary", "model": "   " }
    }))
    .expect("corrupt preferences");
    let session_store = TuiSessionStore::new(state_dir.join("sessions"));
    let mut session = start_tui_runtime_session_with_config(
        &config,
        session_store,
        SessionPickerSelection::New,
        &corrupt_prefs,
    )
    .await
    .map_err(|_| "start failed")
    .expect("corrupt persisted model must fall back to configured primary model");
    assert_eq!(session.model_label, model_name().as_str());

    // Valid primary and role model overrides apply live.
    let mut valid_prefs = TuiPreferences::default();
    valid_prefs
        .set_model_for_provider("primary", Some("gpt-live-override"))
        .expect("valid primary model");
    valid_prefs.context_compaction_model = Some(RoleModelOverride {
        provider: Some("primary".to_owned()),
        model: Some("gpt-compact-role".to_owned()),
        reasoning_effort: None,
    });
    valid_prefs.approval_review_model = Some(RoleModelOverride {
        provider: Some("primary".to_owned()),
        model: Some("gpt-review-role".to_owned()),
        reasoning_effort: None,
    });
    session
        .apply_preferences(&valid_prefs)
        .await
        .expect("valid primary and role overrides must apply cleanly");
    assert_eq!(session.model_label, "gpt-live-override");

    session.stream.request_cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        session.stream.wait_until_closed(),
    )
    .await
    .expect("close must not hang")
    .expect("clean close");
}
