use crate::tui::input::TextInput;
use merry::events::{QueuedInputsView, ToolCallId};
use std::time::Duration;
use tokio::time::Instant;

const TOOL_PREVIEW_MAX_LINES: usize = 5;
const LIVE_OUTPUT_MAX_LINES: usize = 8;
const TOOL_PREVIEW_MAX_LINE_CHARS: usize = 180;
/// Maximum diff lines stored and rendered per file in a timeline patch preview.
pub(crate) const MAX_EXPANDED_PATCH_LINES: usize = 60;

/// A bounded display preview; complete tool output remains in the runtime transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutputPreview {
    pub(crate) lines: Vec<String>,
    pub(crate) truncated: bool,
}

impl ToolOutputPreview {
    /// Keeps five nonempty lines of at most 180 Unicode scalar values each.
    /// Records character, line, or upstream truncation without retaining full output.
    pub(crate) fn new<'a>(lines: impl Iterator<Item = &'a str>, source_truncated: bool) -> Self {
        let mut output_lines = lines.filter(|line| !line.trim().is_empty());
        let mut lines = Vec::new();
        let mut truncated = source_truncated;
        for line in output_lines.by_ref().take(TOOL_PREVIEW_MAX_LINES) {
            let mut characters = line.chars();
            lines.push(
                characters
                    .by_ref()
                    .take(TOOL_PREVIEW_MAX_LINE_CHARS)
                    .collect(),
            );
            truncated |= characters.next().is_some();
        }
        Self {
            lines,
            truncated: truncated || output_lines.next().is_some(),
        }
    }
}

/// Distinguishes cancellation from failures without a nonzero exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandFailure {
    Cancelled,
    Failed,
}

/// Bounded rolling tail of live output while a command is still running.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LiveCommandOutput {
    lines: Vec<String>,
    partial: String,
    older_lines_dropped: bool,
}

impl LiveCommandOutput {
    pub(crate) fn append(&mut self, delta: &str) {
        for ch in delta.chars() {
            if ch == '\n' || ch == '\r' {
                self.flush_partial();
            } else if (!ch.is_control() || ch == '\t')
                && self.partial.chars().count() < TOOL_PREVIEW_MAX_LINE_CHARS
            {
                self.partial.push(ch);
            }
        }
    }

    pub(crate) fn has_output(&self) -> bool {
        !self.lines.is_empty() || !self.partial.trim().is_empty()
    }

    /// Returns `(latest_lines, older_lines_omitted)` in chronological order so
    /// the newest output always stays at the bottom (matching live Thinking).
    pub(crate) fn latest_tail(&self) -> (Vec<String>, bool) {
        let mut lines = self.lines.clone();
        let mut omitted = self.older_lines_dropped;
        if !self.partial.trim().is_empty() {
            if lines.len() >= LIVE_OUTPUT_MAX_LINES {
                lines.remove(0);
                omitted = true;
            }
            lines.push(self.partial.clone());
        }
        (lines, omitted)
    }

    fn flush_partial(&mut self) {
        let line = std::mem::take(&mut self.partial);
        if line.trim().is_empty() {
            return;
        }
        if self.lines.len() >= LIVE_OUTPUT_MAX_LINES {
            self.lines.remove(0);
            self.older_lines_dropped = true;
        }
        self.lines.push(line);
    }
}

/// Projects command lifecycle events without owning process execution or runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandView {
    Running {
        detail: String,
        started_at: Instant,
        live_preview: LiveCommandOutput,
        /// Presentation fold. Starts collapsed and opens on click when live output exists.
        expanded: bool,
    },
    Finished {
        detail: String,
        exit_code: Option<i64>,
        failure: Option<CommandFailure>,
        preview: ToolOutputPreview,
        command: String,
        cwd: String,
        call_id: ToolCallId,
        elapsed: Option<Duration>,
        /// Presentation fold. Finished commands start closed and open on click.
        expanded: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueuePreviewItem {
    pub(crate) id: u64,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct QueuePreviewState {
    pub(crate) items: Vec<QueuePreviewItem>,
    pub(crate) paused: bool,
}

impl QueuePreviewState {
    pub(super) fn from_inputs(inputs: QueuedInputsView) -> Self {
        Self {
            items: inputs
                .items
                .into_iter()
                .map(|item| QueuePreviewItem {
                    id: item.id,
                    text: item.text,
                })
                .collect(),
            paused: inputs.paused,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Active inline editor for one pending queue item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingQueueEditor {
    pub(crate) id: u64,
    pub(crate) input: TextInput,
    pub(crate) paused_before_edit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchLineKind {
    Context,
    Add,
    Remove,
}

/// File operation a completed `apply_patch` change reported.
///
/// Envelopes written before the field existed only described updates, so
/// [`PatchOperationView::Update`] is the default for replayed sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PatchOperationView {
    Add,
    #[default]
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchLineView {
    pub(crate) kind: PatchLineKind,
    pub(crate) old_line: Option<usize>,
    pub(crate) new_line: Option<usize>,
    pub(crate) text: String,
}

impl PatchLineView {
    #[cfg(test)]
    pub(crate) fn context(text: impl Into<String>, line: Option<usize>) -> Self {
        Self {
            kind: PatchLineKind::Context,
            old_line: line,
            new_line: line,
            text: text.into(),
        }
    }

    pub(crate) fn add(text: impl Into<String>, new_line: Option<usize>) -> Self {
        Self {
            kind: PatchLineKind::Add,
            old_line: None,
            new_line,
            text: text.into(),
        }
    }

    pub(crate) fn remove(text: impl Into<String>, old_line: Option<usize>) -> Self {
        Self {
            kind: PatchLineKind::Remove,
            old_line,
            new_line: None,
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchChangeView {
    pub(crate) path: String,
    pub(crate) operation: PatchOperationView,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) hunks: usize,
    pub(crate) lines_before: usize,
    pub(crate) lines_after: usize,
    pub(crate) bytes_before: usize,
    pub(crate) bytes_after: usize,
    pub(crate) lines: Vec<PatchLineView>,
    /// Diff lines omitted beyond [`MAX_EXPANDED_PATCH_LINES`] when projecting into the timeline.
    pub(crate) omitted_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TimelineItem {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    /// Live model reasoning. `elapsed` is set when the turn leaves thinking.
    Thinking {
        text: String,
        started_at: Instant,
        elapsed: Option<Duration>,
        expanded: bool,
    },
    Muted {
        title: String,
        detail: String,
    },
    Command {
        view: CommandView,
    },
    /// Active non-process tool call (`read_file`, `apply_patch`, `MCP`, etc.).
    /// Shares the same spinner, soft lavender-pink flow shimmer, and single-line
    /// collapse behavior as running shell commands.
    ToolRunning {
        title: String,
        detail: String,
        started_at: Instant,
        expanded: bool,
    },
    Read {
        title: String,
        preview: ToolOutputPreview,
        /// Presentation fold. Starts collapsed to one line and opens on click.
        expanded: bool,
    },
    LocalCommand {
        title: String,
        body: String,
    },
    Expanded {
        title: String,
        body: String,
        /// Presentation fold. Starts collapsed to one line and opens on click.
        expanded: bool,
    },
    Diagnostic {
        title: String,
        body: String,
    },
    Patch {
        changes: Vec<PatchChangeView>,
        /// Presentation fold. Starts collapsed to one line per file and opens on click to reveal the colored diff.
        expanded: bool,
    },
    /// Clickable subagent summary card linked to the interactive Subagent Takeover View.
    Subagent {
        agent_id: String,
        task_id: String,
    },
    /// Semantic batch of parallel tool calls (or contiguous historical read-only exploration).
    ToolBatch(ToolBatchView),
    /// Cohesive Main Crew Card absorbing `spawn_subagents` and spawned children.
    SubagentCrew(SubagentCrewView),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolBatchChildKind {
    Read,
    Search,
    ReadOnlyMcp,
    Patch,
    Run,
    Other,
}

impl ToolBatchChildKind {
    pub(crate) fn is_read_only_exploration(self) -> bool {
        matches!(self, Self::Read | Self::Search | Self::ReadOnlyMcp)
    }
    pub(crate) fn is_mutation_or_exec(self) -> bool {
        matches!(self, Self::Patch | Self::Run)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolBatchChildStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl ToolBatchChildStatus {
    pub(crate) fn is_finished(self) -> bool {
        !matches!(self, Self::Running)
    }
    pub(crate) fn is_problem(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Interrupted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolBatchChild {
    pub(crate) kind: ToolBatchChildKind,
    pub(crate) target: String,
    pub(crate) status: ToolBatchChildStatus,
    pub(crate) item: TimelineItem,
    pub(crate) diagnostic_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolBatchView {
    pub(crate) children: Vec<ToolBatchChild>,
    pub(crate) started_at: Option<Instant>,
    pub(crate) elapsed: Option<Duration>,
    pub(crate) collapsed: bool,
    pub(crate) auto_collapse_disabled: bool,
}

impl ToolBatchView {
    pub(crate) fn has_running(&self) -> bool {
        self.children.iter().any(|c| !c.status.is_finished())
    }
    pub(crate) fn has_problem(&self) -> bool {
        self.children.iter().any(|c| c.status.is_problem())
    }
    pub(crate) fn is_pure_exploration(&self) -> bool {
        !self.children.is_empty()
            && self
                .children
                .iter()
                .all(|c| c.kind.is_read_only_exploration())
    }
    pub(crate) fn has_mutation_or_exec(&self) -> bool {
        self.children.iter().any(|c| c.kind.is_mutation_or_exec())
    }
    pub(crate) fn apply_semantic_fold_on_completion(&mut self) {
        if self.has_running() {
            return;
        }
        if self.elapsed.is_none() {
            self.elapsed = self.started_at.map(|s| s.elapsed());
        }
        if self.auto_collapse_disabled || self.has_problem() {
            self.collapsed = false;
            return;
        }
        let has_explore = self
            .children
            .iter()
            .any(|c| c.kind.is_read_only_exploration());
        self.collapsed = self.is_pure_exploration() || (self.has_mutation_or_exec() && has_explore);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentCrewNoticeKind {
    /// Transient informational handoff hint (e.g., foreground wait timed out or
    /// yielded for steering while subagents continue in the background).
    /// Rendered muted and auto-cleared once every agent in the crew settles.
    Info,
    /// Persistent warning (e.g., rejected spawn, failed partial spawn, or
    /// user-cancelled wait). Rendered with warning styling and preserved after
    /// settlement.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentCrewNotice {
    pub(crate) kind: SubagentCrewNoticeKind,
    pub(crate) text: String,
}

impl SubagentCrewNotice {
    pub(crate) fn info(text: impl Into<String>) -> Option<Self> {
        Self::new(SubagentCrewNoticeKind::Info, text)
    }

    pub(crate) fn warning(text: impl Into<String>) -> Option<Self> {
        Self::new(SubagentCrewNoticeKind::Warning, text)
    }

    fn new(kind: SubagentCrewNoticeKind, text: impl Into<String>) -> Option<Self> {
        let text = text.into();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| Self {
            kind,
            text: trimmed.to_owned(),
        })
    }

    pub(crate) const fn is_transient(&self) -> bool {
        matches!(self.kind, SubagentCrewNoticeKind::Info)
    }

    pub(crate) const fn is_warning(&self) -> bool {
        matches!(self.kind, SubagentCrewNoticeKind::Warning)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentCrewView {
    pub(crate) agent_ids: Vec<String>,
    pub(crate) pending_labels: Vec<String>,
    pub(crate) notice: Option<SubagentCrewNotice>,
    pub(crate) collapsed: bool,
}

impl SubagentCrewView {
    /// Single source of truth used by both `subagent_crew_width_profile` and
    /// `subagent_crew_lines` so cached height estimates always match rendered rows.
    pub(crate) fn visible_notice(&self) -> Option<&SubagentCrewNotice> {
        self.notice.as_ref().filter(|n| !n.text.trim().is_empty())
    }

    pub(crate) fn has_transient_notice(&self) -> bool {
        self.notice
            .as_ref()
            .is_some_and(SubagentCrewNotice::is_transient)
    }

    pub(crate) fn has_warning_notice(&self) -> bool {
        self.notice
            .as_ref()
            .is_some_and(SubagentCrewNotice::is_warning)
    }
}
