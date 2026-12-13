//! Validated provider-neutral generation settings and compatibility decoding.

use crate::{ModelCapabilities, ModelError, tool::validate_provider_identifier};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{fmt, str::FromStr};

/// Provider-neutral generation controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GenerationConfig {
    max_output_tokens: Option<u64>,
    parallel_tool_calls: ParallelToolCalls,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "ToolChoice::is_auto")]
    tool_choice: ToolChoice,
}

impl GenerationConfig {
    /// Creates validated generation controls.
    pub fn new(
        max_output_tokens: Option<u64>,
        allow_parallel_tool_calls: bool,
    ) -> Result<Self, ModelError> {
        if max_output_tokens == Some(0) {
            return Err(ModelError::invalid_request(
                "max_output_tokens must be greater than zero",
            ));
        }

        Ok(Self {
            max_output_tokens,
            parallel_tool_calls: if allow_parallel_tool_calls {
                ParallelToolCalls::Enabled
            } else {
                ParallelToolCalls::Disabled
            },
            reasoning_effort: None,
            tool_choice: ToolChoice::Auto,
        })
    }

    /// Returns a copy with an explicit parallel tool-call preference.
    #[must_use]
    pub fn with_parallel_tool_calls(mut self, parallel_tool_calls: ParallelToolCalls) -> Self {
        self.parallel_tool_calls = parallel_tool_calls;
        self
    }

    /// Returns a copy with an optional model reasoning-effort hint.
    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Returns a copy with an explicit provider-neutral tool-choice policy.
    #[must_use]
    pub const fn with_tool_choice(mut self, tool_choice: ToolChoice) -> Self {
        self.tool_choice = tool_choice;
        self
    }

    /// Optional maximum output tokens.
    #[must_use]
    pub fn max_output_tokens(&self) -> Option<u64> {
        self.max_output_tokens
    }

    /// Whether multiple pending tool calls may be requested in one response.
    #[must_use]
    pub fn allow_parallel_tool_calls(&self) -> bool {
        self.parallel_tool_calls == ParallelToolCalls::Enabled
    }

    /// Returns the unresolved or explicit parallel tool-call preference.
    #[must_use]
    pub fn parallel_tool_calls(&self) -> ParallelToolCalls {
        self.parallel_tool_calls
    }

    /// Resolves automatic parallel tool-call behavior against provider capabilities.
    pub fn resolve_parallel_tool_calls(
        mut self,
        capabilities: &ModelCapabilities,
    ) -> Result<Self, ModelError> {
        self.parallel_tool_calls = match self.parallel_tool_calls {
            ParallelToolCalls::Auto if capabilities.supports_parallel_tool_calls() => {
                ParallelToolCalls::Enabled
            }
            ParallelToolCalls::Auto => ParallelToolCalls::Disabled,
            ParallelToolCalls::Enabled if !capabilities.supports_parallel_tool_calls() => {
                return Err(ModelError::invalid_request(
                    "parallel tool calls were enabled but the provider does not support them",
                ));
            }
            explicit => explicit,
        };
        Ok(self)
    }

    /// Optional provider-neutral reasoning-effort hint.
    #[must_use]
    pub fn reasoning_effort(&self) -> Option<&ReasoningEffort> {
        self.reasoning_effort.as_ref()
    }

    /// Provider-neutral tool-choice policy when tools are declared on the request.
    #[must_use]
    pub const fn tool_choice(&self) -> ToolChoice {
        self.tool_choice
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerationConfigWire {
    max_output_tokens: Option<u64>,
    #[serde(default)]
    parallel_tool_calls: Option<ParallelToolCalls>,
    #[serde(default)]
    allow_parallel_tool_calls: Option<bool>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    tool_choice: ToolChoice,
}

impl<'de> Deserialize<'de> for GenerationConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = GenerationConfigWire::deserialize(deserializer)?;
        if wire.parallel_tool_calls.is_some() && wire.allow_parallel_tool_calls.is_some() {
            return Err(de::Error::custom(
                "GenerationConfig must not contain both parallel_tool_calls and allow_parallel_tool_calls",
            ));
        }
        let parallel_tool_calls = wire.parallel_tool_calls.unwrap_or_else(|| {
            wire.allow_parallel_tool_calls
                .map_or(ParallelToolCalls::Auto, |enabled| {
                    if enabled {
                        ParallelToolCalls::Enabled
                    } else {
                        ParallelToolCalls::Disabled
                    }
                })
        });
        Ok(Self::new(wire.max_output_tokens, false)
            .map_err(de::Error::custom)?
            .with_parallel_tool_calls(parallel_tool_calls)
            .with_reasoning_effort(wire.reasoning_effort)
            .with_tool_choice(wire.tool_choice))
    }
}

impl Default for GenerationConfig {
    fn default() -> Self {
        Self {
            max_output_tokens: None,
            parallel_tool_calls: ParallelToolCalls::Auto,
            reasoning_effort: None,
            tool_choice: ToolChoice::Auto,
        }
    }
}

/// Provider-neutral policy controlling whether the model may invoke tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// Let the model decide whether to call tools or produce text.
    #[default]
    Auto,
    /// Disallow tool calls for this request while keeping tool definitions intact.
    None,
}

impl ToolChoice {
    /// Returns the wire-friendly snake_case label (`"auto"` or `"none"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
        }
    }

    /// Returns whether this choice is the default [`Self::Auto`].
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Provider-neutral preference for model-generated parallel tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ParallelToolCalls {
    /// Enable when the selected provider declares support.
    #[default]
    Auto,
    /// Require provider support and enable parallel calls.
    Enabled,
    /// Force one tool call per model turn.
    Disabled,
}

/// Provider-neutral reasoning-effort value.
///
/// Merry stores this as a validated string because supported values are model
/// and provider dependent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct ReasoningEffort(String);

impl ReasoningEffort {
    /// Creates a validated reasoning-effort value.
    pub fn new(value: &str) -> Result<Self, ModelError> {
        validate_provider_identifier("ReasoningEffort", value)?;
        Ok(Self(value.to_owned()))
    }

    /// Borrows the configured reasoning-effort value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for ReasoningEffort {
    type Err = ModelError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl TryFrom<&str> for ReasoningEffort {
    type Error = ModelError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for ReasoningEffort {
    type Error = ModelError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate_provider_identifier("ReasoningEffort", &value)?;
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(de::Error::custom)
    }
}
