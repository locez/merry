//! Typed UniFFI configuration records and validated converters to `merry` types.

use crate::error::{self, MerryFfiError};
use merry::{
    BearerTokenProvider, CompactionConfig, EphemeralContextScope, EphemeralTurnContext,
    GenerationConfig, HistoryRetention, HookPoint, HookSubscriptions, HttpProxyPolicy, PromptBlock,
    PromptProfile, ToolHookFilter,
    binding::{
        config::{
            self as binding_config, BindingWorkspaceProfileError, CompactionConfigInput,
            CompactionPromptInput, WorkspaceProfileInput,
        },
        wire,
    },
    profiles::CodingAgentProfile,
    providers::{ConfiguredModelProvider, ProviderExtraBody, ProviderHeaders},
};
use std::{collections::HashMap, sync::Arc};

/// Wire protocol for OpenAI-compatible providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OpenAiProtocolKind {
    /// OpenAI Responses API (`/v1/responses`).
    Responses,
    /// OpenAI Chat Completions API (`/v1/chat/completions`).
    ChatCompletions,
}

impl OpenAiProtocolKind {
    pub(crate) const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::ChatCompletions => "chat_completions",
        }
    }

    #[cfg(feature = "openai-compatible")]
    pub(crate) const fn to_merry(self) -> merry::providers::OpenAiProtocol {
        match self {
            Self::Responses => merry::providers::OpenAiProtocol::Responses,
            Self::ChatCompletions => merry::providers::OpenAiProtocol::ChatCompletions,
        }
    }
}

/// Outbound HTTP/SOCKS proxy routing policy for model providers and HTTP MCP servers.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ProxyPolicy {
    /// Respect process proxy environment variables (`HTTP_PROXY`, `HTTPS_PROXY`,
    /// `ALL_PROXY`, `NO_PROXY`).
    SystemEnv,
    /// Ignore process proxy environment variables and connect directly.
    Disabled,
    /// Route traffic through one explicit validated proxy URL (`http`, `https`,
    /// `socks5`, or `socks5h`) while ignoring process proxy environment variables.
    Explicit { url: String },
}

impl ProxyPolicy {
    pub(crate) fn to_merry(&self) -> Result<HttpProxyPolicy, MerryFfiError> {
        match self {
            Self::SystemEnv => Ok(HttpProxyPolicy::SystemEnv),
            Self::Disabled => Ok(HttpProxyPolicy::Disabled),
            Self::Explicit { url } => {
                HttpProxyPolicy::explicit(url).map_err(|err| error::config_error(err.to_string()))
            }
        }
    }
}

/// In-memory model provider credentials and model selection.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ProviderConfig {
    /// OpenAI or OpenAI-compatible HTTP endpoint.
    OpenAiCompatible {
        api_key: String,
        model: String,
        base_url: Option<String>,
        protocol: Option<OpenAiProtocolKind>,
        context_window_tokens: Option<u64>,
        service_tier: Option<String>,
        proxy_policy: Option<ProxyPolicy>,
        headers: Option<HashMap<String, String>>,
        extra_body_json: Option<String>,
        files_api_enabled: Option<bool>,
    },
    /// Anthropic Messages API endpoint.
    Anthropic {
        api_key: String,
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
        speed: Option<String>,
        proxy_policy: Option<ProxyPolicy>,
        headers: Option<HashMap<String, String>>,
        extra_body_json: Option<String>,
        files_api_enabled: Option<bool>,
    },
    /// Sign in with ChatGPT (SIWC) plan-usage endpoint backed by a host bearer token provider.
    ChatGptPlan {
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
        service_tier: Option<String>,
        proxy_policy: Option<ProxyPolicy>,
        files_api_enabled: Option<bool>,
    },
    /// Google Gemini GenerateContent and Files API endpoint.
    Gemini {
        api_key: String,
        model: String,
        base_url: Option<String>,
        thinking_budget: Option<u32>,
        context_window_tokens: Option<u64>,
        proxy_policy: Option<ProxyPolicy>,
        headers: Option<HashMap<String, String>>,
        extra_body_json: Option<String>,
        files_api_enabled: Option<bool>,
    },
}

pub(crate) fn parse_provider_extensions(
    headers: Option<&HashMap<String, String>>,
    extra_body_json: Option<&str>,
) -> Result<(Option<ProviderHeaders>, Option<ProviderExtraBody>), MerryFfiError> {
    let headers = headers
        .map(|entries| {
            ProviderHeaders::new(entries.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .map_err(|err| error::config_error(err.to_string()))
        })
        .transpose()?;
    let extra_body = extra_body_json
        .map(wire::parse_provider_extra_body_json)
        .transpose()
        .map_err(error::from_provider_build_error)?;
    Ok((headers, extra_body))
}

pub(crate) struct ParsedProviderCommon<'a> {
    pub base_url: Option<&'a str>,
    pub tier: Option<&'a str>,
    pub context_window_tokens: Option<u64>,
    pub proxy: Option<HttpProxyPolicy>,
    pub headers: Option<ProviderHeaders>,
    pub extra_body: Option<ProviderExtraBody>,
    pub files_api_enabled: Option<bool>,
}

impl ProviderConfig {
    pub(crate) const fn requires_bearer_token_provider(&self) -> bool {
        matches!(self, Self::ChatGptPlan { .. })
    }

    pub(crate) fn parse_common(&self) -> Result<ParsedProviderCommon<'_>, MerryFfiError> {
        let tier = match self {
            Self::OpenAiCompatible { service_tier, .. }
            | Self::ChatGptPlan { service_tier, .. } => service_tier.as_deref(),
            Self::Anthropic { speed, .. } => speed.as_deref(),
            Self::Gemini { .. } => None,
        };
        let (base_url, ctx, proxy, headers, extra_body_json, files_api_enabled) = match self {
            Self::OpenAiCompatible {
                base_url,
                context_window_tokens,
                proxy_policy,
                headers,
                extra_body_json,
                files_api_enabled,
                ..
            }
            | Self::Anthropic {
                base_url,
                context_window_tokens,
                proxy_policy,
                headers,
                extra_body_json,
                files_api_enabled,
                ..
            }
            | Self::Gemini {
                base_url,
                context_window_tokens,
                proxy_policy,
                headers,
                extra_body_json,
                files_api_enabled,
                ..
            } => (
                base_url.as_deref(),
                *context_window_tokens,
                proxy_policy.as_ref(),
                headers.as_ref(),
                extra_body_json.as_deref(),
                *files_api_enabled,
            ),
            Self::ChatGptPlan {
                base_url,
                context_window_tokens,
                proxy_policy,
                files_api_enabled,
                ..
            } => (
                base_url.as_deref(),
                *context_window_tokens,
                proxy_policy.as_ref(),
                None,
                None,
                *files_api_enabled,
            ),
        };
        if ctx == Some(0) {
            return Err(error::config_error(
                "context_window_tokens must be greater than zero",
            ));
        }
        let proxy = proxy.map(ProxyPolicy::to_merry).transpose()?;
        let (headers, extra_body) = parse_provider_extensions(headers, extra_body_json)?;
        Ok(ParsedProviderCommon {
            base_url,
            tier,
            context_window_tokens: ctx,
            proxy,
            headers,
            extra_body,
            files_api_enabled,
        })
    }

    pub(crate) fn validate_feature_enabled(&self) -> Result<(), MerryFfiError> {
        match self {
            Self::OpenAiCompatible { .. } => {
                #[cfg(not(feature = "openai-compatible"))]
                {
                    Err(error::feature_disabled(
                        "openai-compatible",
                        "OpenAI-compatible provider",
                    ))
                }
                #[cfg(feature = "openai-compatible")]
                Ok(())
            }
            Self::ChatGptPlan { .. } => {
                #[cfg(not(feature = "openai-compatible"))]
                {
                    Err(error::feature_disabled(
                        "openai-compatible",
                        "ChatGPT plan provider",
                    ))
                }
                #[cfg(feature = "openai-compatible")]
                Ok(())
            }
            Self::Anthropic { .. } => {
                #[cfg(not(feature = "anthropic"))]
                {
                    Err(error::feature_disabled("anthropic", "Anthropic provider"))
                }
                #[cfg(feature = "anthropic")]
                Ok(())
            }
            Self::Gemini { .. } => {
                #[cfg(not(feature = "gemini"))]
                {
                    Err(error::feature_disabled("gemini", "Gemini provider"))
                }
                #[cfg(feature = "gemini")]
                Ok(())
            }
        }
    }

    pub(crate) fn validate_early(&self) -> Result<(), MerryFfiError> {
        self.validate_feature_enabled()?;
        let _ = self.parse_common()?;
        #[cfg(any(feature = "openai-compatible", feature = "anthropic"))]
        {
            let check = match self {
                #[cfg(feature = "openai-compatible")]
                Self::OpenAiCompatible {
                    protocol,
                    service_tier: Some(t),
                    ..
                } => {
                    let spec = protocol
                        .unwrap_or(OpenAiProtocolKind::Responses)
                        .to_merry()
                        .tier_spec();
                    Some((spec, t.as_str()))
                }
                #[cfg(feature = "openai-compatible")]
                Self::ChatGptPlan {
                    service_tier: Some(t),
                    ..
                } => Some((
                    merry::providers::OpenAiProviderConfig::chatgpt_plan_tier_spec(),
                    t.as_str(),
                )),
                #[cfg(feature = "anthropic")]
                Self::Anthropic { speed: Some(s), .. } => Some((
                    merry::providers::AnthropicProviderConfig::tier_spec(),
                    s.as_str(),
                )),
                _ => None,
            };
            if let Some((spec, val)) = check
                && !spec.supports(val)
            {
                return Err(error::config_error(format!(
                    "{} {val:?} is not supported (expected one of: {})",
                    spec.param_name,
                    spec.options.join(", ")
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn build_configured_provider(
        &self,
        token_provider: Option<&Arc<dyn BearerTokenProvider>>,
    ) -> Result<ConfiguredModelProvider, MerryFfiError> {
        self.validate_feature_enabled()?;
        let c = self.parse_common()?;
        let built = match self {
            Self::OpenAiCompatible {
                api_key,
                model,
                protocol,
                ..
            } => wire::build_openai_compatible_provider(
                api_key,
                model,
                c.base_url,
                protocol.map(OpenAiProtocolKind::as_wire_str),
                c.tier,
                c.context_window_tokens,
                c.proxy.as_ref(),
                c.headers.as_ref(),
                c.extra_body.as_ref(),
                c.files_api_enabled,
            ),
            Self::Anthropic { api_key, model, .. } => wire::build_anthropic_provider(
                api_key,
                model,
                c.base_url,
                c.tier,
                c.context_window_tokens,
                c.proxy.as_ref(),
                c.headers.as_ref(),
                c.extra_body.as_ref(),
                c.files_api_enabled,
            ),
            Self::ChatGptPlan { model, .. } => {
                let tp = token_provider.ok_or_else(|| {
                    error::config_error("ChatGptPlan provider requires a HostBearerTokenProvider")
                })?;
                wire::build_chatgpt_plan_provider(
                    Arc::clone(tp),
                    model,
                    c.base_url,
                    c.tier,
                    c.context_window_tokens,
                    c.proxy.as_ref(),
                    c.files_api_enabled,
                )
            }
            Self::Gemini {
                api_key,
                model,
                thinking_budget,
                ..
            } => wire::build_gemini_provider(wire::GeminiProviderInput {
                api_key,
                model,
                base_url: c.base_url,
                thinking_budget: *thinking_budget,
                context_window_tokens: c.context_window_tokens,
                proxy_policy: c.proxy.as_ref(),
                headers: c.headers.as_ref(),
                extra_body: c.extra_body.as_ref(),
                files_api_enabled: c.files_api_enabled,
            }),
        };
        built.map_err(error::from_provider_build_error)
    }
}

/// Provider-neutral parallel tool-calling policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ParallelToolCallsMode {
    Auto,
    Enabled,
    Disabled,
}

impl ParallelToolCallsMode {
    const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// Model generation parameters.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GenerationConfigRecord {
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: Option<ParallelToolCallsMode>,
    pub reasoning_effort: Option<String>,
}

impl GenerationConfigRecord {
    pub(crate) fn to_merry(&self) -> Result<GenerationConfig, MerryFfiError> {
        binding_config::build_generation_config(
            self.max_output_tokens,
            self.parallel_tool_calls
                .map(ParallelToolCallsMode::as_wire_str),
            self.reasoning_effort.as_deref(),
        )
        .map_err(error::config_error)
    }
}

/// One tagged prompt block (used in stable session prefixes and ephemeral turn context).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PromptBlockRecord {
    pub tag: String,
    pub text: String,
}

/// Controls how long turn-level ephemeral prompt blocks remain active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum EphemeralContextScopeRecord {
    FirstStep,
    AllSteps,
}

impl EphemeralContextScopeRecord {
    const fn to_merry(self) -> EphemeralContextScope {
        match self {
            Self::FirstStep => EphemeralContextScope::FirstStep,
            Self::AllSteps => EphemeralContextScope::AllSteps,
        }
    }
}

/// Turn-level non-persisted prompt blocks appended after the cacheable prefix.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EphemeralTurnContextRecord {
    pub blocks: Vec<PromptBlockRecord>,
    pub scope: EphemeralContextScopeRecord,
}

impl EphemeralTurnContextRecord {
    pub(crate) fn into_merry(self) -> Result<EphemeralTurnContext, MerryFfiError> {
        let blocks = self
            .blocks
            .into_iter()
            .map(|block| PromptBlock::new(block.tag, block.text))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| error::config_error(err.to_string()))?;
        EphemeralTurnContext::new(blocks, self.scope.to_merry())
            .map_err(|err| error::config_error(err.to_string()))
    }
}

/// Controls whether model reasoning/thinking is user-facing or private.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ReasoningVisibilityKind {
    UserFacing,
    Private,
}

impl ReasoningVisibilityKind {
    const fn as_wire_str(self) -> &'static str {
        match self {
            Self::UserFacing => "user_facing",
            Self::Private => "private",
        }
    }
}

/// Stable prompt instructions and commentary preferences.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PromptProfileRecord {
    pub base_instructions: Option<String>,
    pub progress_commentary: Option<bool>,
    pub progress_commentary_instructions: Option<String>,
    pub stable_blocks: Vec<PromptBlockRecord>,
    pub reasoning_visibility: Option<ReasoningVisibilityKind>,
}

impl PromptProfileRecord {
    pub(crate) fn to_merry(&self) -> Result<(PromptProfile, Option<bool>), MerryFfiError> {
        let blocks = self
            .stable_blocks
            .iter()
            .map(|block| (block.tag.clone(), block.text.clone()))
            .collect();
        let profile = binding_config::build_prompt_profile(
            self.base_instructions.clone(),
            self.progress_commentary_instructions.clone(),
            blocks,
            self.reasoning_visibility
                .map(ReasoningVisibilityKind::as_wire_str),
        )
        .map_err(error::config_error)?;
        Ok((profile, self.progress_commentary))
    }
}

/// Resource limits applied to workspace read/write/patch tools.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct WorkspaceLimitsRecord {
    pub max_read_bytes: Option<u64>,
    pub max_read_lines: Option<u64>,
    pub max_write_bytes: Option<u64>,
    pub max_patch_bytes: Option<u64>,
}

/// Workspace tool profile configuration.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct WorkspaceConfigRecord {
    pub root: String,
    pub readonly_resource_roots: Vec<String>,
    pub enable_patch: bool,
    pub patch_write_scope: Option<Vec<String>>,
    pub forbidden_paths: Vec<String>,
    pub limits: Option<WorkspaceLimitsRecord>,
}

impl WorkspaceConfigRecord {
    pub(crate) fn build_profile(&self) -> Result<CodingAgentProfile, MerryFfiError> {
        let (max_read_bytes, max_read_lines, max_write_bytes, max_patch_bytes) = match &self.limits
        {
            Some(custom) => (
                opt_u64_to_usize("max_read_bytes", custom.max_read_bytes)?,
                opt_u64_to_usize("max_read_lines", custom.max_read_lines)?,
                opt_u64_to_usize("max_write_bytes", custom.max_write_bytes)?,
                opt_u64_to_usize("max_patch_bytes", custom.max_patch_bytes)?,
            ),
            None => (None, None, None, None),
        };
        binding_config::build_workspace_profile(WorkspaceProfileInput {
            root: self.root.clone(),
            readonly_resource_roots: self.readonly_resource_roots.clone(),
            enable_patch: self.enable_patch,
            patch_write_scope: self.patch_write_scope.clone(),
            forbidden_paths: self.forbidden_paths.clone(),
            max_read_bytes,
            max_read_lines,
            max_write_bytes,
            max_patch_bytes,
        })
        .map_err(|err| match err {
            BindingWorkspaceProfileError::Config(message) => error::config_error(message),
            BindingWorkspaceProfileError::Profile(profile_err) => {
                error::from_profile_build_error(profile_err)
            }
        })
    }
}

/// Compacted history retention strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum HistoryRetentionModeKind {
    Archive,
    ContextOnly,
}

impl HistoryRetentionModeKind {
    const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::ContextOnly => "context_only",
        }
    }
}

/// Compacted history retention configuration.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HistoryRetentionRecord {
    pub mode: HistoryRetentionModeKind,
    pub max_segments: Option<u64>,
    pub max_bytes: Option<u64>,
    pub export_markdown: Option<bool>,
}

impl HistoryRetentionRecord {
    pub(crate) fn to_merry(&self) -> Result<HistoryRetention, MerryFfiError> {
        let max_segments = opt_u64_to_usize("max_segments", self.max_segments)?;
        binding_config::build_history_retention(
            self.mode.as_wire_str(),
            max_segments,
            self.max_bytes,
            self.export_markdown,
        )
        .map_err(error::config_error)
    }
}

/// Custom compaction prompt overrides.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CompactionPromptRecord {
    pub instructions: Option<String>,
    pub user_context: Option<String>,
}

/// Automatic checkpoint compaction configuration.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CompactionConfigRecord {
    pub enabled: bool,
    pub reasoning_effort: Option<String>,
    pub retained_model_turns: Option<u64>,
    pub target_output_tokens: Option<u64>,
    pub max_accepted_output_bytes: Option<u64>,
    pub one_shot_retained_tool_exchanges: Option<u64>,
    pub trigger_threshold_percent: Option<u8>,
    pub prompt: Option<CompactionPromptRecord>,
}

impl CompactionConfigRecord {
    pub(crate) fn to_merry(&self) -> Result<CompactionConfig, MerryFfiError> {
        binding_config::build_compaction_config(CompactionConfigInput {
            enabled: self.enabled,
            reasoning_effort: self.reasoning_effort.clone(),
            retained_model_turns: opt_u64_to_usize(
                "retained_model_turns",
                self.retained_model_turns,
            )?,
            target_output_tokens: self.target_output_tokens,
            max_accepted_output_bytes: opt_u64_to_usize(
                "max_accepted_output_bytes",
                self.max_accepted_output_bytes,
            )?,
            one_shot_retained_tool_exchanges: opt_u64_to_usize(
                "one_shot_retained_tool_exchanges",
                self.one_shot_retained_tool_exchanges,
            )?,
            trigger_threshold_percent: self.trigger_threshold_percent,
            prompt: self.prompt.as_ref().map(|prompt| CompactionPromptInput {
                instructions: prompt.instructions.clone(),
                user_context: prompt.user_context.clone(),
            }),
        })
        .map_err(error::config_error)
    }
}

/// Static HTTP header attached to an MCP server configuration.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct McpHeaderRecord {
    pub name: String,
    pub value: String,
}

/// Trusted Streamable HTTP MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct McpServerConfigRecord {
    pub id: String,
    pub url: String,
    pub headers: Vec<McpHeaderRecord>,
    pub tools: Option<Vec<String>>,
    pub proxy_policy: Option<ProxyPolicy>,
}

#[cfg(feature = "mcp")]
pub(crate) fn build_mcp_server_configs(
    records: &[McpServerConfigRecord],
) -> Result<Vec<merry::mcp::McpServerConfig>, MerryFfiError> {
    records
        .iter()
        .map(|record| {
            let mut builder = merry::mcp::McpServerConfig::builder(&record.id, &record.url);
            for header in &record.headers {
                builder = builder.header(&header.name, &header.value);
            }
            if let Some(tools) = &record.tools {
                builder = builder.tools(tools.iter().cloned());
            }
            if let Some(proxy_policy) = &record.proxy_policy {
                builder = builder.proxy_policy(proxy_policy.to_merry()?);
            }
            Ok(builder.build())
        })
        .collect()
}

/// Lifecycle hook point exported across FFI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum HookPointKind {
    BeforeModelStep,
    AfterModelStep,
    BeforeToolCall,
    AfterToolCall,
}

impl From<HookPoint> for HookPointKind {
    fn from(point: HookPoint) -> Self {
        match point {
            HookPoint::BeforeModelStep => Self::BeforeModelStep,
            HookPoint::AfterModelStep => Self::AfterModelStep,
            HookPoint::BeforeToolCall => Self::BeforeToolCall,
            HookPoint::AfterToolCall => Self::AfterToolCall,
        }
    }
}

/// Filter selecting which tools trigger a tool-level hook point.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ToolHookFilterRecord {
    None,
    All,
    Only { tools: Vec<String> },
}

impl ToolHookFilterRecord {
    fn to_merry(&self) -> Result<ToolHookFilter, MerryFfiError> {
        match self {
            Self::None => Ok(ToolHookFilter::None),
            Self::All => Ok(ToolHookFilter::All),
            Self::Only { tools } => {
                binding_config::build_tool_hook_filter_only(tools).map_err(error::config_error)
            }
        }
    }
}

/// Host-bridged lifecycle hook subscriptions.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HookSubscriptionsRecord {
    pub before_model_step: bool,
    pub after_model_step: bool,
    pub before_tool_call: ToolHookFilterRecord,
    pub after_tool_call: ToolHookFilterRecord,
}

impl HookSubscriptionsRecord {
    pub(crate) fn to_merry(&self) -> Result<HookSubscriptions, MerryFfiError> {
        Ok(HookSubscriptions::none()
            .with_before_model_step(self.before_model_step)
            .with_after_model_step(self.after_model_step)
            .with_before_tool_call(self.before_tool_call.to_merry()?)
            .with_after_tool_call(self.after_tool_call.to_merry()?))
    }
}

/// Transport strategy for structured final output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum StructuredOutputModeKind {
    Auto,
    Tool,
    NativeSchema,
    JsonObject,
}

impl StructuredOutputModeKind {
    pub(crate) const fn to_merry(self) -> merry::StructuredOutputMode {
        match self {
            Self::Auto => merry::StructuredOutputMode::Auto,
            Self::Tool => merry::StructuredOutputMode::Tool,
            Self::NativeSchema => merry::StructuredOutputMode::NativeSchema,
            Self::JsonObject => merry::StructuredOutputMode::JsonObject,
        }
    }
}

/// Explicit transport, strictness, and fence options for structured final output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct StructuredOutputOptionsRecord {
    pub mode: StructuredOutputModeKind,
    pub strict: bool,
    pub lenient_fence: bool,
}

impl StructuredOutputOptionsRecord {
    pub(crate) const fn to_merry(self) -> merry::StructuredOutputConfig {
        merry::StructuredOutputConfig::new()
            .with_mode(self.mode.to_merry())
            .with_strict(self.strict)
            .with_lenient_fence(self.lenient_fence)
    }
}

pub(crate) fn u64_to_usize(field: &str, value: u64) -> Result<usize, MerryFfiError> {
    usize::try_from(value)
        .map_err(|_| error::config_error(format!("{field} exceeds platform usize range: {value}")))
}

pub(crate) fn opt_u64_to_usize(
    field: &str,
    value: Option<u64>,
) -> Result<Option<usize>, MerryFfiError> {
    value.map(|v| u64_to_usize(field, v)).transpose()
}
