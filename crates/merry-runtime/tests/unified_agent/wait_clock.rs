use crate::unified_agent::{
    subagent_support::{child_factory, runtime_with_subagents},
    support::{
        DelayedPermissionSource, DelayedTool, ProviderStep, ScriptedProvider,
        StreamingChunkProcessRunner, VALID_APPROVE_REVIEW_JSON, VALID_COMPACTION_JSON,
        build_permission_review_runtime, build_role_429_agent, model_name, query_tool_spec,
        retry_policy_20s, run_budgeted_turn, run_process_tool, session_id, text_event, tool_call,
        tool_calls_event,
    },
};
use merry_llm::{ModelError, ModelEvent, ProviderErrorKind};
use merry_runtime::{
    AcceptedLocalWorkspaceProcessAdmission, Agent, AgentConfig, AgentLoopBlockedReason,
    AgentLoopStatus, BeforeModelDecision, HookRegistry, PermissionAdmissionSource,
    PermissionReviewMode, RegisteredTool, Runtime, RuntimeModelRole, SubagentConfig, TurnBudget,
    child_agent_config,
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

fn active_5s_budget() -> TurnBudget {
    TurnBudget::default()
        .with_max_model_turns(16)
        .with_active_timeout(Duration::from_secs(5))
        .with_max_wall_timeout(Duration::from_secs(120))
}

fn rate_limit_err(msg: &str) -> ModelError {
    ModelError::provider(ProviderErrorKind::RateLimited, msg)
}

fn assert_active_timeout_wall_at_least(
    status: &AgentLoopStatus,
    expected_timeout_secs: u64,
    min_wall_secs: u64,
) {
    match status {
        AgentLoopStatus::Blocked {
            reason:
                AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs,
                    elapsed_wall_secs,
                },
        } => {
            assert_eq!(*timeout_secs, expected_timeout_secs);
            assert!(
                *elapsed_wall_secs >= min_wall_secs,
                "expected elapsed_wall_secs >= {min_wall_secs}s, got {elapsed_wall_secs}s"
            );
        }
        other => panic!("expected Blocked(ActiveTimeout), got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn external_wait_tracker_pauses_active_timeout_for_permission_retries_compaction_and_subagents()
 {
    // 1. Permission review held 30s does NOT deduct active_timeout=5s.
    {
        let start = tokio::time::Instant::now();
        let perm = Arc::new(DelayedPermissionSource::new(Duration::from_secs(30)));
        let provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "perm-1",
                "run_process",
                json!({"command": "sudo ls"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("approved and done"))]),
        ]);
        let rt = build_permission_review_runtime(
            "wait-clock-permission",
            provider,
            PermissionReviewMode::HostDecisionOnly,
            Some(Arc::clone(&perm) as Arc<dyn PermissionAdmissionSource>),
        );
        let res = run_budgeted_turn(
            &Agent::new(rt, AgentConfig::default()),
            "run",
            active_5s_budget(),
        )
        .await
        .expect("turn runs");
        assert_eq!(perm.calls(), 1);
        assert!(start.elapsed() >= Duration::from_secs(30));
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some("approved and done"));
    }

    // 2 & 3. First-packet 429 and mid-stream 429 (20s backoff) do NOT deduct active time.
    for (id, first_step, reply) in [
        (
            "wait-clock-setup-429",
            ProviderStep::SetupError(rate_limit_err("429 setup")),
            "after setup 429",
        ),
        (
            "wait-clock-midstream-429",
            ProviderStep::Events(vec![
                Ok(ModelEvent::Started),
                Err(rate_limit_err("429 mid-stream")),
            ]),
            "after mid-stream 429",
        ),
    ] {
        let start = tokio::time::Instant::now();
        let provider = ScriptedProvider::new(vec![
            first_step,
            ProviderStep::Events(vec![Ok(text_event(reply))]),
        ]);
        let rt = Runtime::builder(session_id(id))
            .model_retry_policy(retry_policy_20s())
            .model_provider(Arc::new(provider.clone()), model_name())
            .build()
            .expect("rt");
        let res = run_budgeted_turn(
            &Agent::new(rt, AgentConfig::default()),
            "retry",
            active_5s_budget(),
        )
        .await
        .expect("turn runs");
        assert_eq!(provider.requests().len(), 2);
        assert!(start.elapsed() >= Duration::from_secs(20));
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some(reply));
    }

    // 4a & 4b. Auto compaction 429 & hook-forced compaction 429 (20s backoff) pause active clock.
    for (id, is_auto, reply) in [
        (
            "wait-clock-auto-compact-429",
            true,
            "after auto compact 429",
        ),
        (
            "wait-clock-manual-compact-429",
            false,
            "after manual compact 429",
        ),
    ] {
        let primary = ScriptedProvider::text_steps(&["seed 1", "seed 2", reply]);
        let compactor = ScriptedProvider::new(vec![
            ProviderStep::SetupError(rate_limit_err("429 compact")),
            ProviderStep::Events(vec![Ok(text_event(VALID_COMPACTION_JSON))]),
        ]);
        let fired = Arc::new(AtomicBool::new(true));
        let hook = if is_auto {
            None
        } else {
            let f = Arc::clone(&fired);
            Some(Arc::new(HookRegistry::new().before_model_step(move |_| {
                let force = !f.swap(true, Ordering::AcqRel);
                async move {
                    BeforeModelDecision::Continue {
                        generation_override: None,
                        dynamic_steering_note: None,
                        force_compact: force,
                        ephemeral_blocks: Vec::new(),
                        compaction_user_context: None,
                    }
                }
            }))
                as Arc<dyn merry_runtime::RuntimeHookHandler>)
        };
        let agent = build_role_429_agent(
            id,
            RuntimeModelRole::ContextCompaction,
            primary,
            compactor.clone(),
            is_auto,
            hook,
        )
        .await;
        if !is_auto {
            fired.store(false, Ordering::Release);
        }
        let start = tokio::time::Instant::now();
        let res = run_budgeted_turn(&agent, "trigger compact", active_5s_budget())
            .await
            .expect("turn runs");
        assert_eq!(compactor.requests().len(), 2);
        assert!(start.elapsed() >= Duration::from_secs(20));
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some(reply));
    }

    // 5. wait_subagents waiting 20s does NOT deduct active_timeout=5s.
    {
        let start = tokio::time::Instant::now();
        let provider = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "s1",
                "spawn_subagents",
                json!({"tasks": [{"task": "20s child"}]}),
            )]))]),
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "s2",
                "wait_subagents",
                json!({"mode": "all", "timeout_secs": 60}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("child waited 20s ok"))]),
        ]);
        let (rt, _mgr) = runtime_with_subagents(
            "wait-clock-subagent-wait",
            provider,
            SubagentConfig::default(),
            child_factory(|input| {
                let p = ScriptedProvider::new(vec![ProviderStep::DelayedEvents {
                    delay: Duration::from_secs(20),
                    events: vec![Ok(text_event("child finished after wait"))],
                }]);
                Runtime::builder(input.session_id)
                    .model_provider(Arc::new(p), model_name())
                    .build()
                    .map(|rt| Agent::new(rt, child_agent_config()))
            }),
        );
        let res = run_budgeted_turn(
            &Agent::new(rt, AgentConfig::default()),
            "spawn and wait",
            active_5s_budget(),
        )
        .await
        .expect("turn runs");
        assert!(start.elapsed() >= Duration::from_secs(20));
        assert_eq!(res.status(), &AgentLoopStatus::Completed);
        assert_eq!(res.final_output(), Some("child waited 20s ok"));
    }

    // 6. Slow HTTP TTFB (6s) AFTER AttemptStarted counts as active time -> trips ActiveTimeout(5s).
    {
        let provider = ScriptedProvider::new(vec![
            ProviderStep::SetupError(rate_limit_err("429 before slow ttfb")),
            ProviderStep::DelayedEvents {
                delay: Duration::from_secs(6),
                events: vec![Ok(text_event("too slow"))],
            },
        ]);
        let rt = Runtime::builder(session_id("wait-clock-slow-ttfb"))
            .model_retry_policy(retry_policy_20s())
            .model_provider(Arc::new(provider), model_name())
            .build()
            .expect("rt");
        let res = run_budgeted_turn(
            &Agent::new(rt, AgentConfig::default()),
            "slow ttfb",
            active_5s_budget(),
        )
        .await
        .expect("returns Blocked");
        assert_active_timeout_wall_at_least(res.status(), 5, 25);
    }

    // 7. Wall clock exceeding max_wall_timeout(15s) during 30s permission wait -> WaitTimeout.
    {
        let perm = Arc::new(DelayedPermissionSource::new(Duration::from_secs(30)));
        let provider = ScriptedProvider::new(vec![ProviderStep::Events(vec![Ok(
            tool_calls_event(vec![tool_call(
                "w1",
                "run_process",
                json!({"command": "sudo ls"}),
            )]),
        )])]);
        let rt = build_permission_review_runtime(
            "wait-clock-wall-timeout",
            provider,
            PermissionReviewMode::HostDecisionOnly,
            Some(Arc::clone(&perm) as Arc<dyn PermissionAdmissionSource>),
        );
        let res = run_budgeted_turn(
            &Agent::new(rt.clone(), AgentConfig::default()),
            "hit wall timeout",
            TurnBudget::default()
                .with_active_timeout(Duration::from_secs(5))
                .with_max_wall_timeout(Duration::from_secs(15)),
        )
        .await
        .expect("returns Blocked");
        assert_eq!(perm.calls(), 1);
        assert_eq!(
            res.status(),
            &AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::WaitTimeout {
                    wall_timeout_secs: 15,
                },
            }
        );
        assert!(rt.pending_tool_calls().await.is_empty());
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn clock_accuracy_equal_timeout_precedence_and_subsecond_display() {
    let perm = Arc::new(DelayedPermissionSource::new(Duration::from_secs(20)));
    let provider = ScriptedProvider::new(vec![
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "a1",
            "work_2s",
            json!({"query": "1"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "p1",
            "run_process",
            json!({"command": "sudo ls"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "a2",
            "work_2s",
            json!({"query": "2"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "p2",
            "run_process",
            json!({"command": "sudo ls"}),
        )]))]),
        ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
            "a3",
            "work_2s",
            json!({"query": "3"}),
        )]))]),
    ]);
    let rt = Runtime::builder(session_id("clock-interleaved-accuracy"))
        .model_provider(Arc::new(provider), model_name())
        .register_tool(RegisteredTool::read_only(
            query_tool_spec("work_2s"),
            Arc::new(DelayedTool {
                delay: Duration::from_secs(2),
            }),
        ))
        .register_tool(run_process_tool())
        .allow_accepted_local_workspace_process_actions(
            AcceptedLocalWorkspaceProcessAdmission::accept_host(),
            Arc::new(StreamingChunkProcessRunner {
                chunks: vec!["ok\n"],
            }),
        )
        .permission_review_mode(PermissionReviewMode::HostDecisionOnly)
        .permission_admission_source(perm)
        .build()
        .expect("rt");
    let res = run_budgeted_turn(
        &Agent::new(rt, AgentConfig::default()),
        "interleaved",
        active_5s_budget(),
    )
    .await
    .expect("returns Blocked");
    match res.status() {
        AgentLoopStatus::Blocked {
            reason:
                AgentLoopBlockedReason::ActiveTimeout {
                    timeout_secs,
                    elapsed_wall_secs,
                },
        } => {
            assert_eq!(*timeout_secs, 5);
            assert!(*elapsed_wall_secs >= 45 && *elapsed_wall_secs <= 46);
        }
        other => panic!("expected ActiveTimeout, got {other:?}"),
    }

    for (id, delay, active, wall, expected_secs) in [
        (
            "clock-equal-timeout",
            Duration::from_secs(6),
            Duration::from_secs(5),
            Duration::from_secs(5),
            5,
        ),
        (
            "clock-subsecond",
            Duration::from_secs(2),
            Duration::from_millis(250),
            Duration::from_secs(10),
            1,
        ),
    ] {
        let p = ScriptedProvider::new(vec![ProviderStep::DelayedEvents {
            delay,
            events: vec![Ok(text_event("slow"))],
        }]);
        let r = Runtime::builder(session_id(id))
            .model_provider(Arc::new(p), model_name())
            .build()
            .expect("rt");
        let out = run_budgeted_turn(
            &Agent::new(r, AgentConfig::default()),
            "check",
            TurnBudget::default()
                .with_active_timeout(active)
                .with_max_wall_timeout(wall),
        )
        .await
        .expect("returns Blocked");
        assert!(matches!(
            out.status(),
            AgentLoopStatus::Blocked {
                reason: AgentLoopBlockedReason::ActiveTimeout { timeout_secs, .. }
            } if *timeout_secs == expected_secs
        ));
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn ai_approval_model_429_pauses_clock_but_slow_ttfb_counts() {
    for (id, second_reviewer_step, expect_completed) in [
        (
            "ai-review-429-ok",
            ProviderStep::Events(vec![Ok(text_event(VALID_APPROVE_REVIEW_JSON))]),
            true,
        ),
        (
            "ai-review-slow-ttfb",
            ProviderStep::DelayedEvents {
                delay: Duration::from_secs(6),
                events: vec![Ok(text_event(VALID_APPROVE_REVIEW_JSON))],
            },
            false,
        ),
    ] {
        let start = tokio::time::Instant::now();
        let primary = ScriptedProvider::new(vec![
            ProviderStep::Events(vec![Ok(tool_calls_event(vec![tool_call(
                "ai-1",
                "run_process",
                json!({"command": "sudo ls"}),
            )]))]),
            ProviderStep::Events(vec![Ok(text_event("ai approved after 429"))]),
        ]);
        let reviewer = ScriptedProvider::new(vec![
            ProviderStep::SetupError(rate_limit_err("429 approval reviewer")),
            second_reviewer_step,
        ]);
        let agent = build_role_429_agent(
            id,
            RuntimeModelRole::ApprovalReview,
            primary,
            reviewer.clone(),
            false,
            None,
        )
        .await;
        let res = run_budgeted_turn(&agent, "please run sudo ls", active_5s_budget())
            .await
            .expect("turn returns");
        assert_eq!(reviewer.requests().len(), 2);
        if expect_completed {
            assert!(start.elapsed() >= Duration::from_secs(20));
            assert_eq!(res.status(), &AgentLoopStatus::Completed);
            assert_eq!(res.final_output(), Some("ai approved after 429"));
        } else {
            assert_active_timeout_wall_at_least(res.status(), 5, 25);
        }
    }
}
