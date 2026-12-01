//! Typed UniFFI configuration records and validated converters to `merry` types.

use crate::error::{self, MerryFfiError};
use merry::{
    ArchiveConfig, CompactionConfig, CompactionPrompt, GenerationConfig, HistoryRetention,
    HookPoint, HookSubscriptions, ParallelToolCalls, PromptBlock, PromptProfile, ReasoningEffort,
    ServiceTier, ToolHookFilter, ToolName,
    binding::wire,
    profiles::{CodingAgentProfile, CodingAgentProfileBuilder, WorkspaceToolLimits},
    providers::ConfiguredModelProvider,
};
use std::{
    collections::BTreeSet,
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
};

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
    },
    /// Anthropic Messages API endpoint.
    Anthropic {
        api_key: String,
        model: String,
        base_url: Option<String>,
        context_window_tokens: Option<u64>,
    },
}

impl ProviderConfig {
    pub(crate) fn build_configured_provider(
        &self,
    ) -> Result<ConfiguredModelProvider, MerryFfiError> {
        match self {
            Self::OpenAiCompatible {
                api_key,
                model,
                base_url,
                protocol,
                context_window_tokens,
            } => wire::build_openai_compatible_provider(
                api_key,
                model,
                base_url.as_deref(),
                protocol.map(OpenAiProtocolKind::as_wire_str),
                *context_window_tokens,
            )
            .map_err(error::from_provider_build_error),
            Self::Anthropic {
                api_key,
                model,
                base_url,
                context_window_tokens,
            } => wire::build_anthropic_provider(
                api_key,
                model,
                base_url.as_deref(),
                *context_window_tokens,
            )
            .map_err(error::from_provider_build_error),
        }
    }
}

/// Provider-neutral parallel tool-calling policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ParallelToolCallsMode {
    Auto,
    Enabled,
    Disabled,
}

impl From<ParallelToolCallsMode> for ParallelToolCalls {
    fn from(mode: ParallelToolCallsMode) -> Self {
        match mode {
            ParallelToolCallsMode::Auto => Self::Auto,
            ParallelToolCallsMode::Enabled => Self::Enabled,
            ParallelToolCallsMode::Disabled => Self::Disabled,
        }
    }
}

/// Model generation parameters.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GenerationConfigRecord {
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: Option<ParallelToolCallsMode>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
}

impl GenerationConfigRecord {
    pub(crate) fn to_merry(&self) -> Result<GenerationConfig, MerryFfiError> {
        let parallel = self
            .parallel_tool_calls
            .map(ParallelToolCalls::from)
            .unwrap_or(ParallelToolCalls::Auto);
        let reasoning = self
            .reasoning_effort
            .as_deref()
            .map(ReasoningEffort::new)
            .transpose()
            .map_err(|err| error::config_error(err.to_string()))?;
        let tier = self
            .service_tier
            .as_deref()
            .map(ServiceTier::new)
            .transpose()
            .map_err(|err| error::config_error(err.to_string()))?;
        Ok(GenerationConfig::new(self.max_output_tokens, false)
            .map_err(|err| error::config_error(err.to_string()))?
            .with_parallel_tool_calls(parallel)
            .with_reasoning_effort(reasoning)
            .with_service_tier(tier))
    }
}

/// One stable tagged instruction block appended to the prompt prefix.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PromptBlockRecord {
    pub tag: String,
    pub text: String,
}

/// Stable prompt instructions and commentary preferences.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PromptProfileRecord {
    pub base_instructions: Option<String>,
    pub progress_commentary: Option<bool>,
    pub progress_commentary_instructions: Option<String>,
    pub stable_blocks: Vec<PromptBlockRecord>,
}

impl PromptProfileRecord {
    pub(crate) fn to_merry(&self) -> Result<(PromptProfile, Option<bool>), MerryFfiError> {
        let mut profile = PromptProfile::default();
        if let Some(base) = &self.base_instructions {
            profile = profile
                .with_base_instructions(base.clone())
                .map_err(|err| error::config_error(err.to_string()))?;
        }
        if let Some(commentary) = &self.progress_commentary_instructions {
            profile = profile
                .with_progress_commentary_instructions(commentary.clone())
                .map_err(|err| error::config_error(err.to_string()))?;
        }
        for block in &self.stable_blocks {
            let parsed = PromptBlock::new(block.tag.clone(), block.text.clone())
                .map_err(|err| error::config_error(err.to_string()))?;
            profile = profile
                .with_stable_block(parsed)
                .map_err(|err| error::config_error(err.to_string()))?;
        }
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
        if self.root.is_empty() {
            return Err(error::config_error("workspace requires a root"));
        }
        let defaults = WorkspaceToolLimits::default();
        let limits = match &self.limits {
            Some(custom) => WorkspaceToolLimits {
                max_read_bytes: opt_u64_to_usize("max_read_bytes", custom.max_read_bytes)?
                    .unwrap_or(defaults.max_read_bytes),
                max_read_lines: opt_u64_to_usize("max_read_lines", custom.max_read_lines)?
                    .unwrap_or(defaults.max_read_lines),
                max_write_bytes: opt_u64_to_usize("max_write_bytes", custom.max_write_bytes)?
                    .unwrap_or(defaults.max_write_bytes),
                max_patch_bytes: opt_u64_to_usize("max_patch_bytes", custom.max_patch_bytes)?
                    .unwrap_or(defaults.max_patch_bytes),
            },
            None => defaults,
        };
        let mut builder = CodingAgentProfileBuilder::new(PathBuf::from(&self.root))
            .readonly_resource_roots(self.readonly_resource_roots.iter().map(PathBuf::from))
            .limits(limits)
            .forbidden_paths(self.forbidden_paths.iter().map(PathBuf::from));
        if self.enable_patch {
            builder = builder.patch_tool();
            if let Some(scope) = &self.patch_write_scope {
                builder = builder.patch_write_scope(scope.iter().map(PathBuf::from));
            }
        } else if self.patch_write_scope.is_some() {
            return Err(error::config_error(
                "patch_write_scope requires enable_patch=true",
            ));
        }
        builder.build().map_err(error::from_profile_build_error)
    }
}

/// Compacted history retention strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum HistoryRetentionModeKind {
    Archive,
    ContextOnly,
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
        match self.mode {
            HistoryRetentionModeKind::Archive => {
                let max_segments = self
                    .max_segments
                    .map(|value| {
                        let value = u64_to_usize("max_segments", value)?;
                        NonZeroUsize::new(value).ok_or_else(|| {
                            error::config_error("max_segments must be greater than zero")
                        })
                    })
                    .transpose()?;
                let max_bytes = self
                    .max_bytes
                    .map(|value| {
                        NonZeroU64::new(value).ok_or_else(|| {
                            error::config_error("max_bytes must be greater than zero")
                        })
                    })
                    .transpose()?;
                let config = ArchiveConfig::new()
                    .with_max_segments(max_segments)
                    .with_max_bytes(max_bytes)
                    .with_export_markdown(self.export_markdown.unwrap_or(true));
                Ok(HistoryRetention::Archive(config))
            }
            HistoryRetentionModeKind::ContextOnly => {
                if self.max_segments.is_some()
                    || self.max_bytes.is_some()
                    || self.export_markdown == Some(true)
                {
                    return Err(error::config_error(
                        "max_segments, max_bytes, and export_markdown are only valid for archive retention",
                    ));
                }
                Ok(HistoryRetention::ContextOnly)
            }
        }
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
        let retained_model_turns =
            opt_u64_to_usize("retained_model_turns", self.retained_model_turns)?;
        let max_accepted_output_bytes =
            opt_u64_to_usize("max_accepted_output_bytes", self.max_accepted_output_bytes)?;
        let one_shot_retained_tool_exchanges = opt_u64_to_usize(
            "one_shot_retained_tool_exchanges",
            self.one_shot_retained_tool_exchanges,
        )?;
        let policy = wire::build_compaction_policy(
            retained_model_turns,
            self.target_output_tokens,
            max_accepted_output_bytes,
            one_shot_retained_tool_exchanges,
        )
        .map_err(error::config_error)?;
        let reasoning = self
            .reasoning_effort
            .as_deref()
            .map(ReasoningEffort::new)
            .transpose()
            .map_err(|err| error::config_error(err.to_string()))?;
        let mut config = if self.enabled {
            CompactionConfig::enabled(policy)
        } else {
            CompactionConfig::disabled().with_policy(policy)
        }
        .with_reasoning_effort(reasoning);
        if let Some(percent) = self.trigger_threshold_percent {
            config = config
                .with_trigger_threshold_percent(percent)
                .map_err(|err| error::config_error(err.to_string()))?;
        }
        if let Some(prompt_record) = &self.prompt {
            let mut prompt = match &prompt_record.instructions {
                Some(instructions) => CompactionPrompt::custom(instructions.clone())
                    .map_err(|err| error::config_error(err.to_string()))?,
                None => CompactionPrompt::default(),
            };
            if let Some(user_context) = &prompt_record.user_context {
                prompt = prompt
                    .with_user_context(user_context.clone())
                    .map_err(|err| error::config_error(err.to_string()))?;
            }
            config = config.with_prompt(prompt);
        }
        Ok(config)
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
}

#[cfg(feature = "mcp")]
pub(crate) fn build_mcp_server_configs(
    records: &[McpServerConfigRecord],
) -> Vec<merry::mcp::McpServerConfig> {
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
            builder.build()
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
                let mut set = BTreeSet::new();
                for name in tools {
                    let parsed = ToolName::new(name).map_err(|err| {
                        error::config_error(format!("hook tool filter name is invalid: {err}"))
                    })?;
                    set.insert(parsed);
                }
                Ok(if set.is_empty() {
                    ToolHookFilter::None
                } else {
                    ToolHookFilter::Only(set)
                })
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
