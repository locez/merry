use super::{Cli, CliCommand, cmd_usage};
use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
use crate::config::CliDefaults;
use crate::workspace_trust::TrustWorkspace;
use clap::Parser;

#[test]
fn parses_no_subcommand_as_tui_entrypoint() {
    let cli = Cli::try_parse_from(["merry"]).expect("root args should parse");

    assert!(cli.command.is_none());
    assert_eq!(cli.sandbox_mode(), SandboxMode::default());
    assert_eq!(cli.permission_mode(), PermissionMode::Auto);
    assert_eq!(cli.auto_fallback(), AutoFallback::Ask);
}

#[test]
fn trust_workspace_flag_parses_yes_and_no() {
    let yes = Cli::try_parse_from(["merry", "--trust-workspace", "yes"]).expect("yes parses");
    let no = Cli::try_parse_from(["merry", "--trust-workspace", "no", "run", "task"])
        .expect("no parses");

    assert_eq!(yes.trust_workspace(), Some(TrustWorkspace::Yes));
    assert_eq!(no.trust_workspace(), Some(TrustWorkspace::No));
    assert!(Cli::try_parse_from(["merry", "--trust-workspace", "maybe"]).is_err());
}

#[test]
fn sandbox_off_selects_host_execution() {
    let tui = Cli::try_parse_from(["merry", "--sandbox", "off"]).expect("root args parse");
    let run =
        Cli::try_parse_from(["merry", "--sandbox", "off", "run", "task"]).expect("run parses");

    assert_eq!(tui.sandbox_mode(), SandboxMode::Off);
    assert_eq!(run.sandbox_mode(), SandboxMode::Off);
    assert_eq!(tui.permission_mode(), PermissionMode::Auto);
    assert_eq!(run.permission_mode(), PermissionMode::Auto);
}

#[test]
fn permission_mode_flag_parses_every_mode() {
    for (value, mode) in [
        ("auto", PermissionMode::Auto),
        ("ask", PermissionMode::Ask),
        ("always-approve", PermissionMode::AlwaysApprove),
        ("deny", PermissionMode::Deny),
    ] {
        let cli = Cli::try_parse_from(["merry", "--permission-mode", value, "run", "task"])
            .unwrap_or_else(|error| panic!("--permission-mode {value} should parse: {error}"));
        assert_eq!(cli.permission_mode(), mode, "{value}");
    }
    assert!(Cli::try_parse_from(["merry", "--permission-mode", "model_then_human"]).is_err());
    assert!(Cli::try_parse_from(["merry", "--approval-policy", "none"]).is_err());
    assert!(Cli::try_parse_from(["merry", "--no-sandbox"]).is_err());
}

#[test]
fn always_approve_is_independent_from_sandbox_off() {
    let cli = Cli::try_parse_from([
        "merry",
        "--sandbox",
        "off",
        "--always-approve",
        "run",
        "task",
    ])
    .expect("open run parses");

    assert_eq!(cli.sandbox_mode(), SandboxMode::Off);
    assert_eq!(cli.permission_mode(), PermissionMode::AlwaysApprove);
}

#[test]
fn auto_fallback_flag_is_rejected_outside_auto() {
    let error = Cli::try_parse_from([
        "merry",
        "--permission-mode",
        "ask",
        "--auto-fallback",
        "deny",
    ])
    .expect("flags parse before defaults");
    let mut cli = error;
    let failure = cli
        .apply_defaults(CliDefaults::default())
        .expect_err("fallback does not apply to ask");
    assert!(failure.contains("auto_fallback"), "{failure}");
}

#[test]
fn configured_sandbox_applies_when_the_command_line_omits_one() {
    let mut cli = Cli::try_parse_from(["merry", "run", "task"]).expect("run parses");
    cli.apply_defaults(CliDefaults::new(
        Some(SandboxMode::Off),
        Some(PermissionMode::Ask),
        None,
    ))
    .expect("defaults apply");
    assert_eq!(cli.sandbox_mode(), SandboxMode::Off);
    assert_eq!(cli.permission_mode(), PermissionMode::Ask);
}

#[test]
fn command_line_sandbox_replaces_the_configured_mode() {
    let mut cli =
        Cli::try_parse_from(["merry", "--sandbox", "workspace", "run", "task"]).expect("parses");
    cli.apply_defaults(CliDefaults::new(Some(SandboxMode::Off), None, None))
        .expect("defaults apply");
    assert_eq!(cli.sandbox_mode(), SandboxMode::Workspace);
    assert_eq!(cli.permission_mode(), PermissionMode::Auto);
}

#[test]
fn completions_subcommand_parses_every_shell_without_touching_the_sandbox() {
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let cli = Cli::try_parse_from(["merry", "completions", shell])
            .unwrap_or_else(|error| panic!("completions {shell} should parse: {error}"));
        assert!(
            matches!(cli.command, Some(CliCommand::Completions(_))),
            "{shell}"
        );
        assert!(!cli.is_product_surface(), "{shell}");
    }

    assert!(Cli::try_parse_from(["merry", "completions"]).is_err());
    assert!(Cli::try_parse_from(["merry", "completions", "tcsh"]).is_err());
}

#[test]
fn existing_subcommands_still_parse_after_tui_entrypoint() {
    let resume = Cli::try_parse_from(["merry", "resume"]).expect("resume parses");
    assert!(matches!(
        resume.command,
        Some(CliCommand::Resume(ref args)) if args.session_id.is_none()
    ));

    let resume_direct =
        Cli::try_parse_from(["merry", "resume", "sess-42"]).expect("direct resume parses");
    assert!(matches!(
        resume_direct.command,
        Some(CliCommand::Resume(ref args)) if args.session_id.as_deref() == Some("sess-42")
    ));

    let run = Cli::try_parse_from(["merry", "run", "fix the test"]).expect("run parses");
    assert!(matches!(run.command, Some(CliCommand::Run(_))));

    let cmd = Cli::try_parse_from(["merry", "cmd", "list files"]).expect("cmd parses");
    assert!(matches!(cmd.command, Some(CliCommand::Cmd(_))));

    let update = Cli::try_parse_from(["merry", "update"]).expect("update parses");
    assert!(!update.is_product_surface());
    match update.command {
        Some(CliCommand::Update(args)) => {
            assert!(!args.check);
            assert!(args.version.is_none());
            assert!(!args.force);
        }
        other => panic!("expected Update subcommand, got {other:?}"),
    }

    let update_flags = Cli::try_parse_from([
        "merry",
        "update",
        "--check",
        "--version",
        "v0.2.0",
        "--force",
    ])
    .expect("update with flags parses");
    match update_flags.command {
        Some(CliCommand::Update(args)) => {
            assert!(args.check);
            assert_eq!(args.version.as_deref(), Some("v0.2.0"));
            assert!(args.force);
        }
        other => panic!("expected Update subcommand, got {other:?}"),
    }

    let version_err = Cli::try_parse_from(["merry", "--version"])
        .expect_err("--version should trigger clap DisplayVersion");
    assert_eq!(version_err.kind(), clap::error::ErrorKind::DisplayVersion);
    assert!(
        version_err.to_string().contains(env!("CARGO_PKG_VERSION")),
        "{version_err}"
    );
}

#[test]
fn parses_run_task() {
    let cli = Cli::try_parse_from(["merry", "run", "fix the failing test"])
        .expect("run args should parse");

    match cli.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task.as_deref(), Some("fix the failing test"));
            assert!(!args.events_jsonl);
        }
        _ => panic!("expected run command"),
    }
}

#[test]
fn parses_run_events_jsonl() {
    let cli = Cli::try_parse_from(["merry", "run", "--events-jsonl", "fix the failing test"])
        .expect("run args should parse");

    match cli.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task.as_deref(), Some("fix the failing test"));
            assert!(args.events_jsonl);
        }
        _ => panic!("expected run command"),
    }
}

#[test]
fn parses_run_attach_without_task() {
    let cli = Cli::try_parse_from(["merry", "run", "--attach", "a.png", "--attach", "b.pdf"])
        .expect("run --attach without task should parse");
    match cli.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task, None);
            assert_eq!(args.attach.len(), 2);
        }
        _ => panic!("expected run command"),
    }
}

#[test]
fn run_rejects_unknown_flags() {
    for argv in [
        &["merry", "run", "--totally-invalid-flag-s10"][..],
        &["merry", "run", "-z"][..],
        &["merry", "run", "--events-jsonl", "--unknown-flag", "task"][..],
        &[
            "merry",
            "run",
            "--attach",
            "a.png",
            "--totally-invalid-flag-s10",
        ][..],
    ] {
        let error = Cli::try_parse_from(argv)
            .expect_err(&format!("unknown flag in {argv:?} should be rejected"));
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "argv={argv:?}, error={error}"
        );
    }
}

#[test]
fn run_accepts_hyphen_prefixed_task_after_double_dash() {
    let long = Cli::try_parse_from(["merry", "run", "--", "--literal-prompt"])
        .expect("run -- --literal-prompt should parse");
    match long.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task.as_deref(), Some("--literal-prompt"));
        }
        _ => panic!("expected run command"),
    }

    let short = Cli::try_parse_from(["merry", "run", "--events-jsonl", "--", "-something"])
        .expect("run --events-jsonl -- -something should parse");
    match short.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert!(args.events_jsonl);
            assert_eq!(args.task.as_deref(), Some("-something"));
        }
        _ => panic!("expected run command"),
    }
}

#[test]
fn run_still_accepts_stdin_dash_without_double_dash() {
    let plain = Cli::try_parse_from(["merry", "run", "-"]).expect("run - should parse");
    match plain.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task.as_deref(), Some("-"));
            assert!(!args.events_jsonl);
        }
        _ => panic!("expected run command"),
    }

    let with_flag = Cli::try_parse_from(["merry", "run", "--events-jsonl", "-"])
        .expect("run --events-jsonl - should parse");
    match with_flag.command.expect("command should be present") {
        CliCommand::Run(args) => {
            assert_eq!(args.task.as_deref(), Some("-"));
            assert!(args.events_jsonl);
        }
        _ => panic!("expected run command"),
    }
}

#[test]
fn parses_cmd_request_defaults() {
    let cli = Cli::try_parse_from(["merry", "cmd", "find all TypeScript tests"])
        .expect("cmd args should parse");

    match cli.command.expect("command should be present") {
        CliCommand::Cmd(args) => {
            assert_eq!(args.request, "find all TypeScript tests");
            assert!(!args.json);
            assert!(!args.no_prompt);
        }
        _ => panic!("expected cmd command"),
    }
}

#[test]
fn parses_cmd_json_and_no_prompt() {
    let cli = Cli::try_parse_from([
        "merry",
        "cmd",
        "--json",
        "--no-prompt",
        "find all TypeScript tests",
    ])
    .expect("cmd args should parse");

    match cli.command.expect("command should be present") {
        CliCommand::Cmd(args) => {
            assert_eq!(args.request, "find all TypeScript tests");
            assert!(args.json);
            assert!(args.no_prompt);
        }
        _ => panic!("expected cmd command"),
    }
}

#[test]
fn cmd_usage_renders_cmd_help() {
    let usage = cmd_usage();

    assert!(usage.contains("Usage: merry cmd"));
    assert!(usage.contains("--no-prompt"));
}

#[test]
fn rejects_removed_debug_subcommand() {
    assert!(Cli::try_parse_from(["merry", "debug"]).is_err());
}

#[test]
fn cli_value_enum_spellings_match_tui_config_spellings() {
    use super::{CliAutoFallback, CliPermissionMode, CliSandboxMode};
    use crate::coding::{AutoFallback, PermissionMode, SandboxMode};
    use clap::ValueEnum;

    for mode in CliSandboxMode::value_variants() {
        let cli_name = mode
            .to_possible_value()
            .expect("sandbox variant has value")
            .get_name()
            .to_owned();
        let converted = SandboxMode::from(*mode);
        assert_eq!(cli_name, converted.as_str());
        let parsed: SandboxMode =
            serde_json::from_value(serde_json::Value::String(cli_name)).expect("serde parse");
        assert_eq!(parsed, converted);
    }

    for mode in CliPermissionMode::value_variants() {
        let cli_name = mode
            .to_possible_value()
            .expect("permission variant has value")
            .get_name()
            .to_owned();
        let converted = PermissionMode::from(*mode);
        assert_eq!(cli_name, converted.as_str());
        let parsed: PermissionMode =
            serde_json::from_value(serde_json::Value::String(cli_name)).expect("serde parse");
        assert_eq!(parsed, converted);
    }

    for fallback in CliAutoFallback::value_variants() {
        let cli_name = fallback
            .to_possible_value()
            .expect("fallback variant has value")
            .get_name()
            .to_owned();
        let converted = AutoFallback::from(*fallback);
        assert_eq!(cli_name, converted.as_str());
        let parsed: AutoFallback =
            serde_json::from_value(serde_json::Value::String(cli_name)).expect("serde parse");
        assert_eq!(parsed, converted);
    }
}

#[test]
fn osc7577_tui_argv_round_trips_through_cli_parser() {
    use crate::coding::{AutoFallback, PermissionMode, SandboxMode};

    let session_id = merry::events::SessionId::new("sess-123").expect("valid session id");
    let flags = super::ExplicitCliFlags {
        sandbox: Some(SandboxMode::Off),
        permission_mode: Some(PermissionMode::Auto),
        auto_fallback: Some(AutoFallback::Deny),
    };

    let launch_argv = merry_app::program_resume::build_tui_launch_argv(flags);
    let parsed_launch = Cli::try_parse_from(&launch_argv).expect("launch argv should parse");
    assert_eq!(parsed_launch.sandbox_mode(), SandboxMode::Off);
    assert_eq!(parsed_launch.permission_mode(), PermissionMode::Auto);
    assert_eq!(parsed_launch.auto_fallback(), AutoFallback::Deny);
    assert!(parsed_launch.command.is_none());

    let resume_argv = merry_app::program_resume::build_tui_resume_argv(flags, &session_id);
    let parsed = Cli::try_parse_from(&resume_argv).expect("resume argv should parse cleanly");
    assert_eq!(parsed.sandbox_mode(), SandboxMode::Off);
    assert_eq!(parsed.permission_mode(), PermissionMode::Auto);
    assert_eq!(parsed.auto_fallback(), AutoFallback::Deny);
    match parsed.command {
        Some(CliCommand::Resume(args)) => {
            assert_eq!(args.session_id.as_deref(), Some("sess-123"));
        }
        other => panic!("expected Resume subcommand, got {other:?}"),
    }
}
