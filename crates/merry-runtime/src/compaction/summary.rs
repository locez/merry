//! Prose compaction summary: prompt, salvage, and continuation text.
//!
//! The prompt is grok-build's full-replace handoff. The model is asked for one
//! `<summary>` block. Acceptance does not require the numbered sections,
//! balanced tags, or JSON. Only an empty cleaned result is retried; a short
//! summary that still carries the task is installed, because a failed
//! compaction would block the next turn.

use crate::{CompactionError, normalize_line_endings, sanitize_freeform_text};

/// Optional prompt customization for automatic and manual compaction requests.
///
/// By default, compaction uses Merry's built-in handoff summary instructions.
/// Callers can:
/// - Keep the built-in instructions and attach persistent [`Self::with_user_context`]
///   guidance applied to both automatic and manual compactions.
/// - Replace the summary instructions with [`Self::custom`] (plain text or Markdown;
///   `<summary>` tags are optional and never required), optionally adding persistent
///   [`Self::with_user_context`].
///
/// When manual compaction also supplies per-call focus text, the runtime merges it
/// after any persistent `user_context` so caller focus is never lost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionPrompt {
    instructions: Option<String>,
    user_context: Option<String>,
}

impl CompactionPrompt {
    /// Creates a prompt that replaces the built-in summary instructions with custom text.
    ///
    /// Line endings are normalized and disallowed control characters are stripped.
    /// Blank text is rejected.
    pub fn custom(instructions: impl Into<String>) -> Result<Self, CompactionError> {
        let cleaned = sanitize_compaction_prompt_text("instructions", instructions.into())?;
        Ok(Self {
            instructions: Some(cleaned),
            user_context: None,
        })
    }

    /// Attaches persistent user-context guidance applied to every compaction request.
    ///
    /// Works with both the built-in default instructions (`CompactionPrompt::default()`)
    /// and custom instructions (`CompactionPrompt::custom(...)`). Line endings are
    /// normalized and disallowed control characters are stripped; blank text is rejected.
    pub fn with_user_context(
        mut self,
        user_context: impl Into<String>,
    ) -> Result<Self, CompactionError> {
        let cleaned = sanitize_compaction_prompt_text("user_context", user_context.into())?;
        self.user_context = Some(cleaned);
        Ok(self)
    }

    /// Custom summary instructions, if set (`None` uses the built-in template).
    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// Persistent user-context guidance applied to automatic and manual compaction.
    #[must_use]
    pub fn user_context(&self) -> Option<&str> {
        self.user_context.as_deref()
    }
}

fn sanitize_compaction_prompt_text(
    field: &'static str,
    text: String,
) -> Result<String, CompactionError> {
    let cleaned = match normalize_line_endings(&text) {
        std::borrow::Cow::Borrowed(borrowed) => match sanitize_freeform_text(borrowed) {
            std::borrow::Cow::Borrowed(_) => text,
            std::borrow::Cow::Owned(sanitized) => sanitized,
        },
        std::borrow::Cow::Owned(normalized) => sanitize_freeform_text(&normalized).into_owned(),
    };
    if cleaned.trim().is_empty() {
        return Err(CompactionError::EmptyPromptField { field });
    }
    Ok(cleaned)
}

/// Instructions appended to a compaction request.
///
/// `user_context` is optional text from an explicit compact request. Automatic
/// compaction passes `None`. The covered conversation is already in the request
/// ahead of this text, or in the passive history block when the full request
/// does not fit.
pub fn citation_compaction_tail_directive(user_context: Option<&str>) -> String {
    citation_compaction_tail_directive_with_prompt(&CompactionPrompt::default(), user_context)
}

/// Instructions appended to a compaction request using a typed [`CompactionPrompt`].
///
/// Persistent `prompt.user_context()` and any per-call `user_context` (from manual
/// compaction) are merged automatically into a dedicated user-context section. When
/// `prompt.instructions()` is `None`, the built-in full-replace summary prompt is used;
/// otherwise the custom instructions are emitted verbatim followed by any active
/// user-context section.
pub(crate) fn citation_compaction_tail_directive_with_prompt(
    prompt: &CompactionPrompt,
    user_context: Option<&str>,
) -> String {
    const USER_CONTEXT_PLACEHOLDER: &str = "{user_context_section}";
    let persistent_context = prompt
        .user_context()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let call_context = user_context.map(str::trim).filter(|text| !text.is_empty());
    let combined_context = match (persistent_context, call_context) {
        (Some(persistent), Some(call)) => Some(format!("{persistent}\n\n{call}")),
        (Some(persistent), None) => Some(persistent.to_owned()),
        (None, Some(call)) => Some(call.to_owned()),
        (None, None) => None,
    };
    let user_context_section = match combined_context {
        Some(context) => format!(
            "\n\n**User-provided context for this compaction:**\n{context}\n\nPlease incorporate this context into your summary, ensuring it is prominently addressed in the relevant sections.\n\n"
        ),
        None => String::new(),
    };
    match prompt.instructions() {
        Some(instructions) if user_context_section.is_empty() => instructions.to_owned(),
        Some(instructions) => {
            format!(
                "{}{}",
                instructions.trim_end(),
                user_context_section.trim_end()
            )
        }
        None => include_str!("templates/full_replace_summary_prompt.txt")
            .replace(USER_CONTEXT_PLACEHOLDER, &user_context_section),
    }
}

/// Cleans model output into the text that seeds the next turn.
///
/// Leading `<analysis>` scratchpads are removed. A `<summary>` wrapper becomes
/// plain text. Tags quoted inside the body are neutralized. Plain text with no
/// tags is kept. Control characters other than newline and tab are stripped so
/// a messy answer can still be stored.
pub(crate) fn format_compact_summary(summary: &str) -> String {
    let mut result = summary.to_string();

    while let Some(start) = result.find("<analysis>") {
        let is_leading = match result.find("<summary>") {
            Some(summary_at) => {
                start < summary_at
                    || result[summary_at + "<summary>".len()..start]
                        .trim()
                        .is_empty()
            }
            None => result[..start].trim().is_empty(),
        };
        if !is_leading {
            break;
        }
        match result[start..].find("</analysis>") {
            Some(relative) => {
                let end = start + relative + "</analysis>".len();
                result = format!("{}{}", &result[..start], &result[end..]);
            }
            None => {
                let drop_to = result[start..]
                    .find("<summary>")
                    .map_or(result.len(), |relative| start + relative);
                result = format!("{}{}", &result[..start], &result[drop_to..]);
                break;
            }
        }
    }

    if let Some(start) = result.find("<summary>")
        && let Some(end) = result.rfind("</summary>")
        && end > start
    {
        let before = result[..start].to_string();
        let after = result[end + "</summary>".len()..].to_string();
        let inner = strip_leading_scratchpad(result[start + "<summary>".len()..end].trim());
        result = format!("{before}Summary:\n{inner}{after}");
    } else if let Some(start) = result.find("<summary>") {
        result = result[start + "<summary>".len()..].to_string();
    }

    result = neutralize_control_tokens(&result);
    result = strip_disallowed_controls(&result);
    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }
    result.trim().to_string()
}

/// A cleaned summary that is too small to replace the covered conversation.
pub(crate) fn is_degenerate_summary(raw_summary: &str) -> bool {
    format_compact_summary(raw_summary).is_empty()
}

/// Continuation text installed in place of the covered turns.
pub(crate) fn format_continuation(cleaned_summary: &str, segment_hint: Option<&str>) -> String {
    let mut text = format!(
        "This session is being continued from a previous conversation that ran out of context. \
         The summary below covers the earlier portion of the conversation. \
         Resume seamlessly from this state without re-narrating or apologizing for the compaction break.\n\n{cleaned_summary}"
    );
    if let Some(hint) = segment_hint {
        text.push_str("\n\n");
        text.push_str(hint);
    }
    text
}

fn strip_leading_scratchpad(inner: &str) -> String {
    let mut text = inner.trim();
    let lead = text.trim_start_matches(['#', '*', '-', '>', ' ', '\t']);
    if !lead.starts_with(|character: char| character.is_ascii_digit())
        && let Some(position) = text.rfind("</analysis>")
    {
        text = text[position + "</analysis>".len()..].trim_start();
    }
    if let Some(rest) = text.strip_prefix("<summary>") {
        text = rest.trim_start();
    }
    text.to_string()
}

fn neutralize_control_tokens(text: &str) -> String {
    text.replace("</summary>", "<\u{200b}/summary>")
        .replace("<summary>", "<\u{200b}summary>")
        .replace("</analysis>", "<\u{200b}/analysis>")
        .replace("<analysis>", "<\u{200b}analysis>")
        .replace("</summary_request>", "<\u{200b}/summary_request>")
        .replace("<summary_request>", "<\u{200b}summary_request>")
}

fn strip_disallowed_controls(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || *character == '\n' || *character == '\t')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_kept() {
        assert_eq!(
            format_compact_summary("Just plain text summary."),
            "Just plain text summary."
        );
    }

    #[test]
    fn analysis_scratchpad_is_dropped_and_summary_body_kept() {
        let input = "<analysis>\nThinking about the problem...\n</analysis>\n\n<summary>\n1. Primary Request: Fix the bug\n</summary>";
        let result = format_compact_summary(input);
        assert!(!result.contains("Thinking about the problem"));
        assert!(result.contains("Summary:\n1. Primary Request: Fix the bug"));
        assert!(!result.contains("<analysis>"));
        assert!(!result.contains("<summary>"));
    }

    #[test]
    fn unclosed_summary_keeps_the_body() {
        let result = format_compact_summary(
            "<summary>\n1. Primary Request: do the thing\n9. Optional Next Step: continue",
        );
        assert!(result.contains("1. Primary Request: do the thing"));
        assert!(result.contains("9. Optional Next Step: continue"));
    }

    #[test]
    fn quoted_summary_tag_does_not_truncate_later_sections() {
        let raw = "<summary>\n1. Primary Request and Intent: build app\n6. All user messages: respond with ONLY the <summary> block.\n9. Optional Next Step: rerun\n</summary>";
        let result = format_compact_summary(raw);
        assert!(result.contains("1. Primary Request and Intent: build app"));
        assert!(result.contains("9. Optional Next Step: rerun"));
        assert!(!result.contains("<summary>"));
    }

    #[test]
    fn empty_summary_is_degenerate_and_a_short_one_is_kept() {
        assert!(is_degenerate_summary(
            "<analysis>\nonly scratchpad\n</analysis>"
        ));
        assert!(is_degenerate_summary("   \n\t"));
        assert!(!is_degenerate_summary(
            "<summary>\n1. Primary Request: q\n</summary>"
        ));
    }

    #[test]
    fn continuation_names_the_segment_directory_when_one_was_written() {
        let text = format_continuation("kept the auth decision", Some("read /tmp/compaction"));
        assert!(text.contains("continued from a previous conversation"));
        assert!(text.contains("Resume seamlessly from this state without re-narrating"));
        assert!(text.contains("kept the auth decision"));
        assert!(text.contains("read /tmp/compaction"));
    }
}
