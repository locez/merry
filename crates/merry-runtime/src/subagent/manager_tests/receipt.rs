use super::*;
use crate::{
    SubagentCommandSummary, SubagentToolStatusView,
    subagent::{
        PersistedSubagentRecord, completion_notification_text,
        receipt::{
            MAX_COMMAND_BYTES, MAX_COMMANDS_RUN, MAX_FAILED_TAIL_BYTES, MAX_RECEIPT_BYTES,
            compress_single_line_command, extract_failed_tail, finalize_commands_run,
            format_notification_receipt,
        },
    },
};
use merry_core::ErrorInfo;
use schemars::Schema;
use serde_json::{Value, json};

struct ScriptedToolExecutor {
    outcomes: Arc<StdMutex<VecDeque<ToolExecutionOutcome>>>,
}

impl ScriptedToolExecutor {
    fn new(outcomes: Vec<ToolExecutionOutcome>) -> Self {
        Self {
            outcomes: Arc::new(StdMutex::new(outcomes.into())),
        }
    }
}

impl ToolExecutor for ScriptedToolExecutor {
    fn execute<'a>(
        &'a self,
        _call: PendingToolCall,
        _ctx: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        let outcome = self
            .outcomes
            .lock()
            .expect("scripted outcomes lock")
            .pop_front()
            .expect("expected scripted tool outcome");
        Box::pin(async move { Ok(outcome) })
    }
}

fn scripted_tool(name: &str, outcomes: Vec<ToolExecutionOutcome>) -> RegisteredTool {
    let schema = Schema::try_from(json!({ "type": "object" })).expect("schema");
    let spec = ToolSpec::new(
        ToolName::new(name).expect("valid tool name"),
        "Scripted test tool",
        ToolInputSchema::new(schema).expect("valid input schema"),
    )
    .expect("valid tool spec");
    RegisteredTool::read_only(spec, Arc::new(ScriptedToolExecutor::new(outcomes)))
}

fn process_action_outcome(
    command: &str,
    status_wire: Value,
    ok: bool,
    wait_timed_out_secs: Option<u64>,
    stdout: &str,
    stderr: &str,
) -> ToolExecutionOutcome {
    let mut doc = json!({
        "kind": "process_action",
        "ok": ok,
        "status": status_wire,
        "stdout": { "text": stdout, "bytes": stdout.len(), "truncated": false, "utf8": true },
        "stderr": { "text": stderr, "bytes": stderr.len(), "truncated": false, "utf8": true },
        "intent": { "summary": command, "command": command, "cwd": null },
    });
    if let Some(secs) = wait_timed_out_secs {
        doc["wait_timed_out_secs"] = json!(secs);
    }
    let body = doc.to_string();
    if ok {
        ToolExecutionOutcome::succeeded_json(body)
    } else {
        ToolExecutionOutcome::failed_json(
            body,
            ErrorInfo::new("process_action_failed", "command exited non-zero").expect("valid"),
        )
    }
}

#[test]
fn utf8_multibyte_caps_hold_for_command_tail_and_total_2kib_receipt() {
    // 1. Multi-line heredoc command with 3-byte CJK and 4-byte emoji compresses to single line <= 160 B.
    let heredoc = format!(
        "cat <<'EOF'\n{}\n{}\nEOF",
        "测试中文命令🦀".repeat(25),
        "第二行内容".repeat(20)
    );
    let compressed = compress_single_line_command(&heredoc);
    assert!(
        compressed.len() <= MAX_COMMAND_BYTES,
        "command len {} > {MAX_COMMAND_BYTES}",
        compressed.len()
    );
    assert!(!compressed.contains('\n') && !compressed.contains('\r'));
    assert!(compressed.ends_with("..."));
    assert!(compressed.starts_with("cat <<'EOF'"));

    // 2. Multi-byte failed tail truncates from tail safely to <= 256 B.
    let big_stderr = format!("prefix-ignored\n{}最终错误定位🦀", "日志噪音🔥".repeat(80));
    let tail = extract_failed_tail("stdout context", &big_stderr).expect("non-empty tail");
    assert!(
        tail.len() <= MAX_FAILED_TAIL_BYTES,
        "tail len {} > {MAX_FAILED_TAIL_BYTES}",
        tail.len()
    );
    assert!(tail.starts_with("..."));
    assert!(tail.ends_with("最终错误定位🦀"));
    assert!(!tail.contains('\n'));

    // 3. Adversarial 10 multi-byte commands + 256B tail + 60 changed_paths stay <= 2 KiB.
    let mut commands: Vec<SubagentCommandSummary> = (0..10)
        .map(|idx| SubagentCommandSummary {
            command: format!("cmd-{idx} {}", "多字节参数🦀".repeat(20)),
            exit_code: Some(if idx == 4 || idx == 8 { 101 } else { 0 }),
            timed_out: false,
            background: false,
            status: None,
            tail: Some(format!("err-{idx} {}", "错误详情🔥".repeat(50))),
        })
        .collect();
    finalize_commands_run(&mut commands);
    assert!(commands.len() <= MAX_COMMANDS_RUN);
    for cmd in &commands {
        assert!(cmd.command.len() <= MAX_COMMAND_BYTES);
    }
    let json_bytes = serde_json::to_string(&commands).expect("json").len();
    assert!(
        json_bytes <= MAX_RECEIPT_BYTES,
        "commands_run JSON {json_bytes} B > {MAX_RECEIPT_BYTES} B"
    );
    // Only the last failed command (cmd-8) may carry `tail`.
    let tailed: Vec<&str> = commands
        .iter()
        .filter(|c| c.tail.is_some())
        .map(|c| c.command.as_str())
        .collect();
    assert_eq!(tailed.len(), 1);
    assert!(tailed[0].starts_with("cmd-8"));
    assert!(
        commands
            .iter()
            .find(|c| c.tail.is_some())
            .and_then(|c| c.tail.as_deref())
            .expect("tail")
            .len()
            <= MAX_FAILED_TAIL_BYTES
    );

    let mut status = SubagentStatusView::completed(
        SubagentId::new("agent-1").expect("id"),
        SubagentTaskId::new("task-1").expect("task"),
        "child completed",
        (0..60)
            .map(|i| format!("crates/merry-runtime/src/deep/path_{i}_中文.rs"))
            .collect(),
    );
    status.commands_run = commands;
    status.failed_tool_calls = 3;
    status.active_children = 2;
    let rendered = format_notification_receipt(&status);
    assert!(
        rendered.len() <= MAX_RECEIPT_BYTES,
        "notification receipt {} B > {MAX_RECEIPT_BYTES} B:\n{rendered}",
        rendered.len()
    );
    assert!(rendered.contains("failed_tool_calls: 3"));
    assert!(rendered.contains("active_children: 2"));
    assert!(rendered.contains("changed_paths:"));
    assert!(rendered.contains("commands_run:"));
}

#[tokio::test(flavor = "current_thread")]
async fn child_receipt_projects_commands_background_vs_timeout_and_failed_tool_calls() {
    // Use a custom tool name ("custom_shell_tool") to prove projection recognizes
    // `"kind": "process_action"` envelopes without hardcoding `"run_process"`.
    let mut process_outcomes = Vec::new();
    for idx in 1..=7 {
        process_outcomes.push(process_action_outcome(
            &format!("echo step-{idx}"),
            json!({"kind": "exited", "code": 0}),
            true,
            None,
            &format!("ok {idx}\n"),
            "",
        ));
    }
    // #8: first failure (tail should be cleared once #10 fails later)
    process_outcomes.push(process_action_outcome(
        "cargo check --first-fail",
        json!({"kind": "exited", "code": 1}),
        false,
        None,
        "",
        "older failure tail should be cleared\n",
    ));
    // #9: explicit background (Running && wait_timed_out_secs: None)
    process_outcomes.push(process_action_outcome(
        "npm run dev",
        json!({"kind": "running"}),
        true,
        None,
        "listening on 3000\n",
        "",
    ));
    // #10: second (latest) failure -> keeps tail
    process_outcomes.push(process_action_outcome(
        "cargo test -p merry-runtime",
        json!({"kind": "exited", "code": 101}),
        false,
        None,
        "test foo ... FAILED\n",
        "assertion `left == right` failed\n",
    ));
    // #11: foreground wait timeout-to-background (Running && wait_timed_out_secs: Some(30))
    process_outcomes.push(process_action_outcome(
        "cargo build --workspace",
        json!({"kind": "running"}),
        true,
        Some(30),
        "Compiling merry...\n",
        "",
    ));

    let failing_non_process = ToolExecutionOutcome::failed_json(
        json!({"ok": false, "tool": "probe_tool", "error": "bad input"}).to_string(),
        ErrorInfo::new("probe_failed", "probe failed").expect("valid"),
    );

    let mut turns: Vec<Vec<Result<ModelEvent, ModelError>>> = (0..11)
        .map(|i| {
            vec![Ok(tool_call_event(
                &format!("proc-{i}"),
                "custom_shell_tool",
                json!({}),
            ))]
        })
        .collect();
    turns.push(vec![Ok(tool_call_event(
        "probe-fail-1",
        "probe_tool",
        json!({}),
    ))]);
    turns.push(vec![Ok(text_event("Finished investigation."))]);

    let provider = Arc::new(FakeModelProvider::new_turns(turns));
    let factory = Arc::new(
        ProviderChildFactory::new(provider)
            .with_tool(scripted_tool("custom_shell_tool", process_outcomes))
            .with_tool(scripted_tool("probe_tool", vec![failing_non_process])),
    );
    let manager = SubagentManager::new(
        SessionId::new("receipt-e2e-parent").expect("id"),
        SubagentConfig::default(),
        factory,
    );

    let (_, status) = spawn_and_wait_one(
        &manager,
        SubagentTaskSpec::new("Run diagnostic commands.", Some(20)).expect("valid"),
    )
    .await;

    assert_eq!(status.status, SubagentStatusLabel::Completed);
    // 2 failed process commands + 1 failed non-process tool = 3
    assert_eq!(status.failed_tool_calls, 3);
    // 11 process commands executed -> capped to latest 8 (steps 4..=7, #8..=#11)
    assert_eq!(status.commands_run.len(), MAX_COMMANDS_RUN);
    assert_eq!(status.commands_run[0].command, "echo step-4");

    let first_fail = &status.commands_run[4];
    assert_eq!(first_fail.command, "cargo check --first-fail");
    assert_eq!(first_fail.exit_code, Some(1));
    assert_eq!(
        first_fail.tail, None,
        "earlier failed command must not retain tail"
    );

    let explicit_bg = &status.commands_run[5];
    assert_eq!(explicit_bg.command, "npm run dev");
    assert_eq!(explicit_bg.exit_code, None);
    assert!(explicit_bg.background);
    assert!(!explicit_bg.timed_out);

    let latest_fail = &status.commands_run[6];
    assert_eq!(latest_fail.command, "cargo test -p merry-runtime");
    assert_eq!(latest_fail.exit_code, Some(101));
    let tail = latest_fail
        .tail
        .as_deref()
        .expect("last failed command keeps tail");
    assert!(tail.contains("assertion `left == right` failed"));

    let timed_out_bg = &status.commands_run[7];
    assert_eq!(timed_out_bg.command, "cargo build --workspace");
    assert_eq!(timed_out_bg.exit_code, None);
    assert!(timed_out_bg.timed_out);
    assert!(!timed_out_bg.background);

    // Check slim SubagentToolStatusView projection and notification formatting.
    let tool_view = SubagentToolStatusView::from(status.clone());
    let tool_json = serde_json::to_value(&tool_view).expect("tool view serializes");
    assert_eq!(tool_json["failed_tool_calls"], json!(3));
    assert_eq!(
        tool_json["commands_run"].as_array().map(Vec::len),
        Some(MAX_COMMANDS_RUN)
    );
    assert!(
        tool_json.get("model").is_none(),
        "completed status must omit model"
    );
    assert!(
        tool_json.get("active_children").is_none(),
        "zero active_children must be omitted"
    );

    let notification = completion_notification_text(std::slice::from_ref(&status));
    assert!(notification.contains("[background] npm run dev"));
    assert!(notification.contains("[timed_out] cargo build --workspace"));
    assert!(notification.contains("[exit 101] cargo test -p merry-runtime"));
    assert!(notification.contains("tail: "));
    assert!(notification.contains("failed_tool_calls: 3"));
    assert!(!notification.contains("active_children:"));
    assert!(!notification.contains("model:"));
    assert!(!notification.contains("turns_used"));
    assert!(!notification.contains("elapsed_ms"));

    // PersistedSubagentRecord round-trips commands_run & failed_tool_calls, while
    // legacy records omitting them continue to deserialize cleanly.
    let managed = {
        let state = manager.inner.state.lock().await;
        state.agents.values().next().expect("managed child").clone()
    };
    let persisted = PersistedSubagentRecord::from_managed(&managed);
    assert_eq!(persisted.failed_tool_calls, 3);
    assert_eq!(persisted.commands_run.len(), MAX_COMMANDS_RUN);
    let mut persisted_json = serde_json::to_value(&persisted).expect("to_value");
    let decoded: PersistedSubagentRecord =
        serde_json::from_value(persisted_json.clone()).expect("roundtrip");
    assert_eq!(decoded, persisted);

    let obj = persisted_json.as_object_mut().expect("object");
    obj.remove("commands_run");
    obj.remove("failed_tool_calls");
    let legacy: PersistedSubagentRecord =
        serde_json::from_value(persisted_json).expect("legacy without receipt fields");
    assert!(legacy.commands_run.is_empty());
    assert_eq!(legacy.failed_tool_calls, 0);

    manager.shutdown().await;
}

#[test]
fn conditional_decision_context_emits_active_children_and_error_model_only_when_relevant() {
    let mut completed = SubagentStatusView::completed(
        SubagentId::new("agent-1").expect("id"),
        SubagentTaskId::new("task-1").expect("task"),
        "child completed",
        Vec::new(),
    );
    completed.model = Some("claude-sonnet-4.5".to_owned());
    completed.turns_used = 9;
    completed.elapsed_ms = 5_000;

    let mut failed = completed.clone();
    failed.agent_id = SubagentId::new("agent-2").expect("id");
    failed.task_id = SubagentTaskId::new("task-2").expect("task");
    failed.status = SubagentStatusLabel::Failed;
    failed.model = Some("gpt-5-mini".to_owned());
    failed.active_children = 2;
    failed.diagnostics = Some(ErrorInfo::new("provider_error", "upstream 503").expect("valid"));

    let mut cancelled = completed.clone();
    cancelled.agent_id = SubagentId::new("agent-3").expect("id");
    cancelled.status = SubagentStatusLabel::Cancelled;
    cancelled.model = Some("gpt-5-mini".to_owned());

    let completed_tool = serde_json::to_value(SubagentToolStatusView::from(completed.clone()))
        .expect("serialize completed");
    assert!(completed_tool.get("model").is_none());
    assert!(completed_tool.get("active_children").is_none());
    assert!(completed_tool.get("failed_tool_calls").is_none());

    let failed_tool = serde_json::to_value(SubagentToolStatusView::from(failed.clone()))
        .expect("serialize failed");
    assert_eq!(failed_tool["model"], json!("gpt-5-mini"));
    assert_eq!(failed_tool["active_children"], json!(2));

    let cancelled_tool =
        serde_json::to_value(SubagentToolStatusView::from(cancelled)).expect("serialize cancelled");
    assert!(cancelled_tool.get("model").is_none());

    let notif_completed = completion_notification_text(&[completed]);
    assert!(!notif_completed.contains("model:"));
    assert!(!notif_completed.contains("claude-sonnet-4.5"));
    assert!(!notif_completed.contains("active_children:"));
    assert!(!notif_completed.contains("turns_used"));
    assert!(!notif_completed.contains("elapsed_ms"));
    assert!(!notif_completed.contains("failed_tool_calls:"));

    let notif_failed = completion_notification_text(&[failed]);
    assert!(notif_failed.contains("model: gpt-5-mini\n"));
    assert!(notif_failed.contains("active_children: 2\n"));
}

#[test]
fn command_summary_prefers_non_blank_tail_text_and_falls_back_to_head_text() {
    use crate::subagent::receipt::command_summary_from_tool_output;
    use merry_core::ToolOutput;

    let with_tail = ToolOutput::json(
        json!({
            "kind": "process_action",
            "ok": false,
            "status": { "kind": "exited", "code": 1 },
            "stdout": {
                "text": "compiling 100 crates...\n",
                "tail_text": "test result: FAILED. 1 failed\n",
                "truncated": true
            },
            "stderr": {
                "text": "warning: unused\n",
                "tail_text": "error[E0425]: cannot find value `x`\n",
                "truncated": true
            },
            "intent": { "summary": "cargo test", "command": "cargo test" }
        })
        .to_string(),
    );
    let summary = command_summary_from_tool_output(&with_tail, None).expect("summary");
    let tail = summary.tail.as_deref().expect("failed tail");
    assert!(
        tail.contains("error[E0425]: cannot find value `x`"),
        "{tail}"
    );
    assert!(tail.contains("test result: FAILED"), "{tail}");
    assert!(!tail.contains("warning: unused"), "{tail}");

    let blank_tail = ToolOutput::json(
        json!({
            "kind": "process_action",
            "ok": false,
            "status": { "kind": "exited", "code": 1 },
            "stdout": { "text": "", "tail_text": "   \n", "truncated": true },
            "stderr": { "text": "head failure message\n", "tail_text": "  \n", "truncated": true },
            "intent": { "summary": "cargo check", "command": "cargo check" }
        })
        .to_string(),
    );
    let fallback = command_summary_from_tool_output(&blank_tail, None).expect("fallback summary");
    assert_eq!(fallback.tail.as_deref(), Some("head failure message"));
}
