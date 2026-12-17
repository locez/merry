use crate::{
    RuntimeError,
    process::stable_process_input_fingerprint,
    runtime::tests::support::{
        common::capture_traces_for,
        process::{FakeProcessRunner, ProcessProposingToolExecutor},
        tool_helpers::{
            event_kind_names_for_tool_execution, policy_tool_spec,
            register_policy_pending_registered_tool_with_builder, resolved_artifact_json,
            resolved_tool_result,
        },
    },
    tool::{RegisteredTool, ToolActionKind, ToolExecutionContext},
};
use serde_json::json;
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_requires_explicit_shell_runner_opt_in() {
    let executor =
        ProcessProposingToolExecutor::with_argv(["bash", "-lc", "rg ProcessRunner | wc -l"]);
    let runner = FakeProcessRunner::succeeding();
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_command_shell_read_only_without_shell_opt_in"),
        Arc::new(executor.clone()),
        ToolActionKind::CommandExec,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        "runtime-policy-command-exec-shell-read-only-without-shell-opt-in",
        "policy_command_shell_read_only_without_shell_opt_in",
        "call-command-exec-shell-read-only-without-shell-opt-in",
        tool,
        |builder| {
            builder
                .allow_low_risk_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("shell process proposal should be denied without shell opt-in");

    assert_eq!(executor.propose_count(), 1);
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(runner.call_count(), 0);
    assert_eq!(
        event_kind_names_for_tool_execution(&events),
        ["ToolCallResolved"]
    );
    assert_eq!(
        resolved_tool_result(&events).status(),
        merry_core::ToolCallResultStatus::Failed
    );
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_executes_under_shell_profile_when_opted_in() {
    let executor =
        ProcessProposingToolExecutor::with_argv(["bash", "-lc", "rg ProcessRunner | wc -l"]);
    let runner = FakeProcessRunner::succeeding();
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_command_shell_read_only_opt_in"),
        Arc::new(executor.clone()),
        ToolActionKind::CommandExec,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        "runtime-policy-command-exec-shell-read-only-opt-in",
        "policy_command_shell_read_only_opt_in",
        "call-command-exec-shell-read-only-opt-in",
        tool,
        |builder| {
            builder
                .allow_read_only_shell_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let events = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect("opted-in read-only shell process action should execute through shell runner");

    assert_eq!(executor.propose_count(), 1);
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(runner.call_count(), 1);
    assert_eq!(
        event_kind_names_for_tool_execution(&events),
        ["ToolCallResolved"]
    );
    let result = resolved_tool_result(&events);
    assert_eq!(result.status(), merry_core::ToolCallResultStatus::Succeeded);

    let payload = resolved_artifact_json(&runtime, result, "shell process result").await;
    assert_eq!(payload["permission_profile_id"], "process.shell.read_only");
    assert!(payload["intent"].get("argv").is_none());
    assert_eq!(payload["intent"]["command"], "rg ProcessRunner | wc -l");
    assert_eq!(
        payload["input_evidence"],
        json!({
            "kind": "shell_command_script",
            "shell": "bash",
            "flag": "-lc",
            "script": "rg ProcessRunner | wc -l",
            "script_bytes": "rg ProcessRunner | wc -l".len(),
            "script_fingerprint": stable_process_input_fingerprint(
                "rg ProcessRunner | wc -l".as_bytes()
            ),
        })
    );
    assert!(payload.get("input_artifact").is_none());
    assert!(payload.get("provider").is_none());
    assert!(payload.get("wire").is_none());
    assert_eq!(runner.observed_intents().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_traces_payload_free_input_metadata_when_opted_in() {
    let script = "rg ProcessRunner | wc -l";
    let executor = ProcessProposingToolExecutor::with_argv(["bash", "-lc", script]);
    let runner = FakeProcessRunner::succeeding();
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_command_shell_read_only_trace"),
        Arc::new(executor.clone()),
        ToolActionKind::CommandExec,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        "runtime-policy-command-exec-shell-read-only-trace",
        "policy_command_shell_read_only_trace",
        "call-command-exec-shell-read-only-trace",
        tool,
        |builder| {
            builder
                .allow_read_only_shell_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let (events, logs) = capture_traces_for(
        "runtime-policy-command-exec-shell-read-only-trace",
        runtime.execute_tool_call(pending.id(), ToolExecutionContext::default()),
    )
    .await;
    let events = events.expect("opted-in read-only shell process action should execute");

    assert_eq!(
        event_kind_names_for_tool_execution(&events),
        ["ToolCallResolved"]
    );
    assert_eq!(runner.call_count(), 1);
    assert!(logs.contains("\"event\":\"runtime.process.execute.start\""));
    assert!(logs.contains("\"event\":\"runtime.process.execute.finish\""));
    assert!(logs.contains("\"permission_profile_id\":\"process.shell.read_only\""));
    assert!(logs.contains("\"shell\":\"bash\""));
    assert!(logs.contains("\"shell_flag\":\"-lc\""));
    assert!(logs.contains("\"shell_script_bytes\":24"));
    assert!(logs.contains(&format!(
        "\"shell_script_fingerprint\":\"{}\"",
        stable_process_input_fingerprint(script.as_bytes())
    )));
    assert!(!logs.contains("\"argv\""));
    assert!(!logs.contains(script));
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_denies_complex_or_mutating_shell_without_runner_call() {
    for (name, argv) in [
        ("redirect", ["bash", "-lc", "rg ProcessRunner > out.txt"]),
        ("substitution", ["bash", "-lc", "echo $(pwd)"]),
        (
            "mutating-segment",
            ["bash", "-lc", "rg ProcessRunner | rm -rf target"],
        ),
    ] {
        let executor = ProcessProposingToolExecutor::with_argv(argv);
        let runner = FakeProcessRunner::succeeding();
        let tool = RegisteredTool::new(
            policy_tool_spec(&format!("policy_command_shell_{name}")),
            Arc::new(executor.clone()),
            ToolActionKind::CommandExec,
        )
        .with_action_proposal();
        let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
            &format!("runtime-policy-command-exec-shell-{name}"),
            &format!("policy_command_shell_{name}"),
            &format!("call-command-exec-shell-{name}"),
            tool,
            |builder| {
                builder
                    .allow_read_only_shell_process_actions(Arc::new(runner.clone()))
                    .build()
            },
        )
        .await;

        let events = runtime
            .execute_tool_call(pending.id(), ToolExecutionContext::default())
            .await
            .expect("non-read-only shell process proposal should be denied durably");

        assert_eq!(executor.propose_count(), 1);
        assert_eq!(executor.execute_count(), 0);
        assert_eq!(runner.call_count(), 0);
        assert_eq!(
            resolved_tool_result(&events).status(),
            merry_core::ToolCallResultStatus::Failed
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_runner_cancel_keeps_pending_without_output() {
    let script = "rg ProcessRunner | wc -l";
    let executor = ProcessProposingToolExecutor::with_argv(["bash", "-lc", script]);
    let runner = FakeProcessRunner::cancelling();
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_command_shell_runner_cancel"),
        Arc::new(executor.clone()),
        ToolActionKind::CommandExec,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        "runtime-policy-command-exec-shell-runner-cancel",
        "policy_command_shell_runner_cancel",
        "call-command-exec-shell-runner-cancel",
        tool,
        |builder| {
            builder
                .allow_read_only_shell_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let err = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect_err("runner-cancelled shell process action should not resolve");

    assert!(matches!(
        err,
        RuntimeError::ToolExecutionCancelled { call_id, .. } if call_id == *pending.id()
    ));
    assert_eq!(executor.propose_count(), 1);
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(runner.call_count(), 1);
    assert_eq!(runtime.pending_tool_calls().await, vec![pending.clone()]);
    assert!(
        runtime
            .read_tool_output(pending.id())
            .await
            .expect("tool output query succeeds")
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn read_only_shell_process_runner_failure_keeps_pending_without_output() {
    let script = "rg ProcessRunner | wc -l";
    let executor = ProcessProposingToolExecutor::with_argv(["bash", "-lc", script]);
    let runner = FakeProcessRunner::infrastructure_failure("shell runner unavailable");
    let tool = RegisteredTool::new(
        policy_tool_spec("policy_command_shell_runner_failure"),
        Arc::new(executor.clone()),
        ToolActionKind::CommandExec,
    )
    .with_action_proposal();
    let (runtime, pending) = register_policy_pending_registered_tool_with_builder(
        "runtime-policy-command-exec-shell-runner-failure",
        "policy_command_shell_runner_failure",
        "call-command-exec-shell-runner-failure",
        tool,
        |builder| {
            builder
                .allow_read_only_shell_process_actions(Arc::new(runner.clone()))
                .build()
        },
    )
    .await;

    let err = runtime
        .execute_tool_call(pending.id(), ToolExecutionContext::default())
        .await
        .expect_err("infrastructure-failed shell process action should not resolve");

    assert!(matches!(
        err,
        RuntimeError::ToolExecutionFailed { call_id, message, .. }
            if call_id == *pending.id() && message == "shell runner unavailable"
    ));
    assert_eq!(executor.propose_count(), 1);
    assert_eq!(executor.execute_count(), 0);
    assert_eq!(runner.call_count(), 1);
    assert_eq!(runtime.pending_tool_calls().await, vec![pending.clone()]);
    assert!(
        runtime
            .read_tool_output(pending.id())
            .await
            .expect("tool output query succeeds")
            .is_none()
    );
}

async fn exec_proc(
    rt: &crate::Runtime,
    id: &str,
    cmd: &str,
    net: bool,
) -> merry_core::ToolCallResult {
    use crate::runtime::tests::support::common::RuntimeSessionStateTestExt;
    use merry_core::{PendingToolCall, ToolCallArguments, ToolCallId, ToolName};
    let mut args = json!({"command": cmd, "cwd": "."});
    if net {
        args["permissions"] = json!({"network": true});
    }
    let c = PendingToolCall::new(
        ToolCallId::new(id).unwrap(),
        ToolName::new("run_process").unwrap(),
        ToolCallArguments::try_from(args).unwrap(),
    );
    rt.inner
        .session
        .lock()
        .await
        .record_test_tool_call_pending(c.clone())
        .unwrap();
    let ev = rt
        .execute_tool_call(c.id(), ToolExecutionContext::default())
        .await
        .unwrap();
    resolved_tool_result(&ev).clone()
}

#[tokio::test(flavor = "current_thread")]
async fn run_process_preflight_escalates_merges_and_respects_plan_and_trust_boundaries() {
    use crate::{
        AcceptedLocalWorkspaceProcessAdmission as LocalAdm, PathAccess as A,
        PermissionReviewMode as M,
        RequestedCapability::Path as CapPath,
        RequestedPathCapability as PathCap, Runtime, process_command_tool,
        runtime::tests::support::{common::session_id, process::*},
    };
    use merry_core::{ToolCallResultStatus as S, ToolName};

    let mk = |paths: &[(&str, A)], mode: M, err: Option<&str>| {
        let base = Arc::new(err.map_or_else(FakeProcessRunner::succeeding, |e| {
            FakeProcessRunner::with_response(FakeProcessRunnerResponse::Failure {
                stdout_text: String::new(),
                stdout_truncated: false,
                stderr_text: e.into(),
                stderr_truncated: false,
            })
        }));
        let caps = paths
            .iter()
            .map(|(p, a)| PathCap::new((*p).into(), *a).unwrap())
            .collect();
        let fac = Arc::new(
            RecordingPermissionedProcessRunnerFactory::new(Arc::new(
                FakeProcessRunner::succeeding(),
            ))
            .with_preflight(caps, true),
        );
        let adm = Arc::new(StaticPermissionAdmissionSource::approving());
        let rt = Runtime::builder(session_id("pf"))
            .register_tool(
                process_command_tool(ToolName::new("run_process").unwrap(), "R").unwrap(),
            )
            .allow_read_only_shell_process_actions(base.clone())
            .allow_accepted_local_workspace_process_actions(
                LocalAdm::accept_local_workspace(),
                base.clone(),
            )
            .permissioned_process_runner_factory(fac.clone())
            .permission_admission_source(adm.clone())
            .permission_review_mode(mode)
            .build()
            .unwrap();
        (rt, base, fac, adm)
    };

    let p = "/h/.cfg/a.toml";
    let (rt, base, fac, adm) = mk(&[(p, A::ReadOnly)], M::HostDecisionOnly, None);
    let r1 = exec_proc(&rt, "c1", "cat ~/.cfg/a.toml", false).await;
    assert_eq!(r1.status(), S::Succeeded);
    assert_eq!(
        (base.call_count(), fac.call_count(), adm.call_count()),
        (0, 1, 1)
    );

    let (rt2, _, fac2, _) = mk(&[(p, A::ReadOnly)], M::HostDecisionOnly, None);
    let r2 = exec_proc(&rt2, "c2", "git -C ~/.cfg fetch", true).await;
    let req2 = fac2.observed_requests.lock().unwrap()[0].clone();
    assert!(r2.status() == S::Succeeded && req2.requests_network());
    assert!(req2.requested().iter().any(
        |c| matches!(c, CapPath(x) if std::path::Path::new(x.path()) == std::path::Path::new(p))
    ));

    let (plan_rt, _, plan_fac, plan_adm) = mk(&[(p, A::ReadWrite)], M::HostDecisionOnly, None);
    plan_rt.set_plan_mode(true, true).await.unwrap();
    let r3 = exec_proc(&plan_rt, "c3", &format!("cat {p}"), false).await;
    assert_eq!(
        (r3.status(), plan_fac.call_count(), plan_adm.call_count()),
        (S::Succeeded, 1, 1)
    );

    let (tr_rt, tr_base, tr_fac, _) = mk(
        &[("/h/out", A::ReadWrite)],
        M::FullyTrusted,
        Some("Permission denied\n"),
    );
    let r4 = exec_proc(&tr_rt, "c4", "echo x > /h/out", false).await;
    assert_eq!(
        (r4.status(), tr_base.call_count(), tr_fac.call_count()),
        (S::Failed, 1, 0)
    );
    let sess = tr_rt.inner.session.lock().await;
    assert!(sess.transcript().items().iter().any(|i| matches!(
        i, crate::session::TranscriptItem::ToolResult { payload, .. }
            if payload.model().is_some_and(|m| m.as_str().contains("permissions.paths"))
    )));
}
