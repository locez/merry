//! Runtime admission for provider-visible tools.
//!
//! A tool can remain part of the stable model contract while runtime policy
//! decides whether a particular call is executable. This keeps phase, role,
//! workspace scope, and permission changes out of provider-visible tool
//! schemas and ordering.

use merry_core::ToolName;
use std::collections::BTreeSet;

/// Runtime-owned allowlist for tool execution.
///
/// Admission does not change the advertised tool surface. A denied call is
/// resolved as a structured tool failure by the runtime before input
/// validation or executor dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAdmission {
    allowed_tools: BTreeSet<ToolName>,
    deny_trusted_external: bool,
}

impl ToolAdmission {
    /// Creates an admission policy that allows exactly the supplied names.
    #[must_use]
    pub fn allow_only<I>(tools: I) -> Self
    where
        I: IntoIterator<Item = ToolName>,
    {
        Self {
            allowed_tools: tools.into_iter().collect(),
            deny_trusted_external: false,
        }
    }

    /// Denies all [`crate::ToolActionKind::TrustedExternal`] tool calls (such
    /// as `mcp_call`) fail-closed at admission time while keeping read-only
    /// tools (`mcp_search`) admitted and the provider-visible tool list static.
    #[must_use]
    pub fn deny_trusted_external(mut self) -> Self {
        self.deny_trusted_external = true;
        self
    }

    /// Returns whether [`crate::ToolActionKind::TrustedExternal`] calls are
    /// denied fail-closed by this admission policy.
    #[must_use]
    pub const fn denies_trusted_external(&self) -> bool {
        self.deny_trusted_external
    }

    /// Returns whether a tool call is admitted for execution.
    #[must_use]
    pub fn allows(&self, tool_name: &ToolName) -> bool {
        self.allowed_tools.contains(tool_name)
    }

    /// Returns the admitted tool names in deterministic order.
    #[must_use]
    pub fn allowed_tools(&self) -> &BTreeSet<ToolName> {
        &self.allowed_tools
    }
}
