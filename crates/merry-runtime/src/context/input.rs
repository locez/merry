use super::ContextError;
use crate::memory::ActivatedMemory;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn validate_non_blank(field: &'static str, value: &str) -> Result<(), ContextError> {
    if value.trim().is_empty() {
        return Err(ContextError::BlankField { field });
    }

    Ok(())
}

fn sanitize_context_text(field: &'static str, value: String) -> Result<String, ContextError> {
    let cleaned = match crate::user_input::sanitize_freeform_text(&value) {
        std::borrow::Cow::Borrowed(_) => value,
        std::borrow::Cow::Owned(cleaned) => cleaned,
    };
    validate_non_blank(field, &cleaned)?;
    Ok(cleaned)
}

fn validate_no_control_characters(field: &'static str, value: &str) -> Result<(), ContextError> {
    if value
        .chars()
        .any(|character| character.is_control() && character != '\n' && character != '\t')
    {
        return Err(ContextError::InvalidControlCharacter { field });
    }

    Ok(())
}

pub(crate) fn stable_content_hash(bytes: &[u8]) -> String {
    let mut hash = FNV_OFFSET_BASIS;
    for byte in bytes {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME);
    }
    format!("fnv1a64:{hash:016x}")
}
/// Session-owned context state and internal projections.
///
/// The fields are private so public callers can compile only snapshots created
/// by the runtime session that owns context entries and crate-internal
/// projections.
///
/// Treat this as an opaque view of session state. It is cloneable for
/// deterministic compilation and tests, but external callers should not depend
/// on its internal storage shape.
///
/// ```compile_fail
/// use merry_runtime::{ContextEntry, SessionContextSnapshot};
///
/// let entries: Vec<ContextEntry> = Vec::new();
///
/// let _ = SessionContextSnapshot { entries };
/// ```
#[derive(Debug, Clone)]
pub struct SessionContextSnapshot {
    entries: Vec<ContextEntry>,
    memories: Vec<ActivatedMemory>,
    compacted_checkpoint: Option<CompactedCheckpoint>,
}

impl SessionContextSnapshot {
    pub(crate) fn new(
        entries: Vec<ContextEntry>,
        memories: Vec<ActivatedMemory>,
        compacted_checkpoint: Option<CompactedCheckpoint>,
    ) -> Self {
        Self {
            entries,
            memories,
            compacted_checkpoint,
        }
    }

    pub(super) fn entries(&self) -> &[ContextEntry] {
        &self.entries
    }

    pub(super) fn memories(&self) -> &[ActivatedMemory] {
        &self.memories
    }

    pub(super) fn compacted_checkpoint(&self) -> Option<&CompactedCheckpoint> {
        self.compacted_checkpoint.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn compacted_checkpoint_for_tests(&self) -> Option<&CompactedCheckpoint> {
        self.compacted_checkpoint.as_ref()
    }
}

/// Structured input item for the public context compiler view.
///
/// The MVP public view has only summary/note entries. Crate-internal projections,
/// including activated memory, are carried by [`SessionContextSnapshot`] rather
/// than exposed as public entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextEntry {
    /// A compact runtime context summary or dynamic note.
    Summary(ContextSummary),
}

impl ContextEntry {
    /// Creates a summary context entry.
    #[must_use]
    pub fn summary(summary: ContextSummary) -> Self {
        Self::Summary(summary)
    }

    pub(crate) fn as_summary(&self) -> &ContextSummary {
        match self {
            Self::Summary(summary) => summary,
        }
    }
}

/// Runtime-owned dynamic context note or summary entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSummary {
    id: String,
    text: String,
}

impl ContextSummary {
    /// Creates a validated context summary.
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Result<Self, ContextError> {
        let id = id.into();
        validate_non_blank("context summary id", &id)?;

        let text = text.into();
        validate_non_blank("context summary text", &text)?;

        Ok(Self { id, text })
    }

    /// Stable summary identifier used for deterministic ordering.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Text for this summary.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

fn check_byte_limit(field: &'static str, len: usize, max_bytes: usize) -> Result<(), ContextError> {
    if len > max_bytes {
        return Err(ContextError::PayloadTooLarge { field, max_bytes });
    }
    Ok(())
}

/// Hard maximum UTF-8 byte length across all global instruction sections.
pub const MAX_GLOBAL_INSTRUCTIONS_BYTES: usize = 64 * 1024;

const GLOBAL_INSTRUCTIONS_PREAMBLE: &str = "User-configured global instructions apply across workspaces unless overridden by stricter repository rules in `merry_project_rules` or the user's current request.";

/// One logical source section of user-trusted global instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalInstructionSection {
    source: String,
    text: String,
    content_hash: String,
}

impl GlobalInstructionSection {
    /// Creates a validated global instruction section.
    pub fn new(source: impl Into<String>, text: impl Into<String>) -> Result<Self, ContextError> {
        let source = source.into();
        validate_non_blank("global instructions source", &source)?;
        if source.chars().any(char::is_control) {
            return Err(ContextError::InvalidControlCharacter {
                field: "global instructions source",
            });
        }
        let text = sanitize_context_text("global instructions text", text.into())?;
        check_byte_limit(
            "global instructions text",
            text.len(),
            MAX_GLOBAL_INSTRUCTIONS_BYTES,
        )?;
        let content_hash = stable_content_hash(text.as_bytes());
        Ok(Self {
            source,
            text,
            content_hash,
        })
    }

    /// Logical source label for this section (for example `AGENTS.md` or `config.toml`).
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Sanitized global instruction text for this section.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// User-trusted global instructions projected into the cacheable stable request prefix.
///
/// Global instructions are loaded per run and never persisted in saved session state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalInstructions {
    sections: Vec<GlobalInstructionSection>,
    content_hash: String,
}

impl GlobalInstructions {
    /// Creates validated global instructions from one or more sections.
    pub fn new(sections: Vec<GlobalInstructionSection>) -> Result<Self, ContextError> {
        if sections.is_empty() {
            return Err(ContextError::BlankField {
                field: "global instructions",
            });
        }
        let mut total_bytes: usize = 0;
        let mut hash_input = Vec::new();
        for section in &sections {
            total_bytes = total_bytes.saturating_add(section.text.len());
            check_byte_limit(
                "global instructions",
                total_bytes,
                MAX_GLOBAL_INSTRUCTIONS_BYTES,
            )?;
            hash_input.extend_from_slice(section.source.as_bytes());
            hash_input.push(0);
            hash_input.extend_from_slice(section.content_hash.as_bytes());
            hash_input.push(0);
        }
        Ok(Self {
            sections,
            content_hash: stable_content_hash(&hash_input),
        })
    }

    /// Creates single-section global instructions.
    pub fn single(
        source: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<Self, ContextError> {
        Self::new(vec![GlobalInstructionSection::new(source, text)?])
    }

    /// Ordered global instruction sections.
    #[must_use]
    pub fn sections(&self) -> &[GlobalInstructionSection] {
        &self.sections
    }

    /// Deterministic fingerprint across all section sources and content hashes.
    #[must_use]
    pub fn content_hash(&self) -> &str {
        &self.content_hash
    }

    /// Combined UTF-8 byte length across all section texts.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.sections.iter().map(|section| section.text.len()).sum()
    }

    /// Renders the exact provider-neutral global-instructions stable-prefix block.
    #[must_use]
    pub fn to_stable_prefix_message_text(&self) -> String {
        let mut rendered = String::from(GLOBAL_INSTRUCTIONS_PREAMBLE);
        for section in &self.sections {
            rendered.push_str("\n\nglobal-instructions-source:");
            rendered.push_str(&section.source);
            rendered.push_str("\nglobal-instructions-content-hash:");
            rendered.push_str(&section.content_hash);
            rendered.push('\n');
            rendered.push_str(&section.text);
        }
        rendered
    }
}

/// Stable project instructions explicitly loaded by runtime construction.
///
/// Project rules are durable prompt policy such as `AGENTS.md`. They are not
/// ledger projection, context summaries, or tool-result observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRules {
    source_path: String,
    text: String,
    content_hash: String,
}

impl ProjectRules {
    /// Creates validated project rules for the stable request prefix.
    pub fn new(
        source_path: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<Self, ContextError> {
        let source_path = source_path.into();
        validate_non_blank("project rules source path", &source_path)?;
        validate_no_control_characters("project rules source path", &source_path)?;

        let text = sanitize_context_text("project rules text", text.into())?;

        let content_hash = stable_content_hash(text.as_bytes());
        Ok(Self {
            source_path,
            text,
            content_hash,
        })
    }

    /// Project-relative source path or label for these rules.
    #[must_use]
    pub fn source_path(&self) -> &str {
        &self.source_path
    }

    /// Exact project rules text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Stable non-cryptographic fingerprint of the rules text.
    #[must_use]
    pub fn content_hash(&self) -> &str {
        &self.content_hash
    }

    /// Renders the exact provider-neutral project-rules stable-prefix block.
    #[must_use]
    pub fn to_stable_prefix_message_text(&self) -> String {
        format!(
            "project-rules-source:{}\nproject-rules-content-hash:{}\n{}",
            self.source_path, self.content_hash, self.text
        )
    }
}

/// Current task objective pinned by a future `/task`-style control command.
///
/// A task anchor is session control-plane context. It is neither durable
/// project policy nor ordinary ordered transcript history, so request compilation
/// renders it outside the stable prefix and before checkpoint/context/body
/// projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAnchor {
    objective: String,
}

impl TaskAnchor {
    /// Creates a validated task anchor objective.
    pub fn new(objective: impl Into<String>) -> Result<Self, ContextError> {
        let objective = sanitize_context_text("task anchor objective", objective.into())?;
        Ok(Self { objective })
    }

    /// Current pinned task objective.
    #[must_use]
    pub fn objective(&self) -> &str {
        &self.objective
    }

    pub(crate) fn to_dynamic_control_message_text(&self) -> String {
        format!("task-anchor:\n{}", self.objective)
    }
}

/// Runtime-owned checkpoint left after compacting earlier dynamic state.
///
/// This prompt-facing context is intentionally narrower than arbitrary context
/// projection: ordinary ledger facts, artifact payloads, and tool-result
/// observations must not enter through this path until a checkpoint/compaction
/// boundary has selected and compacted them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactedCheckpoint {
    text: String,
}

/// Payload-free notice that a prose checkpoint is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactedCheckpointSummary;

impl CompactedCheckpoint {
    /// Creates validated compacted checkpoint text.
    pub fn new(text: impl Into<String>) -> Result<Self, ContextError> {
        let text = sanitize_context_text("compacted checkpoint text", text.into())?;

        Ok(Self { text })
    }

    /// Compacted checkpoint text selected by a checkpoint/compaction boundary.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Payload-free summary for diagnostics. This excludes the checkpoint text.
    #[must_use]
    pub fn summary(&self) -> CompactedCheckpointSummary {
        CompactedCheckpointSummary
    }
}
