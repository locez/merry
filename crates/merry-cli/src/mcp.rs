//! Synchronous `merry mcp {add,list,remove}` CLI commands for managing trusted
//! remote HTTP MCP servers.

use crate::{cli, cli_exit::CliExit};
use merry_app::config::{AddMcpServerOutcome, ConfiguredMcpServer, ManagedMcpStore, XdgPaths};
use std::{fmt, io};

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) command: McpCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub(crate) enum McpCommand {
    /// Add or update a managed HTTP MCP server
    Add(AddArgs),
    /// List configured MCP servers from config.toml and managed storage
    List,
    /// Remove a managed HTTP MCP server
    Remove(RemoveArgs),
}

#[derive(Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct AddArgs {
    #[arg(value_name = "ID", help = "Unique server identifier")]
    pub(crate) id: String,

    #[arg(value_name = "URL", help = "Streamable HTTP(S) MCP endpoint URL")]
    pub(crate) url: String,

    #[arg(
        short = 'H',
        long = "header",
        value_name = "NAME: VALUE",
        action = clap::ArgAction::Append,
        help = "Static HTTP header sent to the MCP server (repeatable)"
    )]
    pub(crate) headers: Vec<String>,

    #[arg(
        long = "tool",
        value_name = "NAME",
        action = clap::ArgAction::Append,
        help = "Restrict discovery and execution to this raw MCP tool name (repeatable)"
    )]
    pub(crate) tools: Vec<String>,

    #[arg(
        long,
        help = "Overwrite an existing server with the same ID in managed storage"
    )]
    pub(crate) force: bool,
}

impl fmt::Debug for AddArgs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AddArgs")
            .field("id", &self.id)
            .field("url", &"<redacted>")
            .field("headers_count", &self.headers.len())
            .field("tools", &self.tools)
            .field("force", &self.force)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct RemoveArgs {
    #[arg(value_name = "ID", help = "Managed MCP server identifier to remove")]
    pub(crate) id: String,
}

pub(crate) fn run_cli(args: &Args) -> CliExit {
    match XdgPaths::from_env() {
        Ok(paths) => execute_mcp_command(args, &paths, &mut io::stdout().lock()),
        Err(error) => CliExit::Unexpected(error.to_string()),
    }
}

pub(crate) fn execute_mcp_command<W: io::Write>(
    args: &Args,
    paths: &XdgPaths,
    stdout: &mut W,
) -> CliExit {
    let store = ManagedMcpStore::new(paths);
    let output = match &args.command {
        McpCommand::Add(add) => {
            let headers = match parse_headers(&add.headers) {
                Ok(headers) => headers,
                Err(message) => {
                    return CliExit::Usage {
                        message,
                        usage: cli::mcp_add_usage(),
                    };
                }
            };
            let tools = (!add.tools.is_empty()).then_some(add.tools.as_slice());
            store
                .add(&add.id, &add.url, &headers, tools, add.force)
                .map(|outcome| {
                    let verb = match outcome {
                        AddMcpServerOutcome::Added => "Added",
                        AddMcpServerOutcome::Updated => "Updated",
                    };
                    format!(
                        "{verb} MCP server {:?} (takes effect on new sessions).",
                        add.id
                    )
                })
                .map_err(|error| error.to_string())
        }
        McpCommand::List => store
            .list_configured()
            .map(|servers| format_server_list(&servers))
            .map_err(|error| error.to_string()),
        McpCommand::Remove(remove) => store
            .remove(&remove.id)
            .map(|()| {
                format!(
                    "Removed MCP server {:?} (takes effect on new sessions).",
                    remove.id
                )
            })
            .map_err(|error| error.to_string()),
    };
    match output {
        Ok(text) => match writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
            Ok(()) => CliExit::Success,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => CliExit::Success,
            Err(error) => CliExit::Unexpected(error.to_string()),
        },
        Err(message) => CliExit::Unexpected(message),
    }
}

fn parse_headers(raw_headers: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut parsed = Vec::with_capacity(raw_headers.len());
    for raw in raw_headers {
        let Some((raw_name, raw_value)) = raw.split_once(':') else {
            return Err(
                "invalid --header value: expected \"Name: Value\" (missing ':')".to_owned(),
            );
        };
        let name = raw_name.trim_matches([' ', '\t']);
        if name.is_empty() {
            return Err("invalid --header value: header name must not be blank".to_owned());
        }
        parsed.push((
            name.to_owned(),
            raw_value.trim_matches([' ', '\t']).to_owned(),
        ));
    }
    Ok(parsed)
}

fn format_server_list(servers: &[ConfiguredMcpServer]) -> String {
    if servers.is_empty() {
        return "No MCP servers configured.".to_owned();
    }
    servers
        .iter()
        .map(|server| {
            let mut lines = vec![
                format!("{} ({})", server.id, server.source.as_str()),
                format!("  URL:     {}", server.url),
            ];
            if !server.header_names.is_empty() {
                lines.push(format!("  Headers: {}", server.header_names.join(", ")));
            }
            if let Some(tools) = &server.tools {
                let value = if tools.is_empty() {
                    "(none)".to_owned()
                } else {
                    tools.join(", ")
                };
                lines.push(format!("  Tools:   {value}"));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CliCommand};
    use clap::Parser;
    use std::fs;

    fn temp_xdg() -> (tempfile::TempDir, XdgPaths) {
        let temp = tempfile::tempdir().expect("tempdir");
        let p = temp.path();
        let paths =
            XdgPaths::from_parts(p.join("home"), Some(p.join("cfg")), Some(p.join("state")))
                .with_data_home(p.join("data"));
        (temp, paths)
    }

    fn run_mcp(paths: &XdgPaths, argv: &[&str]) -> (CliExit, String) {
        let cli = Cli::try_parse_from(argv).expect("cli argv should parse");
        assert!(!cli.is_product_surface());
        let Some(CliCommand::Mcp(args)) = cli.command else {
            panic!("expected Mcp subcommand");
        };
        let mut out = Vec::new();
        let exit = execute_mcp_command(&args, paths, &mut out);
        (exit, String::from_utf8(out).expect("utf-8 output"))
    }

    #[test]
    fn parse_headers_trims_ows_only_and_usage_errors_redact_secrets() {
        let parsed = parse_headers(&[
            " \tAuthorization\t : Bearer tok:with:colons ".to_owned(),
            "X-Empty:".to_owned(),
            "X-Crlf: val\r\n".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                ("Authorization".into(), "Bearer tok:with:colons".into()),
                ("X-Empty".into(), String::new()),
                ("X-Crlf".into(), "val\r\n".into()),
            ]
        );

        let (_temp, paths) = temp_xdg();
        for (raw, expected, secret) in [
            ("sk-no-colon", "missing ':'", "sk-no-colon"),
            ("   : secret-val", "blank", "secret-val"),
        ] {
            let (exit, _) = run_mcp(
                &paths,
                &[
                    "merry",
                    "mcp",
                    "add",
                    "srv",
                    "https://example.test/mcp",
                    "-H",
                    raw,
                ],
            );
            let CliExit::Usage { message, usage } = exit else {
                panic!("expected CliExit::Usage for {raw:?}");
            };
            assert!(
                message.contains(expected) && !message.contains(secret),
                "{message}"
            );
            assert!(usage.contains("Usage: merry mcp add"), "{usage}");
        }

        // Control chars in header values, duplicate headers, and URL whitespace/ESC are rejected.
        for (argv, expected, secret) in [
            (
                &[
                    "merry",
                    "mcp",
                    "add",
                    "srv",
                    "https://example.test/mcp",
                    "-H",
                    "X-Secret: val\r\n",
                ][..],
                "header value",
                "val\r\n",
            ),
            (
                &[
                    "merry",
                    "mcp",
                    "add",
                    "srv",
                    "https://example.test/mcp",
                    "-H",
                    "Authorization: s1",
                    "-H",
                    "authorization: s2",
                ][..],
                "duplicate",
                "s1",
            ),
            (
                &[
                    "merry",
                    "mcp",
                    "add",
                    "srv",
                    "https://example.test/mcp\x1b[31m?tok=esc-secret",
                ][..],
                "control",
                "esc-secret",
            ),
        ] {
            let (exit, _) = run_mcp(&paths, argv);
            let CliExit::Unexpected(msg) = exit else {
                panic!("expected CliExit::Unexpected for {argv:?}");
            };
            assert!(msg.contains(expected) && !msg.contains(secret), "{msg}");
        }
    }

    #[test]
    fn add_args_debug_redacts_headers_and_url() {
        let cli = Cli::try_parse_from([
            "merry",
            "mcp",
            "add",
            "ctx",
            "https://example.test/mcp?token=url-secret",
            "-H",
            "Authorization: Bearer hdr-secret",
        ])
        .unwrap();
        let debug = format!("{cli:?}");
        assert!(!debug.contains("url-secret"), "{debug}");
        assert!(!debug.contains("hdr-secret"), "{debug}");
        assert!(debug.contains("headers_count: 1"), "{debug}");
    }

    #[test]
    fn mcp_cli_add_list_redacts_secrets_and_remove_workflow() {
        let (_temp, paths) = temp_xdg();
        let (exit, out) = run_mcp(&paths, &["merry", "mcp", "list"]);
        assert!(matches!(exit, CliExit::Success));
        assert_eq!(out.trim(), "No MCP servers configured.");

        let (exit, out) = run_mcp(
            &paths,
            &[
                "merry",
                "mcp",
                "add",
                "context7",
                "https://mcp.example.test/mcp",
                "-H",
                "Authorization: Bearer super-secret-managed",
                "--header",
                "X-Team: core",
                "--tool",
                "resolve-library-id",
                "--tool",
                "get-library-docs",
            ],
        );
        assert!(matches!(exit, CliExit::Success));
        assert!(
            out.contains("Added MCP server \"context7\"") && !out.contains("super-secret-managed"),
            "{out}"
        );

        let (exit, out) = run_mcp(&paths, &["merry", "mcp", "list"]);
        assert!(matches!(exit, CliExit::Success));
        for needle in [
            "context7 (managed)",
            "https://mcp.example.test/mcp",
            "Headers: Authorization, X-Team",
            "Tools:   resolve-library-id, get-library-docs",
        ] {
            assert!(out.contains(needle), "missing {needle:?} in:\n{out}");
        }
        assert!(!out.contains("super-secret-managed"), "{out}");

        let (exit, _) = run_mcp(
            &paths,
            &[
                "merry",
                "mcp",
                "add",
                "context7",
                "https://new.example.test/mcp",
            ],
        );
        assert!(matches!(exit, CliExit::Unexpected(ref msg) if msg.contains("--force")));
        let (exit, out) = run_mcp(
            &paths,
            &[
                "merry",
                "mcp",
                "add",
                "context7",
                "https://new.example.test/mcp",
                "--force",
            ],
        );
        assert!(matches!(exit, CliExit::Success));
        assert!(out.contains("Updated MCP server \"context7\""), "{out}");

        fs::create_dir_all(paths.config_dir()).unwrap();
        fs::write(
            paths.config_file(),
            "[mcp.alpha]\nurl = \"https://alpha.example.test/mcp\"\nheaders = { X-Api-Key = \"super-secret-config\" }\n",
        )
        .unwrap();

        let (exit, out) = run_mcp(&paths, &["merry", "mcp", "list"]);
        assert!(matches!(exit, CliExit::Success));
        assert!(
            out.find("alpha (config)").unwrap() < out.find("context7 (managed)").unwrap(),
            "{out}"
        );
        assert!(
            out.contains("Headers: X-Api-Key") && !out.contains("super-secret-config"),
            "{out}"
        );

        let (exit, _) = run_mcp(
            &paths,
            &[
                "merry",
                "mcp",
                "add",
                "alpha",
                "https://x.test/mcp",
                "--force",
            ],
        );
        assert!(matches!(exit, CliExit::Unexpected(ref msg) if msg.contains("config.toml")));
        let (exit, _) = run_mcp(&paths, &["merry", "mcp", "remove", "alpha"]);
        assert!(matches!(exit, CliExit::Unexpected(ref msg) if msg.contains("config.toml")));

        let (exit, out) = run_mcp(&paths, &["merry", "mcp", "remove", "context7"]);
        assert!(matches!(exit, CliExit::Success));
        assert!(out.contains("Removed MCP server \"context7\""), "{out}");
        let (exit, _) = run_mcp(&paths, &["merry", "mcp", "remove", "missing"]);
        assert!(matches!(exit, CliExit::Unexpected(ref msg) if msg.contains("not configured")));
    }
}
