use super::{CodingAutoFallback, CodingPermissionMode, SandboxMode};
use serde::{Deserialize, Serialize};

/// Permission and sandbox overrides supplied at startup that take precedence
/// over saved TUI preferences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TuiFlagOverrides {
    pub sandbox: Option<SandboxMode>,
    pub permission_mode: Option<PermissionMode>,
    pub auto_fallback: Option<AutoFallback>,
}

/// Who reviews permission requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// The approval-review model decides first.
    #[default]
    Auto,
    /// The person at the terminal decides.
    Ask,
    /// Configured actions run without a review round.
    AlwaysApprove,
    /// Refuse every permission request. The working model receives the denial.
    Deny,
}

/// What happens after `auto` denies an action or cannot decide.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoFallback {
    /// Ask the person at the terminal.
    #[default]
    Ask,
    /// Return the denial to the working model. That model decides when the turn ends.
    Deny,
}

impl PermissionMode {
    /// Canonical kebab-case CLI/config spelling for this permission mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::AlwaysApprove => "always-approve",
            Self::Deny => "deny",
        }
    }

    #[must_use]
    pub const fn coding_mode(self) -> CodingPermissionMode {
        match self {
            Self::Auto => CodingPermissionMode::Auto,
            Self::Ask => CodingPermissionMode::Ask,
            Self::AlwaysApprove => CodingPermissionMode::AlwaysApprove,
            Self::Deny => CodingPermissionMode::Deny,
        }
    }

    #[must_use]
    pub const fn review_mode(
        self,
        fallback: AutoFallback,
    ) -> merry::permissions::PermissionReviewMode {
        self.coding_mode().review_mode(fallback.coding_fallback())
    }
}

impl AutoFallback {
    /// Canonical kebab-case CLI/config spelling for this fallback action.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    #[must_use]
    pub const fn coding_fallback(self) -> CodingAutoFallback {
        match self {
            Self::Ask => CodingAutoFallback::Ask,
            Self::Deny => CodingAutoFallback::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AutoFallback, PermissionMode};

    #[test]
    fn value_names_match_config_spellings() {
        for mode in [
            PermissionMode::Auto,
            PermissionMode::Ask,
            PermissionMode::AlwaysApprove,
            PermissionMode::Deny,
        ] {
            let name = mode.as_str().to_owned();
            let parsed: PermissionMode =
                serde_json::from_value(serde_json::Value::String(name.clone()))
                    .unwrap_or_else(|error| panic!("{name} should deserialize: {error}"));
            assert_eq!(parsed, mode);
        }
        for fallback in [AutoFallback::Ask, AutoFallback::Deny] {
            let name = fallback.as_str().to_owned();
            let parsed: AutoFallback =
                serde_json::from_value(serde_json::Value::String(name.clone()))
                    .unwrap_or_else(|error| panic!("{name} should deserialize: {error}"));
            assert_eq!(parsed, fallback);
        }
        assert_eq!(PermissionMode::default(), PermissionMode::Auto);
        assert_eq!(AutoFallback::default(), AutoFallback::Ask);
    }
}
