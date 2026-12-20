use merry_core::HttpProxyPolicy;

/// Trusted HTTP MCP server configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    id: String,
    url: String,
    headers: Vec<(String, String)>,
    tools: Option<Vec<String>>,
    proxy_policy: HttpProxyPolicy,
}

impl McpServerConfig {
    pub(crate) fn validated_source(&self) -> Result<merry_core::ToolSourceId, crate::McpError> {
        use reqwest::header::{HeaderName, HeaderValue};
        use std::collections::HashSet;

        let source = merry_core::ToolSourceId::new(&self.id)?;
        if self.url.trim() != self.url || self.url.chars().any(char::is_control) {
            return Err(crate::McpError::InvalidConfiguration {
                reason: "MCP endpoint URL must not contain leading/trailing whitespace or control characters",
            });
        }
        let url =
            reqwest::Url::parse(&self.url).map_err(|_| crate::McpError::InvalidConfiguration {
                reason: "MCP endpoint must be a valid absolute HTTP(S) URL",
            })?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(crate::McpError::InvalidConfiguration {
                reason: "MCP endpoint must use HTTP(S), without userinfo or fragments; use headers for authentication",
            });
        }
        let mut seen_headers = HashSet::with_capacity(self.headers.len());
        for (name, value) in &self.headers {
            let header = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                crate::McpError::InvalidConfiguration {
                    reason: "invalid MCP HTTP header name",
                }
            })?;
            HeaderValue::from_str(value).map_err(|_| crate::McpError::InvalidConfiguration {
                reason: "invalid MCP HTTP header value",
            })?;
            if matches!(
                header.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "accept"
                    | "last-event-id"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
            ) {
                return Err(crate::McpError::InvalidConfiguration {
                    reason: "MCP headers must not override transport-owned headers",
                });
            }
            if !seen_headers.insert(header) {
                return Err(crate::McpError::InvalidConfiguration {
                    reason: "duplicate MCP HTTP header name",
                });
            }
        }
        if let Some(tools) = &self.tools {
            for name in tools {
                merry_core::ToolBindingName::new(name)?;
            }
        }
        if let HttpProxyPolicy::Explicit(proxy_url) = &self.proxy_policy {
            reqwest::Proxy::all(proxy_url.as_str()).map_err(|_| {
                crate::McpError::InvalidConfiguration {
                    reason: "invalid MCP proxy URL",
                }
            })?;
        }
        Ok(source)
    }

    /// Validates this server configuration against local MCP contract boundaries.
    pub fn validate(&self) -> crate::McpResult<()> {
        self.validated_source().map(|_| ())
    }

    /// Creates a builder for one trusted HTTP MCP server.
    #[must_use]
    pub fn builder(id: impl Into<String>, url: impl Into<String>) -> McpServerConfigBuilder {
        McpServerConfigBuilder {
            id: id.into(),
            url: url.into(),
            headers: Vec::new(),
            tools: None,
            proxy_policy: HttpProxyPolicy::SystemEnv,
        }
    }

    /// Returns the stable config id identifying this server.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the Streamable HTTP endpoint URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns trusted static HTTP headers.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Returns an optional allowlist of raw MCP tool names.
    #[must_use]
    pub fn tools(&self) -> Option<&[String]> {
        self.tools.as_deref()
    }

    /// Returns the outbound HTTP/SOCKS proxy routing policy.
    #[must_use]
    pub fn proxy_policy(&self) -> &HttpProxyPolicy {
        &self.proxy_policy
    }
}

/// Builder for [`McpServerConfig`].
#[derive(Clone, PartialEq, Eq)]
pub struct McpServerConfigBuilder {
    id: String,
    url: String,
    headers: Vec<(String, String)>,
    tools: Option<Vec<String>>,
    proxy_policy: HttpProxyPolicy,
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServerConfig")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for McpServerConfigBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServerConfigBuilder")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl McpServerConfigBuilder {
    /// Adds one trusted static HTTP header.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Restricts discovery and execution to the provided raw MCP tool names.
    #[must_use]
    pub fn tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// Configures the outbound HTTP/SOCKS proxy routing policy for this server.
    #[must_use]
    pub fn proxy_policy(mut self, proxy_policy: HttpProxyPolicy) -> Self {
        self.proxy_policy = proxy_policy;
        self
    }

    /// Builds the server config.
    #[must_use]
    pub fn build(self) -> McpServerConfig {
        McpServerConfig {
            id: self.id,
            url: self.url,
            headers: self.headers,
            tools: self.tools,
            proxy_policy: self.proxy_policy,
        }
    }
}
