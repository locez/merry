mod support;

use std::{io::Write, process::Stdio};
use support::mock_chat::{MockChatServer, sse_text_stop, sse_tool_call};
use support::{merry_without_openai_env_and_xdg, write_managed_providers, write_xdg_config};

/// Config that resolves a provider without reaching one: session selection and
/// resume run before the first model call, so an offline endpoint is enough.
const OFFLINE_PROVIDER_DEFAULT_CONFIG: &str = "\
[providers.default]
provider = \"openai-compatible\"
model = \"offline-model\"
";

const OFFLINE_MANAGED_PROVIDERS: &str = "\
version = 1

[providers.openai-compatible]
type = \"openai-compatible\"
protocol = \"responses\"
base_url = \"http://127.0.0.1:9/v1\"
api_key_file = \"secrets/openai.key\"
";

fn write_offline_provider_config(temp: &tempfile::TempDir, extra_user_config: &str) {
    write_xdg_config(
        temp,
        &format!("{OFFLINE_PROVIDER_DEFAULT_CONFIG}{extra_user_config}"),
    );
    write_managed_providers(
        temp,
        OFFLINE_MANAGED_PROVIDERS,
        &[("openai.key", "sk-offline-not-used\n")],
    );
}

#[test]
fn mcp_outage_warns_on_stderr_but_reaches_the_runtime_and_preserves_jsonl_output() {
    let temp = tempfile::tempdir().unwrap();
    write_offline_provider_config(
        &temp,
        "\n[providers.retry]\nenabled = false\n[mcp.offline]\nurl = 'http://127.0.0.1:9/mcp'\n",
    );
    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--events-jsonl",
            "--session-id",
            "mcp-outage",
            "continue without MCP",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Warning: MCP offline:"), "{stderr}");
    assert!(stderr.contains("Merry continues"), "{stderr}");
    let events = support::parse_jsonl(&output.stdout);
    assert!(
        events.iter().any(|event| event["type"] == "step_started"),
        "{events:?}"
    );
    let journal = std::fs::read_to_string(session_state_path(&temp, "mcp-outage")).unwrap();
    let commit: serde_json::Value = serde_json::from_str(
        journal
            .lines()
            .rev()
            .find(|line| !line.is_empty())
            .expect("journal has a commit"),
    )
    .unwrap();
    assert!(
        commit["state"].get("external_tool_catalog").is_none(),
        "external_tool_catalog must not be persisted into journal.jsonl"
    );
}

#[test]
fn run_refuses_a_whitespace_only_stdin_task_before_emitting_events() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_offline_provider_config(&temp, "");

    let mut child = merry_without_openai_env_and_xdg(&temp)
        .args(["--sandbox", "off", "run", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("merry run should start");
    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(b"  \n\t")
        .expect("whitespace task should write");

    let output = child.wait_with_output().expect("merry run should finish");

    assert_eq!(
        output.status.code(),
        Some(2),
        "a whitespace-only stdin task should be a usage error"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("the task read from stdin is empty"),
        "the refusal should explain that the stdin task was empty: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a run rejected before startup should not emit runtime events"
    );
}

#[test]
fn run_refuses_a_session_id_that_would_escape_the_session_store() {
    let temp = tempfile::tempdir().expect("tempdir should be created");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--session-id",
            "../escape",
            "a task",
        ])
        .output()
        .expect("merry run should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "an unsafe session id should be a usage error"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("--session-id"),
        "the refusal should name the flag that was wrong: {stderr}"
    );
}

#[test]
fn run_refuses_to_both_start_and_resume_a_session() {
    let temp = tempfile::tempdir().expect("tempdir should be created");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--session-id",
            "one",
            "--resume",
            "two",
            "a task",
        ])
        .output()
        .expect("merry run should run");

    assert!(
        !output.status.success(),
        "starting and resuming one run should be refused"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("--session-id") && stderr.contains("--resume"),
        "the refusal should name both flags: {stderr}"
    );
}

#[test]
fn run_reports_an_unknown_resume_id_without_starting_a_session() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_offline_provider_config(&temp, "");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--resume",
            "never-existed",
            "a task",
        ])
        .output()
        .expect("merry run should run");

    assert!(
        !output.status.success(),
        "resuming a session that was never saved should fail"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("could not resume session never-existed"),
        "the failure should name the session that could not be resumed: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a run that never started should not emit runtime events"
    );
}

/// `journal.jsonl` under the store layout `XDG_DATA_HOME` selects.
fn session_state_path(temp: &tempfile::TempDir, session_id: &str) -> std::path::PathBuf {
    temp.path()
        .join("data/merry/sessions")
        .join(session_id)
        .join("journal.jsonl")
}

fn session_metadata_path(temp: &tempfile::TempDir, session_id: &str) -> std::path::PathBuf {
    temp.path()
        .join("data/merry/sessions")
        .join(session_id)
        .join("meta.json")
}

#[test]
fn a_headless_run_writes_picker_metadata_with_headless_origin() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_offline_provider_config(&temp, "");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--session-id",
            "picker-visible",
            "a task",
        ])
        .output()
        .expect("merry run should run");
    assert!(
        !output.status.success(),
        "the offline provider should fail the run"
    );

    let metadata_path = session_metadata_path(&temp, "picker-visible");
    let metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&metadata_path).expect("headless metadata should be written"),
    )
    .expect("headless metadata should be valid JSON");
    assert_eq!(metadata["headless"], true);
    assert_eq!(metadata["session_id"], "picker-visible");
    assert!(metadata.get("title").is_none(), "{metadata}");
    assert_eq!(
        metadata["topic"], "a task",
        "when the topic call cannot reach a model, the list label is the first user line: {metadata}"
    );
}

#[test]
fn run_refuses_a_session_id_that_already_has_saved_state() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_offline_provider_config(&temp, "");
    let state_path = session_state_path(&temp, "taken");
    std::fs::create_dir_all(state_path.parent().expect("state path has a session dir"))
        .expect("session dir should be created");
    std::fs::write(&state_path, b"existing state").expect("existing state should be written");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args(["--sandbox", "off", "run", "--session-id", "taken", "a task"])
        .output()
        .expect("merry run should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "reusing a saved session id should be a usage error"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        stderr.contains("--resume taken"),
        "the refusal should point at the way to continue the session: {stderr}"
    );
    assert_eq!(
        std::fs::read(&state_path).expect("saved state should still be readable"),
        b"existing state",
        "a refused run must not replace the saved session"
    );
    assert!(
        output.stdout.is_empty(),
        "a run refused before startup should not emit runtime events"
    );
}

#[test]
fn a_saved_run_blocks_reusing_its_session_id_but_not_resuming_it() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_offline_provider_config(&temp, "");

    let first = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--session-id",
            "saved-once",
            "a task",
        ])
        .output()
        .expect("merry run should run");
    assert!(
        !first.status.success(),
        "the offline provider should fail the first run"
    );
    let state_path = session_state_path(&temp, "saved-once");
    assert!(
        state_path.exists(),
        "a settled run should save its session state"
    );
    let saved = std::fs::read(&state_path).expect("saved state should be readable");

    let reused = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--session-id",
            "saved-once",
            "another task",
        ])
        .output()
        .expect("merry run should run");
    assert_eq!(
        reused.status.code(),
        Some(2),
        "a second run must not take over the saved session id"
    );
    assert_eq!(
        std::fs::read(&state_path).expect("saved state should still be readable"),
        saved,
        "the refused run must leave the saved session byte-identical"
    );

    let resumed = merry_without_openai_env_and_xdg(&temp)
        .args([
            "--sandbox",
            "off",
            "run",
            "--resume",
            "saved-once",
            "another task",
        ])
        .output()
        .expect("merry run should run");
    let resumed_stderr = String::from_utf8(resumed.stderr).expect("stderr should be utf-8");
    assert!(
        !resumed_stderr.contains("already has saved state"),
        "--resume is the supported way to continue a saved session: {resumed_stderr}"
    );
}

#[test]
fn run_uses_managed_provider_and_tui_preferences_without_providers_default() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    // No [providers.default] in config.toml: matches TUI Settings workflow.
    write_xdg_config(&temp, "[providers.retry]\nenabled = false\n");
    write_managed_providers(
        &temp,
        OFFLINE_MANAGED_PROVIDERS,
        &[("openai.key", "sk-offline-not-used\n")],
    );
    let settings_dir = temp.path().join("data/merry/settings");
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("tui-preferences.toml"),
        r#"
version = 4
provider = "openai-compatible"

[provider_states.openai-compatible]
model = "pref-selected-model"

[provider_states.openai-compatible.models.pref-selected-model]
reasoning_effort = "high"

[permissions]
sandbox = "off"
"#,
    )
    .expect("preferences should write");

    // Note: `--sandbox` is intentionally omitted here to prove `merry run`
    // inherits `permissions.sandbox = "off"` from `tui-preferences.toml` and
    // skips the workspace trust prompt when host mode is selected there.
    let output = merry_without_openai_env_and_xdg(&temp)
        .args([
            "run",
            "--events-jsonl",
            "--session-id",
            "from-preferences",
            "check status",
        ])
        .output()
        .expect("merry run should run");

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        !stderr.contains("[providers.default] is required"),
        "merry run must resolve from managed providers + preferences without [providers.default]: {stderr}"
    );
    let events = support::parse_jsonl(&output.stdout);
    assert!(
        events.iter().any(|event| event["type"] == "step_started"),
        "run should reach runtime step: {events:?}"
    );
    let result_event = events
        .iter()
        .find(|event| event["type"] == "agent_loop_result")
        .expect("JSONL should emit agent_loop_result");
    assert_eq!(result_event["session_id"], "from-preferences");

    let metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(session_metadata_path(&temp, "from-preferences"))
            .expect("metadata should be written"),
    )
    .expect("valid metadata JSON");
    assert_eq!(metadata["model"], "pref-selected-model");
    assert_eq!(metadata["reasoning_effort"], "high");
}

#[test]
fn run_works_with_inline_merry_env_provider_and_scrubs_secret_from_child_process() {
    let server = MockChatServer::start(|index, body| {
        if body.contains("check env isolation")
            && body.contains("\"tools\"")
            && !body.contains("call-env-check")
        {
            sse_tool_call(
                "call-env-check",
                "run_process",
                serde_json::json!({
                    "command": "printf 'ENV_KEY=%s' \"${MERRY_API_KEY:-<scrubbed>}\"",
                    "cwd": null
                }),
            )
        } else if body.contains("call-env-check") {
            sse_text_stop(index, "verified secret isolation")
        } else {
            sse_text_stop(index, "Env provider isolation test")
        }
    });

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let workspace = temp.path().join("custom-work");
    std::fs::create_dir_all(&workspace).expect("workspace dir");

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-inline-env-secret")
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "env-inline-model")
        .env("MERRY_REASONING_EFFORT", "medium")
        .args([
            "--sandbox",
            "off",
            "--always-approve",
            "run",
            "--cwd",
            workspace.to_str().expect("utf8 path"),
            "--max-turns",
            "4",
            "--events-jsonl",
            "--session-id",
            "from-env",
            "check env isolation",
        ])
        .output()
        .expect("merry run should run");

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        output.status.success(),
        "merry run with inline env provider should succeed: stderr={stderr}"
    );
    assert!(
        !stderr.contains("sk-inline-env-secret"),
        "secret must never appear in stderr"
    );
    let events = support::parse_jsonl(&output.stdout);
    let result_event = events
        .iter()
        .find(|event| event["type"] == "agent_loop_result")
        .expect("JSONL should emit agent_loop_result");
    assert_eq!(result_event["status"], "completed");
    assert_eq!(result_event["session_id"], "from-env");
    assert_eq!(result_event["final_output"], "verified secret isolation");
    assert!(
        result_event.get("usage").is_some(),
        "JSONL agent_loop_result should include usage: {result_event}"
    );

    let requests = server.finish();
    assert!(
        requests.len() >= 2,
        "expected at least 2 model requests, got {}",
        requests.len()
    );
    assert!(
        requests.iter().all(|(headers, _)| {
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-inline-env-secret")
        }),
        "every provider HTTP request should carry MERRY_API_KEY"
    );
    let turn2 = requests
        .iter()
        .find(|(_, body)| body.contains("call-env-check"))
        .expect("second coding turn should carry tool result");
    assert!(
        turn2.1.contains("ENV_KEY=<scrubbed>"),
        "child process run_process must not observe MERRY_API_KEY: {}",
        turn2.1
    );
    assert!(
        !turn2.1.contains("sk-inline-env-secret"),
        "child process tool output must never leak MERRY_API_KEY"
    );

    let metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(session_metadata_path(&temp, "from-env"))
            .expect("metadata should be written"),
    )
    .expect("valid metadata JSON");
    assert_eq!(metadata["model"], "env-inline-model");
    assert_eq!(metadata["reasoning_effort"], "medium");
    assert_eq!(
        metadata["workspace_root"],
        workspace
            .canonicalize()
            .expect("canonical workspace")
            .to_str()
            .expect("utf8 workspace")
    );
}

#[test]
fn run_no_preferences_ignores_persisted_tui_preferences() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    write_xdg_config(&temp, "[providers.retry]\nenabled = false\n");
    write_managed_providers(
        &temp,
        r#"
version = 1

[providers.first]
default_model = "first-model"
type = "openai-compatible"
protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
api_key_file = "secrets/first.key"

[providers.second]
default_model = "second-model"
type = "openai-compatible"
protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
api_key_file = "secrets/second.key"
"#,
        &[("first.key", "sk-1\n"), ("second.key", "sk-2\n")],
    );
    let settings_dir = temp.path().join("data/merry/settings");
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("tui-preferences.toml"),
        "version = 4\nprovider = \"first\"\n",
    )
    .expect("write preferences");

    let output = merry_without_openai_env_and_xdg(&temp)
        .args(["--sandbox", "off", "run", "--no-preferences", "check task"])
        .output()
        .expect("merry run should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "ignoring tui-preferences.toml with two providers and no default must fail as usage error"
    );
    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        stderr.contains("No active provider is selected"),
        "expected ambiguous provider error when preferences are ignored: {stderr}"
    );
}

#[test]
fn run_denies_reading_merry_api_key_file_through_read_file_tool() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let workspace = temp.path().join("work");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    // Place the key file inside the workspace to prove extra_denied_paths blocks
    // reading it even inside an otherwise readable workspace.
    let key_file = workspace.join("secret.key");
    std::fs::write(&key_file, "sk-file-secret-value\n").expect("write secret file");

    let server = MockChatServer::start(|index, body| {
        if body.contains("try reading key file")
            && body.contains("\"tools\"")
            && !body.contains("call-read-secret")
        {
            sse_tool_call(
                "call-read-secret",
                "read_file",
                serde_json::json!({ "path": "secret.key" }),
            )
        } else if body.contains("call-read-secret") {
            sse_text_stop(index, "read blocked as expected")
        } else {
            sse_text_stop(index, "Secret file denial test")
        }
    });

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY_FILE", &key_file)
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "env-file-model")
        .args([
            "--sandbox",
            "off",
            "--permission-mode",
            "ask",
            "run",
            "--cwd",
            workspace.to_str().expect("utf8 path"),
            "--events-jsonl",
            "try reading key file",
        ])
        .output()
        .expect("merry run should run");

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        output.status.success(),
        "merry run should complete even when read_file is denied: {stderr}"
    );
    let requests = server.finish();
    let turn2 = requests
        .iter()
        .find(|(_, body)| body.contains("call-read-secret"))
        .expect("second turn should include denied tool result");
    assert!(
        !turn2.1.contains("sk-file-secret-value"),
        "MERRY_API_KEY_FILE contents must never leak through read_file: {}",
        turn2.1
    );
}

#[cfg(unix)]
#[test]
fn run_rejects_global_agents_symlink_to_merry_api_key_file_without_config_toml() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    let key_file = temp.path().join("env-secret.key");
    std::fs::write(&key_file, "sk-must-not-leak\n").expect("write secret file");
    let config_dir = temp.path().join("config/merry");
    std::fs::create_dir_all(&config_dir).expect("mkdir config dir");
    symlink(&key_file, config_dir.join("AGENTS.md")).expect("symlink AGENTS.md to key file");

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY_FILE", &key_file)
        .args([
            "--sandbox",
            "off",
            "run",
            "--cwd",
            workspace.to_str().expect("utf8 path"),
            "hello",
        ])
        .output()
        .expect("merry run should execute");

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    assert!(
        !output.status.success(),
        "merry run must fail fast when AGENTS.md symlinks to MERRY_API_KEY_FILE"
    );
    assert!(
        stderr.contains("denied path"),
        "stderr should report denied path: {stderr}"
    );
    assert!(
        !stderr.contains("sk-must-not-leak"),
        "stderr must never leak secret contents: {stderr}"
    );
}

#[test]
fn cmd_works_with_inline_merry_env_provider_and_scrubs_secret_when_executing() {
    let server = MockChatServer::start(|index, body| {
        if body.contains("print env check") && !body.contains("call-cmd-plan") {
            sse_tool_call(
                "call-cmd-plan",
                merry::FINAL_OUTPUT_TOOL_NAME,
                serde_json::json!({
                    "shell_command": "printf 'CMD_KEY=%s' \"${MERRY_API_KEY:-<scrubbed>}\"",
                    "notes": [],
                    "cautions": []
                }),
            )
        } else {
            sse_text_stop(index, "unused")
        }
    });

    let temp = tempfile::tempdir().expect("tempdir should be created");
    let mut child = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-cmd-env-secret")
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "cmd-env-model")
        .args(["cmd", "print env check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("merry cmd should spawn");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(b"y\n")
        .expect("write confirmation");
    let output = child.wait_with_output().expect("merry cmd should finish");

    let stderr = String::from_utf8(output.stderr).expect("stderr utf8");
    let stdout = String::from_utf8(output.stdout).expect("stdout utf8");
    assert!(
        output.status.success(),
        "merry cmd with inline env provider should succeed: stderr={stderr}"
    );
    assert!(
        stdout.contains("CMD_KEY=<scrubbed>"),
        "merry cmd shell execution must scrub MERRY_API_KEY: stdout={stdout}"
    );
    assert!(
        !stdout.contains("sk-cmd-env-secret") && !stderr.contains("sk-cmd-env-secret"),
        "secret must never leak into cmd output"
    );
    let requests = server.finish();
    assert!(
        requests.iter().all(|(headers, _)| {
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-cmd-env-secret")
        }),
        "merry cmd should send MERRY_API_KEY to provider"
    );
}

#[test]
fn run_rejects_invalid_max_turns_and_output_schema() {
    let temp = tempfile::tempdir().expect("tempdir should be created");
    let bad_schema = temp.path().join("bad-schema.json");
    std::fs::write(&bad_schema, "{not valid json").expect("write bad schema");

    let zero_turns = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-inline")
        .env("MERRY_MODEL", "gpt-test")
        .args(["--sandbox", "off", "run", "--max-turns", "0", "task"])
        .output()
        .expect("merry run should run");
    assert_eq!(zero_turns.status.code(), Some(2));
    assert!(
        String::from_utf8(zero_turns.stderr)
            .unwrap()
            .contains("--max-turns")
    );

    let invalid_schema = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-inline")
        .env("MERRY_MODEL", "gpt-test")
        .args([
            "--sandbox",
            "off",
            "run",
            "--output-schema",
            bad_schema.to_str().unwrap(),
            "task",
        ])
        .output()
        .expect("merry run should run");
    assert_eq!(invalid_schema.status.code(), Some(2));
    assert!(
        String::from_utf8(invalid_schema.stderr)
            .unwrap()
            .contains("--output-schema")
    );
}

#[test]
fn run_rejects_unknown_flags_before_invoking_model() {
    let server = MockChatServer::start(|index, _body| sse_text_stop(index, "should not run"));
    let temp = tempfile::tempdir().expect("tempdir should be created");

    for flag in ["--totally-invalid-flag-s10", "-z"] {
        let output = merry_without_openai_env_and_xdg(&temp)
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .env("MERRY_API_KEY", "sk-inline-test")
            .env("MERRY_BASE_URL", server.base_url())
            .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
            .env("MERRY_MODEL", "mock-model")
            .args(["run", flag])
            .stdin(Stdio::null())
            .output()
            .expect("merry run should execute");

        assert_eq!(
            output.status.code(),
            Some(2),
            "unknown flag `{flag}` should exit with code 2"
        );
        assert!(
            output.stdout.is_empty(),
            "unknown flag `{flag}` should not write stdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            !output.stderr.contains(&0x1b),
            "stderr for unknown flag `{flag}` must contain 0 ANSI escape bytes: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
        assert!(
            stderr.contains(&format!("unexpected argument '{flag}' found")),
            "stderr should report unexpected argument `{flag}`: {stderr}"
        );
        assert!(
            stderr.contains("Usage: merry run"),
            "stderr should include run usage hint: {stderr}"
        );
        assert!(
            stderr.contains(&format!("-- {flag}")),
            "stderr should include double-dash tip for `{flag}`: {stderr}"
        );
    }

    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "unknown flags must fail fast before invoking the model, got {} requests",
        requests.len()
    );
}

#[test]
fn run_accepts_literal_hyphen_task_after_double_dash() {
    let server = MockChatServer::start(|index, _body| sse_text_stop(index, "literal task ok"));
    let temp = tempfile::tempdir().expect("tempdir should be created");

    let output = merry_without_openai_env_and_xdg(&temp)
        .env("MERRY_API_KEY", "sk-inline-test")
        .env("MERRY_BASE_URL", server.base_url())
        .env("MERRY_PROVIDER_PROTOCOL", "chat_completions")
        .env("MERRY_MODEL", "mock-model")
        .args(["--sandbox", "off", "run", "--", "--literal-task"])
        .stdin(Stdio::null())
        .output()
        .expect("merry run with -- should execute");

    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(
        output.status.success(),
        "merry run -- --literal-task should succeed: stderr={stderr}"
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf-8");
    assert!(
        stdout.contains("literal task ok"),
        "stdout should contain model reply: {stdout}"
    );

    let requests = server.finish();
    assert!(!requests.is_empty(), "expected at least 1 model request");
    assert!(
        requests
            .iter()
            .any(|(_, body)| body.contains("--literal-task")),
        "model request should receive `--literal-task` as task text: {requests:?}"
    );
}
