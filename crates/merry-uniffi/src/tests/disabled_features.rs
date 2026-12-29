//! Fail-closed verification tests when optional Cargo features are compiled out.

#[cfg(not(feature = "openai-compatible"))]
mod without_openai_compatible {
    use crate::{
        MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError, MerryRetryabilityKind,
        ProviderConfig,
    };

    #[test]
    fn chatgpt_plan_provider_fails_closed_when_openai_compatible_disabled() {
        let builder = MerryAgentBuilder::new("disabled-chatgpt".to_owned()).expect("builder");
        let err = builder
            .set_provider(ProviderConfig::ChatGptPlan {
                model: "gpt-5.4".to_owned(),
                base_url: None,
                context_window_tokens: None,
                service_tier: None,
                proxy_policy: None,
                files_api_enabled: None,
            })
            .expect_err("chatgpt plan should fail closed when openai-compatible is disabled");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                ref code,
                domain: MerryErrorDomainKind::Config,
                retryability: MerryRetryabilityKind::UserActionRequired,
                ..
            } if code == "feature.disabled"
        ));
    }
}

#[cfg(not(feature = "anthropic"))]
mod without_anthropic {
    use crate::{
        MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError, MerryRetryabilityKind,
        ProviderConfig,
    };

    #[test]
    fn anthropic_provider_fails_closed_when_feature_disabled() {
        let builder = MerryAgentBuilder::new("disabled-anthropic".to_owned()).expect("builder");
        let err = builder
            .set_provider(ProviderConfig::Anthropic {
                api_key: "sk-ant-test".to_owned(),
                model: "claude-sonnet-4-5".to_owned(),
                base_url: None,
                context_window_tokens: None,
                speed: None,
                proxy_policy: None,
                headers: None,
                extra_body_json: None,
                files_api_enabled: None,
            })
            .expect_err("anthropic should fail closed when disabled");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                ref code,
                domain: MerryErrorDomainKind::Config,
                retryability: MerryRetryabilityKind::UserActionRequired,
                ..
            } if code == "feature.disabled"
        ));
    }
}

#[cfg(not(feature = "gemini"))]
mod without_gemini {
    use crate::{
        MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError, MerryRetryabilityKind,
        ProviderConfig,
    };

    #[test]
    fn gemini_provider_fails_closed_when_feature_disabled() {
        let b = MerryAgentBuilder::new("disabled-gemini".into()).unwrap();
        let err = b
            .set_provider(ProviderConfig::Gemini {
                api_key: "AIza".into(),
                model: "gemini-2.5-pro".into(),
                base_url: None,
                thinking_budget: Some(1024),
                context_window_tokens: None,
                proxy_policy: None,
                headers: None,
                extra_body_json: None,
                files_api_enabled: Some(false),
            })
            .unwrap_err();
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic { ref code, domain: MerryErrorDomainKind::Config, retryability: MerryRetryabilityKind::UserActionRequired, .. }
                if code == "feature.disabled"
        ));
    }
}

#[cfg(not(feature = "mcp"))]
mod without_mcp {
    use crate::{
        McpServerConfigRecord, MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError,
        MerryRetryabilityKind,
    };

    #[test]
    fn mcp_servers_fail_closed_when_feature_disabled() {
        let builder = MerryAgentBuilder::new("disabled-mcp".to_owned()).expect("builder");
        let err = builder
            .set_mcp_servers(vec![McpServerConfigRecord {
                id: "docs".to_owned(),
                url: "https://example.com/mcp".to_owned(),
                headers: Vec::new(),
                tools: None,
                proxy_policy: None,
            }])
            .expect_err("mcp should fail closed when disabled");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                ref code,
                domain: MerryErrorDomainKind::Config,
                retryability: MerryRetryabilityKind::UserActionRequired,
                ..
            } if code == "feature.disabled"
        ));
    }
}

#[cfg(all(feature = "mcp", feature = "openai-compatible"))]
mod with_mcp {
    use crate::{
        McpServerConfigRecord, MerryAgentBuilder, MerryErrorDomainKind, MerryFfiError,
        ProviderConfig,
    };

    #[test]
    fn build_sync_rejects_mcp_servers_requiring_async_discovery() {
        let builder = MerryAgentBuilder::new("sync-mcp".to_owned()).expect("builder");
        builder
            .set_provider(ProviderConfig::OpenAiCompatible {
                api_key: "sk-test".to_owned(),
                model: "gpt-4.1-mini".to_owned(),
                base_url: None,
                protocol: None,
                context_window_tokens: None,
                service_tier: None,
                proxy_policy: None,
                headers: None,
                extra_body_json: None,
                files_api_enabled: None,
            })
            .expect("provider");
        builder
            .set_mcp_servers(vec![McpServerConfigRecord {
                id: "docs".to_owned(),
                url: "https://example.com/mcp".to_owned(),
                headers: Vec::new(),
                tools: None,
                proxy_policy: None,
            }])
            .expect("mcp servers accepted for async build");
        let err = builder
            .build_sync()
            .err()
            .expect("build_sync must reject non-empty mcp_servers");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                domain: MerryErrorDomainKind::Config,
                ref message,
                ..
            } if message.contains("build_sync")
        ));
    }
}

#[cfg(all(feature = "tui", not(feature = "sandbox")))]
mod without_sandbox {
    use crate::{
        MerryErrorDomainKind, MerryFfiError, MerryTuiSession, ProviderConfig, TuiAutoFallback,
        TuiLaunchMode, TuiOutputSink, TuiPermissionMode, TuiProcessMode, TuiSessionConfig,
        VirtualTerminalOptions,
    };
    use std::sync::Arc;
    use tempfile::TempDir;

    struct NoopSink;
    impl TuiOutputSink for NoopSink {
        fn on_output(&self, _bytes: Vec<u8>) {}
    }

    #[test]
    fn local_sandboxed_tui_fails_closed_when_sandbox_feature_disabled() {
        let temp = TempDir::new().expect("tempdir");
        let config = TuiSessionConfig {
            workspace_root: temp.path().to_string_lossy().into_owned(),
            state_dir: temp.path().join("state").to_string_lossy().into_owned(),
            memory_dir: None,
            disable_durable_memory: true,
            workspace_writable: true,
            provider: ProviderConfig::OpenAiCompatible {
                api_key: "sk-test".to_owned(),
                model: "gpt-4.1-mini".to_owned(),
                base_url: None,
                protocol: None,
                context_window_tokens: None,
                service_tier: None,
                proxy_policy: None,
                headers: None,
                extra_body_json: None,
                files_api_enabled: None,
            },
            provider_alias: None,
            generation: None,
            compaction_provider: None,
            approval_review_provider: None,
            mcp_servers: Vec::new(),
            theme_preset: None,
            launch_mode: TuiLaunchMode::New,
            permission_mode: TuiPermissionMode::Ask,
            auto_fallback: TuiAutoFallback::Ask,
            skip_workspace_trust: true,
            process_mode: TuiProcessMode::LocalSandboxed,
        };
        let terminal = VirtualTerminalOptions {
            cols: 80,
            rows: 24,
            color_support: None,
            mouse_capture: None,
            kitty_keyboard: None,
            emit_program_status: None,
            input_channel_capacity: None,
        };
        let err = MerryTuiSession::spawn(config, terminal, Arc::new(NoopSink), None, None)
            .err()
            .expect("LocalSandboxed must fail closed when sandbox feature is disabled");
        assert!(matches!(
            err,
            MerryFfiError::Diagnostic {
                ref code,
                domain: MerryErrorDomainKind::Config,
                ..
            } if code == "feature.disabled"
        ));
    }
}
