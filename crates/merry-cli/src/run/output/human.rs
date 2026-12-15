//! Human-readable progress and final-result formatting without lifecycle policy.

use crate::{
    cli_error::{CliError, stdout_error},
    tool_display::format_tool_call_progress,
};
use merry::coding::AgentLoopResult;
use merry::events::{ErrorInfo, RuntimeEvent, ToolCallResultStatus};
use merry::{AgentLoopBlockedReason, AgentLoopStatus};
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(super) async fn write_agent_loop_summary_to<W>(
    result: &AgentLoopResult,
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
    result: &AgentLoopResult,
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
        AgentLoopBlockedReason::MultiplePendingToolCalls { pending_count } => {
            format!("multiple pending tool calls ({pending_count})")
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
                reason: merry::AgentInterruptReason::UserCancel,
            }),
            "interrupted (user_cancel)"
        );
    }
}
