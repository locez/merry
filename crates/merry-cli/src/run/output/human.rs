//! Human-readable progress and final-result formatting without lifecycle policy.

use crate::{
    cli_error::{CliError, stdout_error},
    tool_display::format_tool_call_progress,
};
use merry::events::{ErrorInfo, RuntimeEvent, SubagentId, SubagentStatus, ToolCallResultStatus};
use merry::{AgentLoopBlockedReason, AgentLoopStatus, AgentTurnResult};
use tokio::io::{AsyncWrite, AsyncWriteExt};

const MAX_SUBAGENT_PROGRESS_CHARS: usize = 120;

pub(super) async fn write_agent_loop_summary_to<W>(
    result: &AgentTurnResult,
    writer: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(output) = result.final_output() {
        writer
            .write_all(output.as_bytes())
            .await
            .map_err(stdout_error)?;
        if !output.ends_with('\n') {
            writer.write_all(b"\n").await.map_err(stdout_error)?;
        }
    } else if let Some(output) = result.final_output_json() {
        writer
            .write_all(output.json().as_bytes())
            .await
            .map_err(stdout_error)?;
        writer.write_all(b"\n").await.map_err(stdout_error)?;
    } else {
        write_agent_loop_status_summary_to(result, writer).await?;
    }
    Ok(())
}

async fn write_agent_loop_status_summary_to<W>(
    result: &AgentTurnResult,
    writer: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let summary = match result.status() {
        AgentLoopStatus::Completed => "status: completed\n".to_owned(),
        AgentLoopStatus::Failed { diagnostic } => format_diagnostic_status("failed", diagnostic),
        AgentLoopStatus::Cancelled { diagnostic } => {
            format_diagnostic_status("cancelled", diagnostic)
        }
        AgentLoopStatus::Blocked { reason } => {
            format!(
                "status: blocked\nreason: {}\n",
                format_blocked_reason(reason)
            )
        }
        _ => format!("status: {:?}\n", result.status()),
    };
    writer
        .write_all(summary.as_bytes())
        .await
        .map_err(stdout_error)
}

fn format_diagnostic_status(status: &str, diagnostic: &ErrorInfo) -> String {
    format!(
        "status: {status}\nerror: {}: {}\n",
        diagnostic.code(),
        diagnostic.message()
    )
}

fn format_blocked_reason(reason: &AgentLoopBlockedReason) -> String {
    match reason {
        AgentLoopBlockedReason::MaxModelTurnsReached { max_model_turns } => {
            format!("max model turns reached ({max_model_turns})")
        }
        AgentLoopBlockedReason::StepCompletedWithPendingToolCall { pending_count } => {
            format!("step completed with pending tool calls ({pending_count})")
        }
        AgentLoopBlockedReason::StepEndedWithoutTerminalEvent => {
            "step ended without a terminal event".to_owned()
        }
        AgentLoopBlockedReason::FinalOutputToolNotCalled => {
            "final output tool was not called".to_owned()
        }
        AgentLoopBlockedReason::BridgeToolCallRequested { call_id, tool_name } => {
            format!(
                "bridge tool call requested: {} ({})",
                tool_name.as_str(),
                call_id.as_str()
            )
        }
        AgentLoopBlockedReason::ActiveTimeout {
            timeout_secs,
            elapsed_wall_secs,
        } => format!("active timeout reached ({timeout_secs}s active, {elapsed_wall_secs}s wall)"),
        AgentLoopBlockedReason::WaitTimeout { wall_timeout_secs } => {
            format!("wait timeout reached ({wall_timeout_secs}s wall)")
        }
        AgentLoopBlockedReason::TokenBudgetExceeded {
            used_tokens,
            max_total_tokens,
        } => format!("token budget exceeded ({used_tokens}/{max_total_tokens} tokens)"),
        AgentLoopBlockedReason::Interrupted { reason } => {
            format!("interrupted ({reason})")
        }
        AgentLoopBlockedReason::QuotaExceeded { diagnostic } => {
            format!("model quota exceeded: {}", diagnostic.message())
        }
        _ => format!("{reason:?}"),
    }
}

pub(super) async fn write_human_progress_event<W>(
    event: &RuntimeEvent,
    pending_commentary: &mut Option<String>,
    writer: &mut W,
) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    match event {
        RuntimeEvent::AssistantMessage { text, .. } => {
            *pending_commentary = Some(text.clone());
        }
        RuntimeEvent::ToolCallStarted { call, .. } => {
            if let Some(commentary) = pending_commentary.take() {
                write_progress_commentary(&commentary, writer).await?;
            }
            write_human_progress_line(writer, format_tool_call_progress("tool", call)).await?;
        }
        RuntimeEvent::ToolCallBatchStarted { batch, .. } => {
            if let Some(commentary) = pending_commentary.take() {
                write_progress_commentary(&commentary, writer).await?;
            }
            for call in batch.calls() {
                write_human_progress_line(writer, format_tool_call_progress("tool", call)).await?;
            }
        }
        RuntimeEvent::ToolCallFinished { result, .. }
            if result.status() == ToolCallResultStatus::Failed =>
        {
            let line = result.diagnostic().map_or_else(
                || "tool failed".to_owned(),
                |diagnostic| {
                    format!(
                        "tool failed: {}: {}",
                        diagnostic.code(),
                        diagnostic.message()
                    )
                },
            );
            write_human_progress_line(writer, line).await?;
        }
        RuntimeEvent::ModelRetryScheduled {
            attempt,
            next_attempt,
            max_attempts,
            delay_ms,
            error_kind,
            ..
        } => {
            *pending_commentary = None;
            let delay = format_delay_ms(*delay_ms);
            let line = if *max_attempts == 0 {
                format!("model quota wait: {error_kind} (wait #{attempt}); retrying in {delay}")
            } else {
                format!(
                    "model retry: attempt {attempt}/{max_attempts} failed with {error_kind}; retrying attempt {next_attempt}/{max_attempts} in {delay}"
                )
            };
            write_human_progress_line(writer, line).await?;
        }
        RuntimeEvent::ModelRetryExhausted {
            attempts_run,
            max_attempts,
            error_kind,
            ..
        } => {
            let line = if *max_attempts == 0 {
                format!(
                    "model quota wait exhausted after {attempts_run} wait cycles ({error_kind})"
                )
            } else {
                format!(
                    "model retry exhausted: {attempts_run}/{max_attempts} attempts failed with {error_kind}"
                )
            };
            write_human_progress_line(writer, line).await?;
        }
        RuntimeEvent::SubagentSpawned {
            agent_id,
            task_anchor,
            display_name,
            role,
            ..
        } => {
            write_human_progress_line(
                writer,
                format_subagent_spawned(
                    agent_id,
                    display_name.as_deref(),
                    role.as_deref(),
                    task_anchor,
                ),
            )
            .await?;
        }
        RuntimeEvent::SubagentStatusChanged {
            agent_id,
            status: SubagentStatus::Blocked,
            ..
        } => {
            write_human_progress_line(writer, format!("subagent blocked: {}", agent_id.as_str()))
                .await?;
        }
        RuntimeEvent::SubagentCompleted {
            agent_id,
            summary,
            changed_paths,
            ..
        } => {
            write_human_progress_line(
                writer,
                format_subagent_completed(agent_id, summary, changed_paths),
            )
            .await?;
        }
        RuntimeEvent::SubagentFailed {
            agent_id,
            diagnostic,
            ..
        } => {
            write_human_progress_line(
                writer,
                format_subagent_diagnostic("failed", agent_id, diagnostic),
            )
            .await?;
        }
        RuntimeEvent::SubagentCancelled {
            agent_id,
            diagnostic,
            ..
        } => {
            write_human_progress_line(
                writer,
                format_subagent_diagnostic("cancelled", agent_id, diagnostic),
            )
            .await?;
        }
        RuntimeEvent::StepCompleted { .. }
        | RuntimeEvent::RunFailed { .. }
        | RuntimeEvent::RunCancelled { .. }
        | RuntimeEvent::FinalOutputRecorded { .. } => {
            *pending_commentary = None;
        }
        _ => {}
    }

    Ok(())
}

async fn write_progress_commentary<W>(commentary: &str, writer: &mut W) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let commentary = commentary.trim();
    if commentary.is_empty() {
        return Ok(());
    }

    writer
        .write_all(commentary.as_bytes())
        .await
        .map_err(stdout_error)?;
    writer.write_all(b"\n\n").await.map_err(stdout_error)?;
    writer.flush().await.map_err(stdout_error)
}

async fn write_human_progress_line<W>(writer: &mut W, line: String) -> Result<(), CliError>
where
    W: AsyncWrite + Unpin,
{
    let line = line.trim();
    if line.is_empty() {
        return Ok(());
    }

    writer
        .write_all(line.as_bytes())
        .await
        .map_err(stdout_error)?;
    writer.write_all(b"\n\n").await.map_err(stdout_error)?;
    writer.flush().await.map_err(stdout_error)
}

fn format_subagent_spawned(
    agent_id: &SubagentId,
    display_name: Option<&str>,
    role: Option<&str>,
    task_anchor: &str,
) -> String {
    let mut meta = Vec::new();
    if let Some(name) = display_name.and_then(|value| compact_progress_text(value, 40))
        && name != agent_id.as_str()
    {
        meta.push(name);
    }
    if let Some(role) = role.and_then(|value| compact_progress_text(value, 40)) {
        meta.push(role);
    }
    let header = if meta.is_empty() {
        format!("subagent spawned: {}", agent_id.as_str())
    } else {
        format!(
            "subagent spawned: {} ({})",
            agent_id.as_str(),
            meta.join(", ")
        )
    };
    match compact_progress_text(task_anchor, MAX_SUBAGENT_PROGRESS_CHARS) {
        Some(anchor) => format!("{header}: {anchor}"),
        None => header,
    }
}

fn format_subagent_completed(
    agent_id: &SubagentId,
    summary: &str,
    changed_paths: &[String],
) -> String {
    let header = match changed_paths.len() {
        0 => format!("subagent completed: {}", agent_id.as_str()),
        1 => format!("subagent completed: {} (1 file changed)", agent_id.as_str()),
        count => format!(
            "subagent completed: {} ({count} files changed)",
            agent_id.as_str()
        ),
    };
    match compact_progress_text(summary, MAX_SUBAGENT_PROGRESS_CHARS) {
        Some(summary) => format!("{header}: {summary}"),
        None => header,
    }
}

fn format_subagent_diagnostic(verb: &str, agent_id: &SubagentId, diagnostic: &ErrorInfo) -> String {
    let code = merry_app::text::without_control_chars(diagnostic.code());
    match compact_progress_text(diagnostic.message(), MAX_SUBAGENT_PROGRESS_CHARS) {
        Some(message) => format!("subagent {verb}: {}: {code}: {message}", agent_id.as_str()),
        None => format!("subagent {verb}: {}: {code}", agent_id.as_str()),
    }
}

fn compact_progress_text(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = merry_app::text::with_control_chars_as_spaces(raw);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut iter = collapsed.chars();
    let truncated: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}

fn format_delay_ms(delay_ms: u64) -> String {
    if delay_ms < 1000 {
        return format!("{delay_ms}ms");
    }
    if delay_ms < 60_000 {
        return if delay_ms.is_multiple_of(1000) {
            format!("{}s", delay_ms / 1000)
        } else {
            format!("{delay_ms}ms")
        };
    }
    let total_secs = delay_ms.div_ceil(1000);
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        match (minutes, seconds) {
            (0, 0) => format!("{hours}h"),
            (_, 0) => format!("{hours}h {minutes}m"),
            _ => format!("{hours}h {minutes}m {seconds}s"),
        }
    } else if seconds == 0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use merry::events::RuntimeEventSource;

    #[test]
    fn format_delay_ms_formats_milliseconds_seconds_minutes_and_hours() {
        assert_eq!(format_delay_ms(250), "250ms");
        assert_eq!(format_delay_ms(1_500), "1500ms");
        assert_eq!(format_delay_ms(5_000), "5s");
        assert_eq!(format_delay_ms(60_000), "1m");
        assert_eq!(format_delay_ms(95_000), "1m 35s");
        assert_eq!(format_delay_ms(3_600_000), "1h");
        assert_eq!(format_delay_ms(3_900_000), "1h 5m");
        assert_eq!(format_delay_ms(3_905_000), "1h 5m 5s");
    }

    #[tokio::test]
    async fn quota_wait_retry_events_avoid_zero_max_attempts_denominator() {
        let mut out = Vec::new();
        let mut pending = Some("stale commentary".to_owned());
        let session_id = merry::SessionId::new("test-cli-retry").expect("valid session id");
        write_human_progress_event(
            &RuntimeEvent::ModelRetryScheduled {
                attempt: 1,
                next_attempt: 2,
                max_attempts: 0,
                delay_ms: 900_000,
                error_kind: "quota_exceeded".to_owned(),
                source: RuntimeEventSource::new(session_id.clone(), 1),
            },
            &mut pending,
            &mut out,
        )
        .await
        .expect("write scheduled");
        assert!(pending.is_none());

        write_human_progress_event(
            &RuntimeEvent::ModelRetryExhausted {
                attempts_run: 4,
                max_attempts: 0,
                error_kind: "quota_exceeded".to_owned(),
                source: RuntimeEventSource::new(session_id, 2),
            },
            &mut pending,
            &mut out,
        )
        .await
        .expect("write exhausted");

        let rendered = String::from_utf8(out).expect("utf-8 output");
        assert!(!rendered.contains("/0"), "unexpected /0 in: {rendered}");
        assert!(rendered.contains("model quota wait: quota_exceeded (wait #1); retrying in 15m"));
        assert!(
            rendered.contains("model quota wait exhausted after 4 wait cycles (quota_exceeded)")
        );
    }

    #[test]
    fn format_blocked_reason_formats_timeout_budget_and_interrupt_variants() {
        assert_eq!(
            format_blocked_reason(&AgentLoopBlockedReason::ActiveTimeout {
                timeout_secs: 5,
                elapsed_wall_secs: 25,
            }),
            "active timeout reached (5s active, 25s wall)"
        );
        assert_eq!(
            format_blocked_reason(&AgentLoopBlockedReason::WaitTimeout {
                wall_timeout_secs: 15,
            }),
            "wait timeout reached (15s wall)"
        );
        assert_eq!(
            format_blocked_reason(&AgentLoopBlockedReason::TokenBudgetExceeded {
                used_tokens: 1200,
                max_total_tokens: 1000,
            }),
            "token budget exceeded (1200/1000 tokens)"
        );
        assert_eq!(
            format_blocked_reason(&AgentLoopBlockedReason::Interrupted {
                reason: merry::InterruptReason::UserCancel,
            }),
            "interrupted (user_cancel)"
        );
    }

    #[tokio::test]
    async fn subagent_lifecycle_events_render_concise_single_line_progress() {
        let mut out = Vec::new();
        let mut pending = Some("keep commentary".to_owned());
        let session_id = merry::SessionId::new("test-cli-subagent").expect("valid session id");
        let source = |seq| RuntimeEventSource::new(session_id.clone(), seq);
        let agent = |id| SubagentId::new(id).expect("valid subagent id");
        let task = |id| merry::events::SubagentTaskId::new(id).expect("valid task id");

        let events = [
            RuntimeEvent::SubagentSpawned {
                agent_id: agent("agent-1"),
                task_id: task("task-1"),
                task_anchor: "Audit\n\tauth module\x1b[31m".to_owned(),
                display_name: Some("auth-audit".to_owned()),
                role: Some("explore".to_owned()),
                source: source(1),
            },
            // Non-blocked status changes stay silent to avoid progress noise.
            RuntimeEvent::SubagentStatusChanged {
                agent_id: agent("agent-1"),
                task_id: task("task-1"),
                status: SubagentStatus::Running,
                source: source(2),
            },
            RuntimeEvent::SubagentCompleted {
                agent_id: agent("agent-1"),
                task_id: task("task-1"),
                summary: "Verified auth tokens\nand session bounds.".to_owned(),
                changed_paths: vec!["src/auth.rs".to_owned(), "src/session.rs".to_owned()],
                usage: None,
                source: source(3),
            },
            RuntimeEvent::SubagentStatusChanged {
                agent_id: agent("agent-2"),
                task_id: task("task-2"),
                status: SubagentStatus::Blocked,
                source: source(4),
            },
            RuntimeEvent::SubagentFailed {
                agent_id: agent("agent-2"),
                task_id: task("task-2"),
                diagnostic: ErrorInfo::new("model_error", "upstream timed out")
                    .expect("valid error info"),
                source: source(5),
            },
            RuntimeEvent::SubagentCancelled {
                agent_id: agent("agent-3"),
                task_id: task("task-3"),
                diagnostic: ErrorInfo::new("user_cancelled", "stopped by parent")
                    .expect("valid error info"),
                source: source(6),
            },
        ];

        for event in &events {
            write_human_progress_event(event, &mut pending, &mut out)
                .await
                .expect("write subagent progress");
        }

        assert_eq!(pending.as_deref(), Some("keep commentary"));
        let rendered = String::from_utf8(out).expect("utf-8 output");
        let lines: Vec<&str> = rendered
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(
            lines,
            vec![
                "subagent spawned: agent-1 (auth-audit, explore): Audit auth module [31m",
                "subagent completed: agent-1 (2 files changed): Verified auth tokens and session bounds.",
                "subagent blocked: agent-2",
                "subagent failed: agent-2: model_error: upstream timed out",
                "subagent cancelled: agent-3: user_cancelled: stopped by parent",
            ]
        );
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn subagent_progress_formatters_handle_optional_fields_and_long_utf8() {
        let agent = SubagentId::new("agent-1.1").expect("valid id");
        assert_eq!(
            format_subagent_spawned(&agent, Some("agent-1.1"), None, "   "),
            "subagent spawned: agent-1.1"
        );
        assert_eq!(
            format_subagent_spawned(&agent, None, Some("coder"), "Fix parser"),
            "subagent spawned: agent-1.1 (coder): Fix parser"
        );
        assert_eq!(
            format_subagent_completed(&agent, "", &["a.rs".to_owned()]),
            "subagent completed: agent-1.1 (1 file changed)"
        );
        assert_eq!(
            format_subagent_completed(&agent, "Done", &[]),
            "subagent completed: agent-1.1: Done"
        );

        let long_utf8 = "界".repeat(MAX_SUBAGENT_PROGRESS_CHARS + 10);
        let formatted = format_subagent_completed(&agent, &long_utf8, &[]);
        assert!(formatted.ends_with("..."), "{formatted}");
        assert_eq!(
            formatted
                .strip_prefix("subagent completed: agent-1.1: ")
                .expect("prefix")
                .chars()
                .count(),
            MAX_SUBAGENT_PROGRESS_CHARS + 3
        );
    }
}
