use crate::herdr::{HerdrHandle, HerdrState, format_permission_blocked_message};
use crate::permission_prompt::{
    PermissionOptionAction, PermissionReviewPresentation, PermissionReviewView,
    format_permission_prompt_for_view, headless_choice_prompt, validate_host_user_note,
};
use crate::program_status::{ProgramStatusHandle, ProgramStatusKind, ProgramStatusReport};
use crate::workspace_permissions::WorkspacePermissionsStore;
use merry::paths::HostPathPolicy;
use merry::permissions::{
    ApprovalScope, ChannelPermissionAdmissionSource, PermissionReviewChannel,
    PermissionReviewRequest,
};
use std::{io, path::PathBuf, sync::Arc};
use terminal::open_review_terminal;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

mod terminal;

/// Where a headless run reads permission-review answers from.
///
/// `merry run -` reads the task from stdin to end-of-file, so stdin can no
/// longer carry answers: reusing it would read that end-of-file and silently
/// deny every request. Those runs answer on the controlling terminal instead,
/// and deny with an explicit reason when the process has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewInputChannel {
    Stdin,
    ControllingTerminal,
}

/// Terminal paths tried, in order, for a run whose task came from stdin.
///
/// `/dev/tty` is the controlling terminal.
fn review_terminal_paths() -> Vec<PathBuf> {
    vec![PathBuf::from("/dev/tty")]
}

/// Reason recorded when a run has no channel to answer permission review on.
const NO_REVIEW_INPUT_REASON: &str =
    "headless permission review had no input channel; defaulting to deny";

/// Operator-facing note explaining why a request was denied unanswered.
const NO_REVIEW_INPUT_NOTICE: &str = concat!(
    "\nNo input channel for permission review: the task was read from stdin and ",
    "no terminal is available to answer on. Denying. Pass the task on the command ",
    "line, or use --auto-fallback deny, --permission-mode deny, or --always-approve, for runs without a terminal.\n"
);

#[derive(Clone)]
struct HeadlessWorkspacePersistence {
    store: WorkspacePermissionsStore,
    workspace_root: PathBuf,
    host_path_policy: HostPathPolicy,
}

pub(crate) struct HeadlessPermissionReviewer {
    source: Arc<ChannelPermissionAdmissionSource>,
    requests: mpsc::Receiver<PermissionReviewRequest>,
    cancellation: CancellationToken,
    herdr: HerdrHandle,
    program_status: ProgramStatusHandle,
    presentation: PermissionReviewPresentation,
    workspace_persistence: Option<HeadlessWorkspacePersistence>,
}

pub(crate) struct HeadlessPermissionReviewTask {
    cancellation: CancellationToken,
    handle: JoinHandle<io::Result<()>>,
}

impl HeadlessPermissionReviewer {
    pub(crate) fn new() -> Self {
        let (source, requests) = PermissionReviewChannel::new(8).into_parts();
        Self {
            source,
            requests,
            cancellation: CancellationToken::new(),
            herdr: HerdrHandle::disabled(),
            program_status: ProgramStatusHandle::disabled(),
            presentation: PermissionReviewPresentation::default(),
            workspace_persistence: None,
        }
    }

    pub(crate) fn with_herdr(mut self, herdr: HerdrHandle) -> Self {
        self.herdr = herdr;
        self
    }

    pub(crate) fn with_program_status(mut self, program_status: ProgramStatusHandle) -> Self {
        self.program_status = program_status;
        self
    }

    pub(crate) fn with_presentation(mut self, presentation: PermissionReviewPresentation) -> Self {
        self.presentation = presentation;
        self
    }

    pub(crate) fn with_workspace_persistence(
        mut self,
        store: WorkspacePermissionsStore,
        workspace_root: PathBuf,
        host_path_policy: HostPathPolicy,
    ) -> Self {
        self.workspace_persistence = Some(HeadlessWorkspacePersistence {
            store,
            workspace_root,
            host_path_policy,
        });
        self
    }

    pub(crate) fn source(&self) -> Arc<ChannelPermissionAdmissionSource> {
        Arc::clone(&self.source)
    }

    pub(crate) fn start(self, channel: ReviewInputChannel) -> HeadlessPermissionReviewTask {
        self.start_with_terminal_paths(channel, review_terminal_paths())
    }

    /// [`Self::start`] with the terminal paths a stdin task may answer on.
    pub(crate) fn start_with_terminal_paths(
        self,
        channel: ReviewInputChannel,
        terminal_paths: Vec<PathBuf>,
    ) -> HeadlessPermissionReviewTask {
        let Self {
            requests,
            cancellation,
            herdr,
            program_status,
            presentation,
            workspace_persistence,
            ..
        } = self;
        let task_cancellation = cancellation.clone();
        let config = HeadlessReviewConfig {
            cancellation: task_cancellation,
            herdr,
            program_status,
            presentation,
            workspace_persistence,
        };
        let handle = tokio::spawn(async move {
            let input = open_review_input(channel, &terminal_paths);
            run_headless_permission_review(requests, input, tokio::io::stderr(), config).await
        });
        HeadlessPermissionReviewTask {
            cancellation,
            handle,
        }
    }
}

impl HeadlessPermissionReviewTask {
    pub(crate) async fn finish(self) -> io::Result<()> {
        self.cancellation.cancel();
        match self.handle.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(format!(
                "headless permission review task failed: {error}"
            ))),
        }
    }
}

/// Opens the reader that answers permission reviews for this run.
///
/// A run whose task came from stdin has already consumed that stream, so it
/// falls back to the first terminal in `terminal_paths` that opens. `None`
/// means review has no way to ask, which is reported per request rather than
/// silently defaulting to deny.
fn open_review_input(
    channel: ReviewInputChannel,
    terminal_paths: &[PathBuf],
) -> Option<Box<dyn AsyncBufRead + Unpin + Send>> {
    match channel {
        ReviewInputChannel::Stdin => Some(Box::new(BufReader::new(tokio::io::stdin()))),
        ReviewInputChannel::ControllingTerminal => open_review_terminal(terminal_paths),
    }
}

struct HeadlessReviewConfig {
    cancellation: CancellationToken,
    herdr: HerdrHandle,
    program_status: ProgramStatusHandle,
    presentation: PermissionReviewPresentation,
    workspace_persistence: Option<HeadlessWorkspacePersistence>,
}

struct HeadlessReviewContext<'a> {
    cancellation: &'a CancellationToken,
    herdr: &'a HerdrHandle,
    program_status: &'a ProgramStatusHandle,
    presentation: PermissionReviewPresentation,
    workspace_persistence: Option<&'a HeadlessWorkspacePersistence>,
}

async fn run_headless_permission_review<R, W>(
    mut requests: mpsc::Receiver<PermissionReviewRequest>,
    mut input: Option<R>,
    output: W,
    config: HeadlessReviewConfig,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut output = BufWriter::new(output);
    let context = HeadlessReviewContext {
        cancellation: &config.cancellation,
        herdr: &config.herdr,
        program_status: &config.program_status,
        presentation: config.presentation,
        workspace_persistence: config.workspace_persistence.as_ref(),
    };

    loop {
        let Some(request) = (tokio::select! {
            biased;
            () = config.cancellation.cancelled() => None,
            request = requests.recv() => request,
        }) else {
            return Ok(());
        };

        if request.is_cancelled() {
            continue;
        }
        review_request(request, input.as_mut(), &mut output, &context).await?;
    }
}

async fn review_request<R, W>(
    request: PermissionReviewRequest,
    input: Option<&mut R>,
    output: &mut W,
    context: &HeadlessReviewContext<'_>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let view =
        PermissionReviewView::from_request_with_presentation(&request, 1, context.presentation);
    output
        .write_all(format_permission_prompt_for_view(&view).as_bytes())
        .await?;
    output.flush().await?;

    let decision = match input {
        Some(input) => {
            let message = format_permission_blocked_message(&view.command);
            context.program_status.report(ProgramStatusReport::blocked(
                ProgramStatusKind::Permission,
                &message,
            ));
            context
                .herdr
                .report_state(HerdrState::Blocked, Some(message));
            let decision =
                read_headless_decision(input, output, &view, context.cancellation).await?;
            if decision != HeadlessDecision::Cancelled {
                context.herdr.report_state(HerdrState::Working, None);
                context
                    .program_status
                    .report(ProgramStatusReport::working());
            }
            decision
        }
        None => HeadlessDecision::NoInputChannel,
    };
    match decision {
        HeadlessDecision::Approve {
            scope,
            persist_workspace,
            note,
        } => {
            if persist_workspace
                && let Some(persistence) = context.workspace_persistence
                && let Err(error) = persistence
                    .store
                    .record_approved_request_async(
                        persistence.workspace_root.clone(),
                        request.request().clone(),
                        request.host_fallback_reason().cloned(),
                        note.clone(),
                        persistence.host_path_policy.clone(),
                    )
                    .await
            {
                let warning = format!(
                    "Warning: could not save workspace permission (approved for this session only): {error}\n"
                );
                output.write_all(warning.as_bytes()).await?;
                output.flush().await?;
            }
            request
                .approve_with_scope_and_note(
                    scope,
                    "approved by headless command-line review",
                    note,
                )
                .map_err(|error| {
                    io::Error::other(format!(
                        "failed to approve headless permission review: {error}"
                    ))
                })
        }
        HeadlessDecision::Deny { note } => request
            .deny_with_note("denied by headless command-line review", note)
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review: {error}"
                ))
            }),
        HeadlessDecision::InputEnded => request
            .deny("headless permission review input ended; defaulting to deny")
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review at input EOF: {error}"
                ))
            }),
        HeadlessDecision::NoInputChannel => {
            output.write_all(NO_REVIEW_INPUT_NOTICE.as_bytes()).await?;
            output.flush().await?;
            request.deny(NO_REVIEW_INPUT_REASON).map_err(|error| {
                io::Error::other(format!(
                    "failed to deny headless permission review without an input channel: {error}"
                ))
            })
        }
        HeadlessDecision::Cancelled => {
            let _ = request.deny("headless permission review was cancelled");
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HeadlessDecision {
    Approve {
        scope: ApprovalScope,
        persist_workspace: bool,
        note: Option<String>,
    },
    Deny {
        note: Option<String>,
    },
    InputEnded,
    NoInputChannel,
    Cancelled,
}

async fn read_headless_decision<R, W>(
    input: &mut R,
    output: &mut W,
    view: &PermissionReviewView,
    cancellation: &CancellationToken,
) -> io::Result<HeadlessDecision>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(HeadlessDecision::Cancelled),
            result = input.read_line(&mut line) => result?,
        };

        if bytes_read == 0 {
            return Ok(HeadlessDecision::InputEnded);
        }

        match parse_decision(&line, view) {
            Ok(decision) => return Ok(decision),
            Err(prefix) => {
                let prompt = format!("{prefix}Invalid choice. {}", headless_choice_prompt(view));
                output.write_all(prompt.as_bytes()).await?;
                output.flush().await?;
            }
        }
    }
}

fn parse_decision(
    value: &str,
    view: &PermissionReviewView,
) -> Result<HeadlessDecision, &'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        let default_action = view
            .options
            .get(view.default_option_index())
            .map_or(PermissionOptionAction::Deny, |option| option.action);
        return Ok(decision_for_action(default_action, None));
    }

    let (token, rest) = split_choice_and_note(trimmed);
    let note = validate_host_user_note(rest)?;
    let action = match token.to_ascii_lowercase().as_str() {
        "1" => view.options.first().map(|option| option.action),
        "2" => view.options.get(1).map(|option| option.action),
        "3" => view.options.get(2).map(|option| option.action),
        "4" => view.options.get(3).map(|option| option.action),
        "y" | "yes" | "o" | "once" => Some(PermissionOptionAction::AllowOnce),
        "s" | "session" => {
            if view.allows_session_scope {
                Some(PermissionOptionAction::AllowSession)
            } else {
                return Err("Session scope is disabled for this request. ");
            }
        }
        "w" | "workspace" => {
            if view.allows_workspace_persistence {
                Some(PermissionOptionAction::AllowWorkspace)
            } else {
                return Err("Workspace persistence is disabled for this request. ");
            }
        }
        "n" | "no" | "d" | "deny" => Some(PermissionOptionAction::Deny),
        _ => None,
    };
    let Some(action) = action else {
        return Err("");
    };
    Ok(decision_for_action(action, note))
}

fn decision_for_action(action: PermissionOptionAction, note: Option<String>) -> HeadlessDecision {
    match action {
        PermissionOptionAction::AllowOnce => HeadlessDecision::Approve {
            scope: ApprovalScope::Once,
            persist_workspace: false,
            note,
        },
        PermissionOptionAction::AllowSession => HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: false,
            note,
        },
        PermissionOptionAction::AllowWorkspace => HeadlessDecision::Approve {
            scope: ApprovalScope::Session,
            persist_workspace: true,
            note,
        },
        PermissionOptionAction::Deny => HeadlessDecision::Deny { note },
    }
}

fn split_choice_and_note(trimmed: &str) -> (&str, &str) {
    let split_at = trimmed
        .find(|ch: char| ch.is_whitespace() || ch == ':')
        .unwrap_or(trimmed.len());
    let token = &trimmed[..split_at];
    let rest = trimmed[split_at..].trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    (token, rest)
}

#[cfg(test)]
mod tests;
