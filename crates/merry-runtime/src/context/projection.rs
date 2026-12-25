use super::{CompactedCheckpoint, ContextEntry, ContextError, SessionContextSnapshot};
use crate::token_estimate::estimate_text_tokens;

/// Compiles allowlisted structured runtime state into a deterministic context snapshot.
///
/// Public callers must compile from a session-owned snapshot, not from an
/// arbitrary entry list.
///
/// ```compile_fail
/// use merry_runtime::{ContextCompiler, ContextEntry};
///
/// let compiler = ContextCompiler::new();
/// let entries: Vec<ContextEntry> = Vec::new();
///
/// let _ = compiler.compile(entries);
/// ```
#[derive(Debug, Default)]
pub struct ContextCompiler;

impl ContextCompiler {
    /// Creates a context compiler with default deterministic ordering.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Compiles structured context entries deterministically.
    ///
    /// Output ordering is deterministic for a given snapshot. The resulting
    /// [`CompiledContext`] is a runtime-owned intermediate, not a stable prompt
    /// format for provider adapters.
    pub fn compile(
        &self,
        snapshot: &SessionContextSnapshot,
    ) -> Result<CompiledContext, ContextError> {
        compile_entries(snapshot.entries(), snapshot.compacted_checkpoint())
    }

    pub(crate) fn compile_without_compacted_checkpoint(
        &self,
        snapshot: &SessionContextSnapshot,
    ) -> Result<CompiledContext, ContextError> {
        compile_entries(snapshot.entries(), None)
    }
}

fn compile_entries(
    entries: &[ContextEntry],
    compacted_checkpoint: Option<&CompactedCheckpoint>,
) -> Result<CompiledContext, ContextError> {
    let mut sections = Vec::with_capacity(entries.len());

    for entry in entries {
        match entry {
            ContextEntry::Summary(summary) => {
                sections.push(CompiledContextSection::Summary {
                    id: summary.id().to_owned(),
                    text: summary.text().to_owned(),
                });
            }
        }
    }

    sections.sort_by(|left, right| left.sort_key().cmp(&right.sort_key()));

    Ok(CompiledContext {
        sections,
        checkpoint: ContextCheckpointSegment::new(compacted_checkpoint.cloned()),
    })
}

/// Reproducible compiled context snapshot.
///
/// This is a deterministic runtime intermediate for MVP request compilation.
/// It is not a stable serialized prompt contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledContext {
    sections: Vec<CompiledContextSection>,
    checkpoint: ContextCheckpointSegment,
}

impl CompiledContext {
    /// Ordered public compiled context sections.
    ///
    /// This summary-only view excludes crate-internal projections such as
    /// compacted checkpoints.
    #[must_use]
    pub fn sections(&self) -> &[CompiledContextSection] {
        &self.sections
    }

    /// Stable text snapshot for tests and future adapter work.
    ///
    /// The string is deterministic for a compiled snapshot, but it is a helper
    /// representation rather than a stable provider prompt format.
    #[must_use]
    pub fn to_snapshot(&self) -> String {
        let mut lines = Vec::new();

        self.checkpoint.append_prompt_lines(&mut lines);
        self.append_body_prompt_lines(&mut lines);

        lines.join("\n")
    }

    pub(crate) fn checkpoint_snapshot(&self) -> String {
        let mut lines = Vec::new();
        self.checkpoint.append_prompt_lines(&mut lines);
        lines.join("\n")
    }

    pub(crate) fn body_snapshot(&self) -> String {
        let mut lines = Vec::new();
        self.append_body_prompt_lines(&mut lines);
        lines.join("\n")
    }

    fn append_body_prompt_lines(&self, lines: &mut Vec<String>) {
        for section in &self.sections {
            match section {
                CompiledContextSection::Summary { id, text } => {
                    lines.push(format!("summary:{id}"));
                    lines.push(format!("text:{text}"));
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ContextCheckpointSegment {
    checkpoint: Option<CompactedCheckpoint>,
}

const COMPACTED_CHECKPOINT_HEADER: &str = "compacted-checkpoint:";
const COMPACTED_CHECKPOINT_GUIDANCE: &str = "guidance:This summary is the record of the turns that were removed. Continue from it, and carry it into the next compaction. Re-read workspace files before editing code. A compaction segment named in the summary is the verbatim transcript.";
const COMPACTED_CHECKPOINT_TEXT_PREFIX: &str = "text:";

pub(crate) fn compacted_checkpoint_wrapper_token_ceiling() -> u64 {
    let wrapper = format!(
        "{COMPACTED_CHECKPOINT_HEADER}\n{COMPACTED_CHECKPOINT_GUIDANCE}\n{COMPACTED_CHECKPOINT_TEXT_PREFIX}"
    );
    estimate_text_tokens(&wrapper).saturating_add(1)
}

impl ContextCheckpointSegment {
    fn new(checkpoint: Option<CompactedCheckpoint>) -> Self {
        Self { checkpoint }
    }

    fn append_prompt_lines(&self, lines: &mut Vec<String>) {
        if let Some(checkpoint) = &self.checkpoint {
            lines.push(COMPACTED_CHECKPOINT_HEADER.to_owned());
            lines.push(COMPACTED_CHECKPOINT_GUIDANCE.to_owned());
            lines.push(format!(
                "{COMPACTED_CHECKPOINT_TEXT_PREFIX}{}",
                checkpoint.text()
            ));
        }
    }
}

/// A section in the compiled context snapshot.
///
/// The public compiled section view is summary-only in the MVP. Crate-internal
/// projections remain available to runtime-owned provider request compilation
/// and in [`CompiledContext::to_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledContextSection {
    /// Dynamic runtime context summary or note.
    Summary {
        /// Stable summary identifier.
        id: String,
        /// Summary text.
        text: String,
    },
}

impl CompiledContextSection {
    fn sort_key(&self) -> (&str, &str) {
        match self {
            Self::Summary { id, .. } => ("summary", id.as_str()),
        }
    }
}
