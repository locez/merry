use super::{
    ConfigError, MerryConfig, XdgPaths, parse_config_text, read_optional_config_text, secret_file,
};
use merry::mcp::McpServerConfig;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs, io,
    path::{Path, PathBuf},
};
use thiserror::Error;

const MANAGED_MCP_VERSION: u32 = 1;

/// Where a configured MCP server definition originates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerSource {
    /// Defined declaratively under `[mcp.<id>]` in `config.toml`.
    Config,
    /// Stored by `merry mcp` in `$XDG_DATA_HOME/merry/mcp/servers.toml`.
    Managed,
}

impl McpServerSource {
    /// Returns the user-facing source label (`"config"` or `"managed"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Managed => "managed",
        }
    }
}

/// Secret-safe view of a configured MCP server (header names only, never values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMcpServer {
    pub id: String,
    pub source: McpServerSource,
    pub url: String,
    pub header_names: Vec<String>,
    pub tools: Option<Vec<String>>,
}

/// Result of adding a server to managed MCP storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddMcpServerOutcome {
    Added,
    Updated,
}

/// Errors produced by [`ManagedMcpStore`].
#[derive(Debug, Error)]
pub enum ManagedMcpStoreError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("failed to {operation} managed MCP server file {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to serialize managed MCP servers: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// Synchronous local store for `$XDG_DATA_HOME/merry/mcp/servers.toml`.
#[derive(Debug, Clone)]
pub struct ManagedMcpStore {
    config_file: PathBuf,
    servers_file: PathBuf,
}

impl ManagedMcpStore {
    /// Creates a store bound to the resolved XDG paths.
    #[must_use]
    pub fn new(paths: &XdgPaths) -> Self {
        Self {
            config_file: paths.config_file().to_path_buf(),
            servers_file: paths.managed_mcp_file(),
        }
    }

    /// Lists configured MCP servers merged from `config.toml` and `servers.toml`,
    /// sorted by server id without exposing header values.
    pub fn list_configured(&self) -> Result<Vec<ConfiguredMcpServer>, ManagedMcpStoreError> {
        let merged = merge_and_validate_mcp_servers(
            &self.load_config_servers()?,
            &self.load_managed()?.servers,
            &self.config_file,
            &self.servers_file,
        )?;
        Ok(merged
            .into_iter()
            .map(|(source, cfg)| ConfiguredMcpServer {
                id: cfg.id().to_owned(),
                source,
                url: cfg.url().to_owned(),
                header_names: cfg.headers().iter().map(|(k, _)| k.clone()).collect(),
                tools: cfg.tools().map(<[String]>::to_vec),
            })
            .collect())
    }

    /// Validates and persists a managed MCP server entry in `servers.toml`.
    ///
    /// Refuses to shadow an `<id>` defined in `config.toml` even with `force`,
    /// and refuses to overwrite an existing managed `<id>` unless `force` is set.
    pub fn add(
        &self,
        id: &str,
        url: &str,
        headers: &[(String, String)],
        tools: Option<&[String]>,
        force: bool,
    ) -> Result<AddMcpServerOutcome, ManagedMcpStoreError> {
        let _ = build_server_config(
            id,
            url,
            headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            tools,
            &self.servers_file,
        )?;

        if self.load_config_servers()?.contains_key(id) {
            return Err(ConfigError::Invalid(format!(
                "MCP server {id:?} is already defined in {}; edit that file directly or choose a different id",
                self.config_file.display()
            ))
            .into());
        }

        let _lock = self.acquire_lock()?;
        let mut managed = self.load_managed()?;
        let existed = managed.servers.contains_key(id);
        if existed && !force {
            return Err(ConfigError::Invalid(format!(
                "MCP server {id:?} already exists in {}; pass --force to overwrite it",
                self.servers_file.display()
            ))
            .into());
        }

        managed.servers.insert(
            id.to_owned(),
            McpServerToml {
                url: url.to_owned(),
                tools: tools.map(<[String]>::to_vec),
                headers: headers.iter().cloned().collect(),
            },
        );
        self.save_managed(&managed)?;
        Ok(if existed {
            AddMcpServerOutcome::Updated
        } else {
            AddMcpServerOutcome::Added
        })
    }

    /// Removes a managed MCP server from `servers.toml`.
    pub fn remove(&self, id: &str) -> Result<(), ManagedMcpStoreError> {
        let exists = match fs::symlink_metadata(&self.servers_file) {
            Ok(_) => true,
            Err(source) if source.kind() == io::ErrorKind::NotFound => false,
            Err(source) => return Err(store_io("stat", &self.servers_file, source)),
        };
        if exists {
            let _lock = self.acquire_lock()?;
            let mut managed = self.load_managed()?;
            if managed.servers.remove(id).is_some() {
                self.save_managed(&managed)?;
                return Ok(());
            }
        }
        if self.load_config_servers()?.contains_key(id) {
            return Err(ConfigError::Invalid(format!(
                "MCP server {id:?} is defined in {}; edit that file directly to remove it",
                self.config_file.display()
            ))
            .into());
        }
        Err(ConfigError::Invalid(format!("MCP server {id:?} is not configured")).into())
    }

    fn acquire_lock(&self) -> Result<fs::File, ManagedMcpStoreError> {
        let lock_path = self.servers_file.with_extension("toml.lock");
        let lock_file = secret_file::open_private_lock_file_sync(&lock_path)
            .map_err(|source| store_io("open lock", &lock_path, source))?;
        lock_file
            .lock()
            .map_err(|source| store_io("lock", &lock_path, source))?;
        Ok(lock_file)
    }

    fn load_config_servers(&self) -> Result<BTreeMap<String, McpServerToml>, ConfigError> {
        let Some(text) = read_optional_config_text(&self.config_file)? else {
            return Ok(BTreeMap::new());
        };
        let raw = parse_config_text(&text, &self.config_file)?;
        Ok(raw.mcp.map(|mcp| mcp.servers).unwrap_or_default())
    }

    fn load_managed(&self) -> Result<ManagedMcpToml, ManagedMcpStoreError> {
        match fs::read_to_string(&self.servers_file) {
            Ok(text) => parse_managed_mcp_toml(&text, &self.servers_file).map_err(Into::into),
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                Ok(ManagedMcpToml::default())
            }
            Err(source) => Err(store_io("read", &self.servers_file, source)),
        }
    }

    fn save_managed(&self, registry: &ManagedMcpToml) -> Result<(), ManagedMcpStoreError> {
        let parent = self.servers_file.parent().ok_or_else(|| {
            ConfigError::Invalid(format!(
                "managed MCP server path {} has no parent",
                self.servers_file.display()
            ))
        })?;
        secret_file::ensure_private_dir_sync(parent)
            .map_err(|source| store_io("create directory for", parent, source))?;
        let mut text = toml::to_string_pretty(registry)?;
        if !text.ends_with('\n') {
            text.push('\n');
        }
        secret_file::atomic_replace_private_file_sync(
            &self.servers_file,
            "servers.toml",
            text.as_bytes(),
        )
        .map_err(|source| store_io("replace", &self.servers_file, source))
    }
}

impl MerryConfig {
    /// Returns trusted MCP servers merged from `config.toml` and managed `servers.toml`.
    pub fn mcp_servers(&self) -> Result<Vec<McpServerConfig>, ConfigError> {
        let empty = BTreeMap::new();
        let config_servers = self.raw.mcp.as_ref().map_or(&empty, |mcp| &mcp.servers);
        let managed_path = self.paths.managed_mcp_file();
        Ok(merge_and_validate_mcp_servers(
            config_servers,
            &self.managed_mcp,
            self.paths.config_file(),
            &managed_path,
        )?
        .into_iter()
        .map(|(_, config)| config)
        .collect())
    }
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub(super) struct McpToml {
    #[serde(flatten)]
    servers: BTreeMap<String, McpServerToml>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct McpServerToml {
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
}

impl fmt::Debug for McpServerToml {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_keys: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        formatter
            .debug_struct("McpServerToml")
            .field("url", &"<redacted>")
            .field("tools", &self.tools)
            .field("header_keys", &header_keys)
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ManagedMcpToml {
    version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    servers: BTreeMap<String, McpServerToml>,
}

impl Default for ManagedMcpToml {
    fn default() -> Self {
        Self {
            version: MANAGED_MCP_VERSION,
            servers: BTreeMap::new(),
        }
    }
}

pub(super) fn parse_managed_mcp(
    text: &str,
    path: &Path,
) -> Result<BTreeMap<String, McpServerToml>, ConfigError> {
    Ok(parse_managed_mcp_toml(text, path)?.servers)
}

fn parse_managed_mcp_toml(text: &str, path: &Path) -> Result<ManagedMcpToml, ConfigError> {
    let managed = toml::from_str::<ManagedMcpToml>(text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    if managed.version != MANAGED_MCP_VERSION {
        return Err(ConfigError::Invalid(format!(
            "unsupported managed MCP config version {} at {} (expected {MANAGED_MCP_VERSION}). Fix or remove this file.",
            managed.version,
            path.display()
        )));
    }
    Ok(managed)
}

fn merge_and_validate_mcp_servers(
    config_servers: &BTreeMap<String, McpServerToml>,
    managed_servers: &BTreeMap<String, McpServerToml>,
    config_path: &Path,
    managed_path: &Path,
) -> Result<Vec<(McpServerSource, McpServerConfig)>, ConfigError> {
    if config_servers.is_empty() && managed_servers.is_empty() {
        return Ok(Vec::new());
    }
    let mut merged = BTreeMap::new();
    for (id, entry) in config_servers {
        merged.insert(id.as_str(), (McpServerSource::Config, entry));
    }
    for (id, entry) in managed_servers {
        if merged.contains_key(id.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "duplicate MCP server id {id:?} configured in both {} and {}",
                config_path.display(),
                managed_path.display()
            )));
        }
        merged.insert(id.as_str(), (McpServerSource::Managed, entry));
    }
    merged
        .into_iter()
        .map(|(id, (source, entry))| {
            let source_path = match source {
                McpServerSource::Config => config_path,
                McpServerSource::Managed => managed_path,
            };
            Ok((
                source,
                build_server_config(
                    id,
                    &entry.url,
                    entry.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                    entry.tools.as_deref(),
                    source_path,
                )?,
            ))
        })
        .collect()
}

fn build_server_config<'a>(
    id: &str,
    url: &str,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    tools: Option<&[String]>,
    source_path: &Path,
) -> Result<McpServerConfig, ConfigError> {
    let mut builder = McpServerConfig::builder(id, url);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    if let Some(tools) = tools {
        builder = builder.tools(tools.iter().cloned());
    }
    let config = builder.build();
    config.validate().map_err(|error| {
        ConfigError::Invalid(format!("mcp.{id} in {}: {error}", source_path.display()))
    })?;
    Ok(config)
}

fn store_io(operation: &'static str, path: &Path, source: io::Error) -> ManagedMcpStoreError {
    ManagedMcpStoreError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_config::validate_loaded_config;

    fn temp_xdg() -> (tempfile::TempDir, XdgPaths) {
        let temp = tempfile::tempdir().expect("tempdir");
        let p = temp.path();
        let paths =
            XdgPaths::from_parts(p.join("home"), Some(p.join("cfg")), Some(p.join("state")))
                .with_data_home(p.join("data"));
        (temp, paths)
    }

    #[test]
    fn managed_store_lifecycle_loads_without_config_redacts_debug_and_sets_private_permissions() {
        let (_temp, paths) = temp_xdg();
        let store = ManagedMcpStore::new(&paths);
        assert!(store.list_configured().unwrap().is_empty());

        // Removing when absent does not create mcp/.
        assert!(
            store
                .remove("missing")
                .unwrap_err()
                .to_string()
                .contains("not configured")
        );
        assert!(!paths.managed_mcp_dir().exists());

        let hdrs = [
            ("X-Team".to_owned(), "core".to_owned()),
            ("Authorization".to_owned(), "Bearer top-secret".to_owned()),
        ];
        let tools = [
            "resolve-library-id".to_owned(),
            "get-library-docs".to_owned(),
        ];
        let out = store
            .add(
                "context7",
                "https://mcp.example.test/mcp?token=url-secret",
                &hdrs,
                Some(&tools),
                false,
            )
            .expect("add without config.toml");
        assert_eq!(out, AddMcpServerOutcome::Added);

        let raw = fs::read_to_string(paths.managed_mcp_file()).unwrap();
        assert!(raw.starts_with("version = 1\n"), "{raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(paths.managed_mcp_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(paths.managed_mcp_file())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let loaded = MerryConfig::load_optional(&paths)
            .unwrap()
            .expect("managed mcp loads");
        let debug = format!("{loaded:?}");
        assert!(!debug.contains("top-secret"), "{debug}");
        assert!(!debug.contains("url-secret"), "{debug}");
        assert!(debug.contains("Authorization"), "{debug}");
        validate_loaded_config(Some(&loaded), &paths).unwrap();
        assert_eq!(loaded.mcp_servers().unwrap()[0].id(), "context7");

        let dup = store
            .add("context7", "https://new.example.test/mcp", &[], None, false)
            .unwrap_err();
        assert!(dup.to_string().contains("--force"), "{dup}");
        assert_eq!(
            store
                .add("context7", "https://new.example.test/mcp", &[], None, true)
                .unwrap(),
            AddMcpServerOutcome::Updated
        );
        let listed = store.list_configured().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].url.as_str(), listed[0].source),
            ("https://new.example.test/mcp", McpServerSource::Managed)
        );
        assert!(listed[0].header_names.is_empty());

        store.remove("context7").unwrap();
        assert!(store.list_configured().unwrap().is_empty());
        assert!(
            store
                .remove("context7")
                .unwrap_err()
                .to_string()
                .contains("not configured")
        );
    }

    #[test]
    fn managed_mcp_merges_with_config_and_fails_closed_on_conflicts() {
        let (_temp, paths) = temp_xdg();
        fs::create_dir_all(paths.config_dir()).unwrap();
        fs::write(
            paths.config_file(),
            "[mcp.alpha]\nurl = \"https://alpha.example.test/mcp?tok=cfg-url-sec\"\nheaders = { Authorization = \"Bearer cfg-secret\" }\n",
        )
        .unwrap();

        let store = ManagedMcpStore::new(&paths);
        let cfg_path = paths.config_file().display().to_string();
        let mcp_path = paths.managed_mcp_file().display().to_string();
        assert!(
            store
                .add("alpha", "https://x.test/mcp", &[], None, true)
                .unwrap_err()
                .to_string()
                .contains(&cfg_path)
        );
        assert!(
            !paths.managed_mcp_dir().exists(),
            "rejected config.toml shadow must not create mcp/"
        );

        store
            .add("beta", "https://beta.example.test/mcp", &[], None, false)
            .unwrap();

        let listed = store.list_configured().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|s| (s.id.as_str(), s.source, s.header_names.as_slice()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "alpha",
                    McpServerSource::Config,
                    &["Authorization".to_owned()][..]
                ),
                ("beta", McpServerSource::Managed, &[][..]),
            ]
        );
        assert!(!format!("{listed:?}").contains("cfg-secret"));
        let loaded = MerryConfig::load_optional(&paths).unwrap().unwrap();
        assert!(!format!("{loaded:?}").contains("cfg-secret"));
        assert!(!format!("{loaded:?}").contains("cfg-url-sec"));
        assert_eq!(
            loaded
                .mcp_servers()
                .unwrap()
                .iter()
                .map(McpServerConfig::id)
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );

        assert!(
            store
                .remove("alpha")
                .unwrap_err()
                .to_string()
                .contains(&cfg_path)
        );

        fs::write(
            paths.managed_mcp_file(),
            "version = 1\n[servers.alpha]\nurl = \"https://dup.test/mcp\"\n",
        )
        .unwrap();
        for err in [
            MerryConfig::load_optional(&paths)
                .unwrap()
                .unwrap()
                .mcp_servers()
                .unwrap_err()
                .to_string(),
            store.list_configured().unwrap_err().to_string(),
        ] {
            assert!(err.contains(&cfg_path) && err.contains(&mcp_path), "{err}");
        }
        store.remove("alpha").expect("remove resolves duplicate");
    }

    #[test]
    fn managed_mcp_rejects_invalid_schema_and_server_configs() {
        let (_temp, paths) = temp_xdg();
        let store = ManagedMcpStore::new(&paths);
        let mcp_path = paths.managed_mcp_file().display().to_string();

        let assert_invalid = |url: &str,
                              hdrs: &[(&str, &str)],
                              tools: Option<&[&str]>,
                              expected: &str,
                              secret: &str| {
            let hdrs: Vec<_> = hdrs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            let tools: Option<Vec<_>> = tools.map(|t| t.iter().map(|s| (*s).to_owned()).collect());
            let err = store
                .add("srv", url, &hdrs, tools.as_deref(), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected) && err.contains(&mcp_path), "{err}");
            assert!(!err.contains(secret), "secret leaked in error: {err}");
        };
        assert_invalid(
            "https://user:sec@example.test/mcp",
            &[],
            None,
            "userinfo",
            "sec",
        );
        assert_invalid(
            " https://example.test/mcp?sec-ws ",
            &[],
            None,
            "whitespace",
            "sec-ws",
        );
        assert_invalid(
            "https://example.test/mcp\x1b[31m?sec-esc",
            &[],
            None,
            "control",
            "sec-esc",
        );
        assert_invalid(
            "https://example.test/mcp",
            &[("Mcp-Session-Id", "sec-val")],
            None,
            "transport-owned",
            "sec-val",
        );
        assert_invalid(
            "https://example.test/mcp",
            &[("Authorization", "sec-1"), ("Authorization", "sec-2")],
            None,
            "duplicate",
            "sec-",
        );
        assert_invalid(
            "https://example.test/mcp",
            &[("Authorization", "sec-1"), ("authorization", "sec-2")],
            None,
            "duplicate",
            "sec-",
        );
        assert_invalid(
            "https://example.test/mcp",
            &[],
            Some(&["   "]),
            "mcp.srv",
            "___",
        );
        assert!(
            !paths.managed_mcp_dir().exists(),
            "invalid adds must not create mcp/"
        );

        fs::create_dir_all(paths.managed_mcp_dir()).unwrap();
        for (bad_toml, expected) in [
            ("version = 2\n", "unsupported managed MCP config version 2"),
            (
                "[servers.x]\nurl = \"https://example.test/mcp\"\n",
                "version",
            ),
            ("version = 1\nextra = true\n", "unknown field"),
        ] {
            fs::write(paths.managed_mcp_file(), bad_toml).unwrap();
            let err = MerryConfig::load_optional(&paths).unwrap_err().to_string();
            assert!(err.contains(expected), "{bad_toml} => {err}");
        }
    }
}
