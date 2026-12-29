//! Provider-neutral per-model metadata cards.

use crate::ReasoningEffort;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

const MAX_DISPLAY_NAME_CHARS: usize = 256;
const MICROS_PER_USD: f64 = 1_000_000.0;

/// Price per 1M tokens expressed as integer micro-USD (`1_000_000 == $1.00 / 1M`).
///
/// Using fixed-point integers preserves `Eq`/`Ord` and excludes `NaN`, `Inf`,
/// and negative prices at the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TokenCostMicros(u64);

impl TokenCostMicros {
    /// Creates a cost from raw micro-USD per 1M tokens.
    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    /// Converts USD per 1M tokens into integer micro-USD, rejecting non-finite,
    /// negative, or overflowing values.
    #[must_use]
    pub fn from_usd_per_million(usd: f64) -> Option<Self> {
        if !usd.is_finite() || usd < 0.0 {
            return None;
        }
        let scaled = (usd * MICROS_PER_USD).round();
        if !scaled.is_finite() || scaled < 0.0 || scaled > u64::MAX as f64 {
            return None;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "bounds checked above for non-negative finite range within u64"
        )]
        Some(Self(scaled as u64))
    }

    /// Returns the raw micro-USD per 1M tokens.
    #[must_use]
    pub const fn micros(self) -> u64 {
        self.0
    }

    /// Formats the price concisely as `$X.XX` (up to 6 decimal places when needed).
    #[must_use]
    pub fn format_usd(self) -> String {
        let dollars = self.0 / 1_000_000;
        let frac = self.0 % 1_000_000;
        if frac == 0 {
            return format!("${dollars}");
        }
        let raw = format!("{frac:06}");
        let trimmed = raw.trim_end_matches('0');
        let padded = if trimmed.len() == 1 {
            format!("{trimmed}0")
        } else {
            trimmed.to_owned()
        };
        format!("${dollars}.{padded}")
    }
}

/// Reference token pricing per 1M tokens in micro-USD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<TokenCostMicros>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<TokenCostMicros>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<TokenCostMicros>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<TokenCostMicros>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<TokenCostMicros>,
}

impl ModelCost {
    /// Returns `true` when no cost field is populated.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
            && self.reasoning.is_none()
    }

    /// Overlays missing cost fields from `fallback`.
    #[must_use]
    pub const fn merge_fallback(&self, fallback: &Self) -> Self {
        Self {
            input: or_opt(self.input, fallback.input),
            output: or_opt(self.output, fallback.output),
            cache_read: or_opt(self.cache_read, fallback.cache_read),
            cache_write: or_opt(self.cache_write, fallback.cache_write),
            reasoning: or_opt(self.reasoning, fallback.reasoning),
        }
    }
}

const fn or_opt<T: Copy>(primary: Option<T>, fallback: Option<T>) -> Option<T> {
    match primary {
        Some(value) => Some(value),
        None => fallback,
    }
}

/// Reasoning / extended-thinking capability metadata for a model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningCapability {
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<ReasoningEffort>,
}

impl ReasoningCapability {
    /// Overlays missing effort lists or defaults from `fallback` while keeping
    /// `self.supported` authoritative.
    #[must_use]
    pub fn merge_fallback(&self, fallback: &Self) -> Self {
        if !self.supported {
            return Self {
                supported: false,
                supported_efforts: Vec::new(),
                default_effort: None,
            };
        }
        Self {
            supported: true,
            supported_efforts: if self.supported_efforts.is_empty() {
                fallback.supported_efforts.clone()
            } else {
                self.supported_efforts.clone()
            },
            default_effort: self
                .default_effort
                .clone()
                .or_else(|| fallback.default_effort.clone()),
        }
    }
}

/// Supported input or output modalities for a model.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ModelModalities {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pdf: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audio: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub video: bool,
}

impl ModelModalities {
    /// Returns `true` when no modality flag is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.text && !self.image && !self.pdf && !self.audio && !self.video
    }

    /// Reports whether this modality set natively accepts `mime_type`.
    #[must_use]
    pub fn supports_mime_type(&self, mime_type: &merry_core::MimeType) -> bool {
        match mime_type.media_kind() {
            merry_core::MediaKind::Image => self.image,
            merry_core::MediaKind::Audio => self.audio,
            merry_core::MediaKind::Video => self.video,
            merry_core::MediaKind::Document => {
                (mime_type.as_str() == "application/pdf" && self.pdf)
                    || (mime_type.as_str() != "application/pdf" && self.text)
            }
            merry_core::MediaKind::Binary => false,
        }
    }

    /// Parses modality labels (e.g. `["text", "image", "pdf"]`), returning `None`
    /// when no known modality is present.
    #[must_use]
    pub fn from_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut out = Self::default();
        for label in labels {
            match label.trim().to_ascii_lowercase().as_str() {
                "text" => out.text = true,
                "image" => out.image = true,
                "pdf" => out.pdf = true,
                "audio" => out.audio = true,
                "video" => out.video = true,
                _ => {}
            }
        }
        (!out.is_empty()).then_some(out)
    }
}

/// Lifecycle status advertised for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Active,
    Beta,
    Deprecated,
}

impl ModelStatus {
    /// Parses a status label case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" | "ga" | "stable" => Some(Self::Active),
            "beta" | "alpha" | "preview" => Some(Self::Beta),
            "deprecated" | "retired" => Some(Self::Deprecated),
            _ => None,
        }
    }
}

/// Provider-neutral metadata card for a single model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<ModelModalities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<ModelModalities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_structured_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_attachments: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ModelStatus>,
}

impl ModelCard {
    /// Returns the input context ceiling for budget calculations: prefers
    /// explicit `max_input_tokens` over total `context_window`.
    #[must_use]
    pub const fn effective_context_window(&self) -> Option<NonZeroU64> {
        match self.max_input_tokens {
            Some(tokens) => Some(tokens),
            None => self.context_window,
        }
    }

    /// Returns `true` when no metadata field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.display_name.is_none()
            && self.context_window.is_none()
            && self.max_input_tokens.is_none()
            && self.max_output_tokens.is_none()
            && self.reasoning.is_none()
            && self.input_modalities.is_none()
            && self.output_modalities.is_none()
            && self.supports_tool_call.is_none()
            && self.supports_structured_output.is_none()
            && self.supports_attachments.is_none()
            && self.cost.as_ref().is_none_or(ModelCost::is_empty)
            && self.status.is_none()
    }

    /// Overlays missing fields from `fallback`, keeping every populated field on
    /// `self` authoritative.
    #[must_use]
    pub fn merge_fallback(&self, fallback: &Self) -> Self {
        let reasoning = match (&self.reasoning, &fallback.reasoning) {
            (Some(primary), Some(fb)) => Some(primary.merge_fallback(fb)),
            (Some(primary), None) => Some(primary.clone()),
            (None, Some(fb)) => Some(fb.clone()),
            (None, None) => None,
        };
        let cost = match (&self.cost, &fallback.cost) {
            (Some(primary), Some(fb)) => {
                let merged = primary.merge_fallback(fb);
                (!merged.is_empty()).then_some(merged)
            }
            (Some(primary), None) => (!primary.is_empty()).then_some(*primary),
            (None, Some(fb)) => (!fb.is_empty()).then_some(*fb),
            (None, None) => None,
        };
        let (context_window, max_input_tokens) = if self.effective_context_window().is_some() {
            (self.context_window, self.max_input_tokens)
        } else {
            (fallback.context_window, fallback.max_input_tokens)
        };
        Self {
            display_name: self
                .display_name
                .clone()
                .or_else(|| fallback.display_name.clone()),
            context_window,
            max_input_tokens,
            max_output_tokens: self.max_output_tokens.or(fallback.max_output_tokens),
            reasoning,
            input_modalities: self.input_modalities.or(fallback.input_modalities),
            output_modalities: self.output_modalities.or(fallback.output_modalities),
            supports_tool_call: self.supports_tool_call.or(fallback.supports_tool_call),
            supports_structured_output: self
                .supports_structured_output
                .or(fallback.supports_structured_output),
            supports_attachments: self.supports_attachments.or(fallback.supports_attachments),
            cost,
            status: self.status.or(fallback.status),
        }
    }

    /// Sanitizes an external display name into a bounded, single-line string.
    #[must_use]
    pub fn sanitize_display_name(raw: &str) -> Option<String> {
        let mut out = String::new();
        let mut pending_space = false;
        for ch in raw.chars() {
            if out.chars().count() >= MAX_DISPLAY_NAME_CHARS {
                break;
            }
            if ch.is_control() || ch.is_whitespace() {
                pending_space = !out.is_empty();
                continue;
            }
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
        (!out.is_empty()).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_cost_micros_validates_bounds_and_formats() {
        assert_eq!(TokenCostMicros::from_usd_per_million(f64::NAN), None);
        assert_eq!(TokenCostMicros::from_usd_per_million(f64::INFINITY), None);
        assert_eq!(TokenCostMicros::from_usd_per_million(-0.1), None);

        let cost = TokenCostMicros::from_usd_per_million(2.5).expect("valid cost");
        assert_eq!(cost.micros(), 2_500_000);
        assert_eq!(cost.format_usd(), "$2.50");

        let sub_cent = TokenCostMicros::from_usd_per_million(0.075).expect("valid cost");
        assert_eq!(sub_cent.format_usd(), "$0.075");
        assert_eq!(TokenCostMicros::from_micros(3_000_000).format_usd(), "$3");
    }

    #[test]
    fn effective_context_window_prefers_max_input_over_total_context() {
        let mut card = ModelCard {
            context_window: NonZeroU64::new(400_000),
            ..ModelCard::default()
        };
        assert_eq!(
            card.effective_context_window().map(NonZeroU64::get),
            Some(400_000)
        );
        card.max_input_tokens = NonZeroU64::new(272_000);
        assert_eq!(
            card.effective_context_window().map(NonZeroU64::get),
            Some(272_000)
        );
    }

    #[test]
    fn merge_fallback_keeps_primary_fields_and_backfills_missing() {
        let primary = ModelCard {
            context_window: NonZeroU64::new(500_000),
            reasoning: Some(ReasoningCapability {
                supported: true,
                supported_efforts: vec![ReasoningEffort::new("high").unwrap()],
                default_effort: None,
            }),
            ..ModelCard::default()
        };
        let fallback = ModelCard {
            display_name: Some("Model X".to_owned()),
            context_window: NonZeroU64::new(400_000),
            max_output_tokens: NonZeroU64::new(128_000),
            reasoning: Some(ReasoningCapability {
                supported: true,
                supported_efforts: vec![ReasoningEffort::new("low").unwrap()],
                default_effort: Some(ReasoningEffort::new("medium").unwrap()),
            }),
            supports_tool_call: Some(true),
            cost: Some(ModelCost {
                input: TokenCostMicros::from_usd_per_million(2.5),
                ..ModelCost::default()
            }),
            ..ModelCard::default()
        };

        let merged = primary.merge_fallback(&fallback);
        assert_eq!(merged.display_name.as_deref(), Some("Model X"));
        assert_eq!(merged.context_window.map(NonZeroU64::get), Some(500_000));
        assert_eq!(merged.max_output_tokens.map(NonZeroU64::get), Some(128_000));
        assert_eq!(merged.supports_tool_call, Some(true));
        let reasoning = merged.reasoning.expect("reasoning");
        assert_eq!(reasoning.supported_efforts.len(), 1);
        assert_eq!(reasoning.supported_efforts[0].as_str(), "high");
        assert_eq!(
            reasoning
                .default_effort
                .as_ref()
                .map(ReasoningEffort::as_str),
            Some("medium")
        );
        assert_eq!(
            merged
                .cost
                .and_then(|c| c.input)
                .map(TokenCostMicros::micros),
            Some(2_500_000)
        );
    }
}
