#![cfg(unix)]

mod support;

use std::os::unix::fs::PermissionsExt;
use support::merry_without_openai_env_and_xdg;
use support::mock_chat::{MockChatServer, sse_text_stop, sse_tool_call};

#[test]
fn run_reports_herdr_lifecycle_and_isolates_herdr_env_from_child_processes() {
    let server = MockChatServer::start(|index, body| {
        if body.contains("check herdr isolation")
            && body.contains("\"tools\"")
            && !body.contains("call-herdr-check")
        {
            sse_tool_call(
                "call-herdr-check",
                "run_process",
                serde_json::json!({
                    "command": "printf 'HERDR=%s/%s' \"${HERDR_ENV:-<scrubbed>}\" \"${HERDR_PANE_ID:-<scrubbed>}\"",
                    "cwd": null
                }),
            )
        } else if body.contains("call-herdr-check") {
            sse_text_stop(index, "herdr ok")
        } else {
            sse_text_stop(index, "Herdr test")
        }
    });

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let workspace = temp.path().join("work");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let log_path = temp.path().join("herdr-e2e.log");
    let bin_path = temp.path().join("fake-herdr.sh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
        log_path.display()
    );
    std::fs::write(&bin_path, script).expect("write fake herdr");
    let mut perms = std::fs::metadata(&bin_path)
        .expect("metadata")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin_path, perms).expect("chmod");

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-herdr-test")
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "herdr-model")
        .env("HERDR_ENV", "1")
        .env("HERDR_PANE_ID", "pane-e2e")
        .env("HERDR_BIN_PATH", &bin_path)
        .env("HERDR_SOCKET_PATH", temp.path().join("herdr.sock"))
        .args([
            "--sandbox",
            "off",
            "--always-approve",
            "run",
            "--cwd",
            workspace.to_str().expect("utf8 path"),
            "--session-id",
            "herdr-e2e",
            "check herdr isolation",
        ])
        .output()
        .expect("merry run should finish");
    let stdout = String::from_utf8(output.stdout).expect("stdout utf8");
    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(output.status.success(), "merry run failed: {stderr}");
    assert!(
        !stdout.contains("\x1b]7501;") && !stderr.contains("\x1b]7501;"),
        "non-TTY headless run must not leak OSC 7501 sequences"
    );

    let requests = server.finish();
    let turn2 = requests
        .iter()
        .find(|(_, body)| body.contains("call-herdr-check"))
        .expect("second turn should include run_process output");
    assert!(
        turn2.1.contains("HERDR=<scrubbed>/<scrubbed>"),
        "child process must not inherit HERDR_* variables: {}",
        turn2.1
    );

    let log = std::fs::read_to_string(&log_path).expect("herdr log should exist");
    let lines = log.lines().collect::<Vec<_>>();
    assert!(
        lines.iter().any(|line| {
            line.starts_with("pane report-agent-session pane-e2e --source merry --agent merry")
                && line.contains("--agent-session-id herdr-e2e")
                && !line.contains(" -- merry")
        }),
        "expected headless session report without auto-replay resume command:\n{log}"
    );
    assert!(
        lines
            .last()
            .is_some_and(|line| line.starts_with("pane release-agent pane-e2e --source merry")),
        "expected release-agent as final report:\n{log}"
    );
}
