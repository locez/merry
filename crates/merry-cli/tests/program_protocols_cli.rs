#![cfg(unix)]

mod support;

use support::merry_without_openai_env_and_xdg;
use support::mock_chat::{MockChatServer, sse_text_stop, sse_tool_call};

#[test]
fn run_isolates_osc7577_token_from_child_processes_and_suppresses_osc_on_non_tty() {
    let server = MockChatServer::start(|index, body| {
        if body.contains("check osc7577 isolation")
            && body.contains("\"tools\"")
            && !body.contains("call-osc7577-check")
        {
            sse_tool_call(
                "call-osc7577-check",
                "run_process",
                serde_json::json!({
                    "command": "printf 'TOKEN=%s' \"${OSC7577_TOKEN:-<scrubbed>}\"",
                    "cwd": null
                }),
            )
        } else if body.contains("call-osc7577-check") {
            sse_text_stop(index, "osc7577 ok")
        } else {
            sse_text_stop(index, "OSC test")
        }
    });

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let workspace = temp.path().join("work");
    std::fs::create_dir_all(&workspace).expect("workspace dir");

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-osc-test")
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "osc-model")
        .env("OSC7577_TOKEN", "secret-pty-token-12345")
        .args([
            "--sandbox",
            "off",
            "--always-approve",
            "run",
            "--cwd",
            workspace.to_str().expect("utf8 path"),
            "--session-id",
            "osc-e2e",
            "check osc7577 isolation",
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
    assert!(
        !stdout.contains("\x1b]7577;") && !stderr.contains("\x1b]7577;"),
        "headless run must not emit OSC 7577 auto-resume sequences"
    );

    let requests = server.finish();
    let turn2 = requests
        .iter()
        .find(|(_, body)| body.contains("call-osc7577-check"))
        .expect("second turn should include run_process output");
    assert!(
        turn2.1.contains("TOKEN=<scrubbed>"),
        "child process must not inherit OSC7577_TOKEN: {}",
        turn2.1
    );
}
