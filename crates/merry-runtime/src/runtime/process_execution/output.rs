use crate::{
    ProcessActionIntent, ProcessOutputEnvelope, ProcessPermissionProfileId, ProcessRunnerOutput,
    permission::{PermissionAdmissionReview, attach_approval_user_notes, host_approval_user_note},
    process::{
        OUTPUT_RECOVERY_GUIDANCE, TRUNCATION_GUIDANCE, recovery_guidance_for_output,
        render_process_model_text, shell_process_input,
    },
    tool::ToolResultContent,
};
#[cfg(test)]
use crate::{
    ProcessExitStatus,
    process::{NON_UTF8_GUIDANCE, STILL_RUNNING_GUIDANCE},
};
use merry_core::ToolOutput;
use serde::Serialize;

pub(super) fn result_content(
    intent: &ProcessActionIntent,
    output: &ProcessRunnerOutput,
    permission_profile_id: ProcessPermissionProfileId,
    permission_review: Option<&PermissionAdmissionReview>,
    sandboxed: bool,
) -> ToolResultContent {
    let mut content = ToolResultContent::from(full_output(
        intent,
        output,
        permission_profile_id,
        permission_review,
        sandboxed,
    ))
    .with_model(ToolOutput::text(render_process_model_text(
        output, sandboxed,
    )));
    attach_approval_user_notes(
        &mut content,
        permission_review.and_then(host_approval_user_note),
    );
    content
}

#[cfg(test)]
fn model_text(output: &ProcessRunnerOutput) -> String {
    render_process_model_text(output, false)
}

fn full_output(
    intent: &ProcessActionIntent,
    output: &ProcessRunnerOutput,
    permission_profile_id: ProcessPermissionProfileId,
    permission_review: Option<&PermissionAdmissionReview>,
    sandboxed: bool,
) -> ToolOutput {
    let shell_input = shell_process_input(intent);
    let recovery = recovery_guidance_for_output(output, sandboxed);
    let truncated = output.stdout_truncated() || output.stderr_truncated();
    let truncation = truncated.then(|| ProcessTruncationRecord {
        kind: "process_output_truncated",
        message: format!("{TRUNCATION_GUIDANCE} {OUTPUT_RECOVERY_GUIDANCE}"),
        stdout_truncated: output.stdout_truncated(),
        stderr_truncated: output.stderr_truncated(),
    });
    // A still-running process can carry recovery text and a truncation note.
    // Recovery keeps the `guidance` field; truncation moves beside it.
    let (guidance, output_guidance) = match (recovery.as_deref(), truncation) {
        (Some(message), truncation) => (
            Some(ProcessGuidanceRecord::Recovery {
                kind: "process_action_recovery",
                message,
            }),
            truncation,
        ),
        (None, Some(truncation)) => (Some(ProcessGuidanceRecord::Truncated(truncation)), None),
        (None, None) => (None, None),
    };
    let document = ProcessActionDocument {
        envelope: ProcessOutputEnvelope::new(output, permission_profile_id, permission_review),
        intent: match shell_input {
            Some(shell_input) => ProcessIntentRecord {
                summary: intent.summary(),
                command: Some(shell_input.script()),
                argv: None,
                cwd: intent.cwd(),
            },
            None => ProcessIntentRecord {
                summary: intent.summary(),
                command: None,
                argv: Some(intent.argv()),
                cwd: intent.cwd(),
            },
        },
        guidance,
        output_guidance,
        input_evidence: shell_input.map(|shell_input| ShellInputEvidence {
            kind: "shell_command_script",
            shell: shell_input.shell(),
            flag: shell_input.flag(),
            script: shell_input.script(),
            script_bytes: shell_input.script_bytes(),
            script_fingerprint: shell_input.script_fingerprint(),
        }),
    };
    match serde_json::to_string(&document) {
        Ok(json) => ToolOutput::json(json),
        Err(_) => ToolOutput::json(
            r#"{"ok":false,"kind":"process_action","error":"process result could not be encoded"}"#,
        ),
    }
}

#[derive(Serialize)]
struct ProcessActionDocument<'a> {
    #[serde(flatten)]
    envelope: ProcessOutputEnvelope<'a>,
    intent: ProcessIntentRecord<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guidance: Option<ProcessGuidanceRecord<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_guidance: Option<ProcessTruncationRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_evidence: Option<ShellInputEvidence<'a>>,
}

#[derive(Serialize)]
struct ProcessIntentRecord<'a> {
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    argv: Option<&'a [String]>,
    cwd: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ProcessGuidanceRecord<'a> {
    Recovery {
        kind: &'static str,
        message: &'a str,
    },
    Truncated(ProcessTruncationRecord),
}

#[derive(Serialize)]
struct ProcessTruncationRecord {
    kind: &'static str,
    message: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

#[derive(Serialize)]
struct ShellInputEvidence<'a> {
    kind: &'static str,
    shell: &'a str,
    flag: &'a str,
    script: &'a str,
    script_bytes: usize,
    script_fingerprint: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackgroundProcessId, ProcessActionIntent, ProcessEnvPolicy};

    fn intent() -> ProcessActionIntent {
        ProcessActionIntent::new(
            vec!["test".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("valid intent")
    }

    #[test]
    fn model_result_preserves_output_without_repeating_execution_input() {
        let output = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Exited(0),
            "  first\r\nsecond\n",
            false,
            "",
            false,
        )
        .expect("output");
        assert_eq!(model_text(&output), "exit 0\nstdout:\n  first\r\nsecond\n");
        let empty = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Exited(0),
            "",
            false,
            "",
            false,
        )
        .expect("output");
        assert_eq!(model_text(&empty), "exit 0");
    }

    #[test]
    fn nonzero_exit_keeps_both_streams_without_diagnosing_a_sandbox_failure() {
        let output = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Exited(2),
            "partial",
            false,
            "invalid syntax\n",
            false,
        )
        .expect("output");
        assert_eq!(
            model_text(&output),
            "exit 2\nstdout:\npartial\nstderr:\ninvalid syntax\n"
        );
        assert!(!render_process_model_text(&output, true).contains("permissions.paths"));
        let eperm = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Exited(1),
            "",
            false,
            "Permission denied\n",
            false,
        )
        .expect("output");
        assert!(!render_process_model_text(&eperm, false).contains("permissions.paths"));
        let g = render_process_model_text(&eperm, true);
        assert!(g.contains("permissions.paths") && g.contains("permissions.host_integrations"));
        assert!(g.contains("gpg-agent") && g.contains("ssh-agent") && g.contains("dbus"));
    }

    #[test]
    fn truncation_identifies_each_incomplete_stream_even_without_captured_text() {
        for (stdout_truncated, stderr_truncated) in [(true, false), (false, true), (true, true)] {
            let output = ProcessRunnerOutput::new(
                &intent(),
                ProcessExitStatus::Exited(1),
                "",
                stdout_truncated,
                "",
                stderr_truncated,
            )
            .expect("output");
            let text = model_text(&output);
            assert_eq!(text.contains("stdout (truncated)"), stdout_truncated);
            assert_eq!(text.contains("stderr (truncated)"), stderr_truncated);
            assert!(text.contains("Do not repeat a side-effecting command"));
        }
    }

    #[test]
    fn non_utf8_streams_are_text_with_explicit_lossy_display_guidance() {
        for (stdout, stderr) in [(vec![0xff], vec![]), (vec![], vec![0xff])] {
            let output = ProcessRunnerOutput::from_bytes(
                &intent(),
                ProcessExitStatus::Exited(0),
                stdout,
                false,
                stderr,
                false,
            )
            .expect("binary output");
            let stream = if output.stdout_is_utf8() {
                "stderr"
            } else {
                "stdout"
            };
            assert_eq!(
                model_text(&output),
                format!(
                    "exit 0\n{stream} (non-UTF-8):\n\u{FFFD}\nguidance:\n{NON_UTF8_GUIDANCE} {OUTPUT_RECOVERY_GUIDANCE}"
                )
            );
        }
    }

    #[test]
    fn running_process_names_its_pid_and_keeps_the_turn_free() {
        let output = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Running,
            "listening\n",
            false,
            "",
            false,
        )
        .expect("output")
        .with_running_pid(42)
        .with_background_process_id(
            BackgroundProcessId::new("bg-1").expect("background process id"),
        );
        assert!(output.ok());
        assert_eq!(output.running_pid(), Some(42));
        assert_eq!(
            output
                .background_process_id()
                .map(BackgroundProcessId::as_str),
            Some("bg-1")
        );
        assert_eq!(
            model_text(&output),
            format!(
                "still running pid 42 id bg-1\nstdout:\nlistening\nguidance:\n{STILL_RUNNING_GUIDANCE}"
            )
        );
    }

    #[test]
    fn foreground_wait_timeout_renders_non_killing_harness_guidance() {
        let output = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Running,
            "building crate...\n",
            false,
            "",
            false,
        )
        .expect("output")
        .with_running_pid(99)
        .with_background_process_id(
            BackgroundProcessId::new("bg-2").expect("background process id"),
        )
        .with_wait_timed_out_secs(120);

        assert!(output.ok());
        assert_eq!(output.wait_timed_out_secs(), Some(120));
        let text = model_text(&output);
        assert!(
            text.starts_with("still running (waited 120s, not killed) pid 99 id bg-2\n"),
            "{text}"
        );
        assert!(text.contains("building crate...\n"), "{text}");
        assert!(text.contains("NOT killed"), "{text}");
        assert!(text.contains("read_background_process"), "{text}");
        assert!(text.contains("stop_background_process"), "{text}");
        assert!(text.contains("timeout_secs"), "{text}");
    }

    #[test]
    fn exceptional_completion_distinguishes_not_started_from_possible_side_effects() {
        for status in [
            ProcessExitStatus::FailedToStart,
            ProcessExitStatus::Cancelled,
            ProcessExitStatus::DomainFailed,
        ] {
            let output = ProcessRunnerOutput::new(&intent(), status, "", false, "error", false)
                .expect("output");
            let text = model_text(&output);
            assert!(text.contains("stderr:\nerror"));
            match status {
                ProcessExitStatus::FailedToStart => assert!(text.contains("did not start")),
                ProcessExitStatus::Running => {
                    assert!(text.contains("still running"));
                    assert!(text.contains("does not stop it"));
                }
                _ => assert!(text.contains("verify its state before retrying")),
            }
        }
    }

    #[test]
    fn derived_model_text_matches_exited_output_and_skips_running_pids() {
        let shell_intent = ProcessActionIntent::new(
            vec!["bash".to_owned(), "-lc".to_owned(), "echo hello".to_owned()],
            None,
            ProcessEnvPolicy::empty(),
            None,
            4096,
            4096,
        )
        .expect("valid shell intent");
        let exited = ProcessRunnerOutput::new(
            &shell_intent,
            ProcessExitStatus::Exited(0),
            "hello\n",
            false,
            "warn\n",
            false,
        )
        .expect("output");
        let content = result_content(
            &shell_intent,
            &exited,
            crate::ProcessPermissionProfileId::READ_ONLY,
            None,
            false,
        );
        let sanitized = crate::process::sanitize_process_output_for_journal(content.full());
        assert!(!sanitized.as_str().contains("permission_profile_id"));
        assert!(!sanitized.as_str().contains("input_evidence"));
        assert!(!sanitized.as_str().contains("script_fingerprint"));
        assert_eq!(
            crate::process::derived_process_model_text(sanitized.as_str()).as_deref(),
            Some(model_text(&exited).as_str())
        );

        let running = ProcessRunnerOutput::new(
            &intent(),
            ProcessExitStatus::Running,
            "listening",
            false,
            "",
            false,
        )
        .expect("output")
        .with_running_pid(42);
        let running_content = result_content(
            &intent(),
            &running,
            crate::ProcessPermissionProfileId::READ_ONLY,
            None,
            false,
        );
        assert_eq!(
            crate::process::derived_process_model_text(running_content.full().as_str()),
            None
        );
    }

    #[test]
    fn head_tail_log_path_renders_identically_for_live_and_journal_replay_and_detects_tail_sandbox_denial()
     {
        let output = ProcessRunnerOutput::from_captured_streams(
            &intent(),
            ProcessExitStatus::Exited(1),
            crate::CapturedProcessStream {
                head_data: b"build start\n".to_vec(),
                tail_data: Some(b"error[E0308]: mismatched types\n".to_vec()),
                total_bytes: 120_000,
                truncated: true,
                omitted_range: Some((12, 119_969)),
                omitted_lines: Some(3_200),
                log_path: Some(std::path::PathBuf::from("/tmp/merry-logs/p1-stdout.log")),
                log_rotated: true,
            },
            crate::CapturedProcessStream {
                head_data: b"compiling...\n".to_vec(),
                tail_data: Some(b"fatal: Permission denied\n".to_vec()),
                total_bytes: 90_000,
                truncated: true,
                omitted_range: Some((13, 89_975)),
                omitted_lines: None,
                log_path: Some(std::path::PathBuf::from("/tmp/merry-logs/p1-stderr.log")),
                log_rotated: false,
            },
        )
        .expect("captured output");

        let live = render_process_model_text(&output, false);
        assert!(live.contains("build start\n"), "{live}");
        assert!(
            live.contains(
                "[... 3200 lines / 119957 bytes omitted (bytes 12..119969 of 120000) ...]"
            ),
            "{live}"
        );
        assert!(
            live.contains("[... 89962 bytes omitted (bytes 13..89975 of 90000) ...]"),
            "{live}"
        );
        assert!(live.contains("error[E0308]: mismatched types\n"), "{live}");
        assert!(
            live.contains(
                "full log: /tmp/merry-logs/p1-stdout.log (rotated; older segment in /tmp/merry-logs/p1-stdout.log.prev)"
            ),
            "{live}"
        );
        assert!(
            live.contains("full log: /tmp/merry-logs/p1-stderr.log"),
            "{live}"
        );
        assert!(
            live.contains("run_process with rg, tail, sed, or head"),
            "{live}"
        );

        let content = result_content(
            &intent(),
            &output,
            crate::ProcessPermissionProfileId::READ_ONLY,
            None,
            false,
        );
        let sanitized = crate::process::sanitize_process_output_for_journal(content.full());
        assert_eq!(
            crate::process::derived_process_model_text(sanitized.as_str()).as_deref(),
            Some(live.as_str()),
            "journal dedup & replay must match live head+tail+log_path rendering byte-for-byte"
        );

        // Sandbox denial marker present ONLY in stderr_tail_text must still be detected.
        let sandboxed_text = render_process_model_text(&output, true);
        assert!(
            sandboxed_text.contains("permissions.paths"),
            "{sandboxed_text}"
        );
    }

    #[test]
    fn carriage_return_progress_bars_collapse_in_model_text_while_preserving_crlf_and_raw_artifact()
    {
        let output = ProcessRunnerOutput::from_captured_streams(
            &intent(),
            ProcessExitStatus::Exited(0),
            crate::CapturedProcessStream {
                head_data: b"header\r\n10%\r50%\r100%\n".to_vec(),
                tail_data: Some(b"frame1\rframe2\r\nsummary\r".to_vec()),
                total_bytes: 500,
                truncated: true,
                omitted_range: Some((21, 477)),
                omitted_lines: Some(9),
                log_path: None,
                log_rotated: false,
            },
            crate::CapturedProcessStream::default(),
        )
        .expect("captured output");

        let live = model_text(&output);
        assert!(
            live.contains(
                "stdout (truncated):\nheader\r\n100%\n[... 9 lines / 456 bytes omitted (bytes 21..477 of 500) ...]\nframe2\r\nsummary"
            ),
            "{live}"
        );
        assert!(!live.contains("10%"), "{live}");
        assert!(!live.contains("frame1"), "{live}");

        let content = result_content(
            &intent(),
            &output,
            crate::ProcessPermissionProfileId::READ_ONLY,
            None,
            false,
        );
        // Raw artifact preserves original '\r' bytes verbatim.
        assert!(content.full().as_str().contains(r"10%\r50%\r100%\n"));
        assert!(content.full().as_str().contains(r"frame1\rframe2\r\n"));
        // Journal replay matches live collapsed model text byte-for-byte.
        let sanitized = crate::process::sanitize_process_output_for_journal(content.full());
        assert_eq!(
            crate::process::derived_process_model_text(sanitized.as_str()).as_deref(),
            Some(live.as_str())
        );

        // Legacy envelope without `omitted_lines` falls back cleanly without "lines /".
        let legacy = r#"{"kind":"process_action","status":{"kind":"exited","code":0},"stdout":{"text":"a\n","tail_text":"b\n","total_bytes":100,"truncated":true,"omitted_range":[2,98]}}"#;
        let replayed = crate::process::derived_process_model_text(legacy).expect("legacy replay");
        assert!(
            replayed.contains("[... 96 bytes omitted (bytes 2..98 of 100) ...]"),
            "{replayed}"
        );
        assert!(!replayed.contains("lines /"), "{replayed}");
    }
}
