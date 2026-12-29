//! Static curated pure-English tip catalog and live keymap interpolation.

use crate::tui::keymap::{KeyAction, Keymap};
use unicode_width::UnicodeWidthStr;

/// Logical grouping used by `/tips` reference output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipCategory {
    Navigation,
    Input,
    Workflow,
    Session,
    Customization,
}

impl TipCategory {
    pub(crate) const ALL: [Self; 5] = [
        Self::Navigation,
        Self::Input,
        Self::Workflow,
        Self::Session,
        Self::Customization,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::Input => "Input",
            Self::Workflow => "Workflow",
            Self::Session => "Session",
            Self::Customization => "Customization",
        }
    }
}

/// Runtime prerequisite that must hold before a tip is surfaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipRequirement {
    None,
    HasSkills,
    HasServiceTier,
    HasMultipleProviders,
}

/// Optional contextual boost checked against remaining tips in the active deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipBoost {
    None,
    HighContext,
    FinishedCommand,
    LongReply,
}

/// Runtime eligibility flags derived from [`crate::tui::state::TuiState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TipEligibility {
    pub(crate) has_skills: bool,
    pub(crate) has_service_tier: bool,
    pub(crate) has_multiple_providers: bool,
}

/// Lightweight in-memory context signals used to gently prioritize relevant tips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TipContext {
    pub(crate) high_context: bool,
    pub(crate) has_finished_command: bool,
    pub(crate) has_long_reply: bool,
}

/// One static tip definition with dual copy (`full` <= 48 cols, `short` <= 28 cols).
///
/// Backtick-delimited tokens (for example `` `{key}` `` or `` `/handoff` ``) are
/// highlighted as inline commands/shortcuts without emitting literal backticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TipEntry {
    pub(crate) id: &'static str,
    pub(crate) category: TipCategory,
    pub(crate) full: &'static str,
    pub(crate) short: &'static str,
    pub(crate) key_action: Option<KeyAction>,
    pub(crate) requirement: TipRequirement,
    pub(crate) boost: TipBoost,
}

impl TipEntry {
    const fn new(
        id: &'static str,
        category: TipCategory,
        full: &'static str,
        short: &'static str,
    ) -> Self {
        Self {
            id,
            category,
            full,
            short,
            key_action: None,
            requirement: TipRequirement::None,
            boost: TipBoost::None,
        }
    }

    const fn with_key(mut self, action: KeyAction) -> Self {
        self.key_action = Some(action);
        self
    }

    const fn with_requirement(mut self, requirement: TipRequirement) -> Self {
        self.requirement = requirement;
        self
    }

    const fn with_boost(mut self, boost: TipBoost) -> Self {
        self.boost = boost;
        self
    }

    pub(crate) const fn is_eligible(&self, eligibility: TipEligibility) -> bool {
        match self.requirement {
            TipRequirement::None => true,
            TipRequirement::HasSkills => eligibility.has_skills,
            TipRequirement::HasServiceTier => eligibility.has_service_tier,
            TipRequirement::HasMultipleProviders => eligibility.has_multiple_providers,
        }
    }

    pub(crate) const fn matches_context(&self, context: TipContext) -> bool {
        match self.boost {
            TipBoost::None => false,
            TipBoost::HighContext => context.high_context,
            TipBoost::FinishedCommand => context.has_finished_command,
            TipBoost::LongReply => context.has_long_reply,
        }
    }
}

/// Curated pure-English tips covering Merry's high-ROI features, shortcuts, and commands.
pub(crate) const TIP_CATALOG: &[TipEntry] = &[
    // Navigation
    TipEntry::new(
        "command-palette",
        TipCategory::Navigation,
        "Press `{key}` to search commands & settings",
        "`{key}` command palette",
    )
    .with_key(KeyAction::OpenCommandPanel),
    TipEntry::new(
        "command-details",
        TipCategory::Navigation,
        "Press `{key}` to inspect full command output",
        "`{key}` views cmd output",
    )
    .with_key(KeyAction::OpenCommandDetails)
    .with_boost(TipBoost::FinishedCommand),
    TipEntry::new(
        "review-prev-user",
        TipCategory::Navigation,
        "Press `{key}` to jump to previous user prompts",
        "`{key}` previous prompt",
    )
    .with_key(KeyAction::ReviewPreviousUserInput),
    TipEntry::new(
        "jump-latest-reply",
        TipCategory::Navigation,
        "Press `{key}` to jump to the latest reply top",
        "`{key}` jumps to reply top",
    )
    .with_key(KeyAction::JumpToLatestResponse)
    .with_boost(TipBoost::LongReply),
    #[cfg(feature = "web")]
    TipEntry::new(
        "web-viewer",
        TipCategory::Navigation,
        "Press `{key}` or `/web` to view in browser",
        "`/web` opens trajectory",
    )
    .with_key(KeyAction::OpenSessionInBrowser),
    // Input
    TipEntry::new(
        "slash-fuzzy",
        TipCategory::Input,
        "Type `/` to fuzzy-search commands (e.g. `/cr`)",
        "Type `/` for fuzzy commands",
    ),
    TipEntry::new(
        "at-mentions",
        TipCategory::Input,
        "Type `@` to fuzzy-mention files or directories",
        "Type `@` to mention files",
    ),
    TipEntry::new(
        "inline-shell",
        TipCategory::Input,
        "Prefix `!cmd` to run shell & stage its output",
        "`!cmd` runs shell inline",
    ),
    TipEntry::new(
        "multiline-newline",
        TipCategory::Input,
        "Press `Shift+Enter` or `{key}` for a newline",
        "`{key}` inserts a newline",
    )
    .with_key(KeyAction::InsertNewline),
    TipEntry::new(
        "paste-image",
        TipCategory::Input,
        "Press `{key}` to paste clipboard images",
        "`{key}` pastes images",
    )
    .with_key(KeyAction::PasteImage),
    TipEntry::new(
        "history-search",
        TipCategory::Input,
        "Press `{key}` to fuzzy-search prompt history",
        "`{key}` searches history",
    )
    .with_key(KeyAction::HistorySearch),
    TipEntry::new(
        "pending-dock",
        TipCategory::Input,
        "Press `{key}` to edit or drop queued messages",
        "`{key}` edits the queue",
    )
    .with_key(KeyAction::FocusPendingDock),
    // Workflow
    TipEntry::new(
        "inline-comments",
        TipCategory::Workflow,
        "Press `{key}` to annotate replies with notes",
        "`{key}` adds reply notes",
    )
    .with_key(KeyAction::ToggleComment)
    .with_boost(TipBoost::LongReply),
    TipEntry::new(
        "plan-mode",
        TipCategory::Workflow,
        "Press `{key}` or `/plan` to toggle Plan Mode",
        "`/plan` toggles Plan Mode",
    )
    .with_key(KeyAction::TogglePlan),
    TipEntry::new(
        "code-review",
        TipCategory::Workflow,
        "Run `/code-review` or `/security-review` on diffs",
        "`/code-review` audits diffs",
    ),
    TipEntry::new(
        "workflow-expand",
        TipCategory::Workflow,
        "Run `/expand` or `/orchestrate` for big tasks",
        "`/expand` sharpens prompts",
    ),
    TipEntry::new(
        "skills-picker",
        TipCategory::Workflow,
        "Run `/skills` or type `$` to insert a skill",
        "Type `$` to insert a skill",
    )
    .with_requirement(TipRequirement::HasSkills),
    // Session
    TipEntry::new(
        "compact-context",
        TipCategory::Session,
        "Run `/compact [focus]` to trim older context",
        "`/compact` trims context",
    )
    .with_boost(TipBoost::HighContext),
    TipEntry::new(
        "handoff-session",
        TipCategory::Session,
        "Run `/handoff [focus]` to continue fresh",
        "`/handoff` starts fresh",
    )
    .with_boost(TipBoost::HighContext),
    TipEntry::new(
        "resume-session",
        TipCategory::Session,
        "Run `/resume` to search & switch past sessions",
        "`/resume` switches sessions",
    ),
    TipEntry::new(
        "rename-session",
        TipCategory::Session,
        "Run `/rename <title>` to name this session",
        "`/rename` titles session",
    ),
    TipEntry::new(
        "copy-last-reply",
        TipCategory::Session,
        "Run `/copy` to copy the latest assistant reply",
        "`/copy` copies last reply",
    ),
    // Customization
    TipEntry::new(
        "model-header-click",
        TipCategory::Customization,
        "Click model in header or run `/model` to switch",
        "`/model` switches models",
    ),
    TipEntry::new(
        "reasoning-effort",
        TipCategory::Customization,
        "Run `/reasoning [effort]` to adjust thinking",
        "`/reasoning` tunes effort",
    ),
    TipEntry::new(
        "service-tier",
        TipCategory::Customization,
        "Run `/tier` to switch provider speed or tier",
        "`/tier` switches speed tier",
    )
    .with_requirement(TipRequirement::HasServiceTier),
    TipEntry::new(
        "multi-provider",
        TipCategory::Customization,
        "Press `Tab` in `/model` to filter by provider",
        "`Tab` in `/model` filters",
    )
    .with_requirement(TipRequirement::HasMultipleProviders),
    TipEntry::new(
        "settings-workbench",
        TipCategory::Customization,
        "Run `/settings` to customize themes & shortcuts",
        "`/settings` tunes theme",
    ),
];

/// Styled text segment parsed from a tip template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TipSegment {
    Plain(String),
    Highlight(String),
}

/// Interpolated, width-measured tip copy ready for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedTipCopy {
    pub(crate) segments: Vec<TipSegment>,
    pub(crate) display_width: usize,
}

impl RenderedTipCopy {
    #[cfg(test)]
    pub(crate) fn plain_text(&self) -> String {
        self.segments
            .iter()
            .map(|seg| match seg {
                TipSegment::Plain(text) | TipSegment::Highlight(text) => text.as_str(),
            })
            .collect()
    }
}

/// Fully resolved tip with live keymap labels interpolated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTip {
    pub(crate) id: &'static str,
    pub(crate) category: TipCategory,
    pub(crate) full: RenderedTipCopy,
    pub(crate) short: RenderedTipCopy,
}

/// Resolves a catalog entry against the active [`Keymap`] and runtime [`TipEligibility`].
///
/// Returns `None` if a runtime prerequisite is unmet or a required [`KeyAction`] is unbound.
pub(crate) fn resolve_tip(
    entry: &TipEntry,
    keymap: &Keymap,
    eligibility: TipEligibility,
) -> Option<ResolvedTip> {
    if !entry.is_eligible(eligibility) {
        return None;
    }
    let key_label = match entry.key_action {
        Some(action) => Some(keymap.binding_label_for(action)?),
        None => None,
    };
    Some(ResolvedTip {
        id: entry.id,
        category: entry.category,
        full: render_template(entry.full, key_label.as_deref()),
        short: render_template(entry.short, key_label.as_deref()),
    })
}

/// Resolves catalog entry `index`, returning `None` if out of bounds or ineligible.
pub(crate) fn resolve_tip_index(
    index: usize,
    keymap: &Keymap,
    eligibility: TipEligibility,
) -> Option<ResolvedTip> {
    TIP_CATALOG
        .get(index)
        .and_then(|entry| resolve_tip(entry, keymap, eligibility))
}

/// Formats a compact categorized Markdown reference card for `/tips`.
pub(crate) fn format_tips_reference(
    keymap: &Keymap,
    eligibility: TipEligibility,
    show_tips: bool,
) -> String {
    let mut lines = Vec::new();
    for category in TipCategory::ALL {
        let mut items = Vec::new();
        for entry in TIP_CATALOG
            .iter()
            .filter(|entry| entry.category == category)
        {
            let Some(resolved) = resolve_tip(entry, keymap, eligibility) else {
                continue;
            };
            items.push(format!(
                "- {}",
                segments_to_markdown(&resolved.full.segments)
            ));
        }
        if items.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("**{}**", category.label()));
        lines.extend(items);
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let status = if show_tips {
        "Auto tips: on · `/tips next` to cycle · `/tips off` to hide (or Settings → Interaction → Tips)"
    } else {
        "Auto tips: off · `/tips on` to enable (or Settings → Interaction → Tips)"
    };
    lines.push(status.to_owned());
    lines.join("\n")
}

fn render_template(template: &str, key_label: Option<&str>) -> RenderedTipCopy {
    let interpolated = match key_label {
        Some(label) => template.replace("{key}", label),
        None => template.to_owned(),
    };
    let mut segments = Vec::new();
    let mut display_width = 0usize;
    let mut remainder = interpolated.as_str();
    while !remainder.is_empty() {
        let Some(start) = remainder.find('`') else {
            display_width += UnicodeWidthStr::width(remainder);
            segments.push(TipSegment::Plain(remainder.to_owned()));
            break;
        };
        if start > 0 {
            let plain = &remainder[..start];
            display_width += UnicodeWidthStr::width(plain);
            segments.push(TipSegment::Plain(plain.to_owned()));
        }
        let after = &remainder[start + 1..];
        let Some(end) = after.find('`') else {
            let tail = &remainder[start..];
            display_width += UnicodeWidthStr::width(tail);
            segments.push(TipSegment::Plain(tail.to_owned()));
            break;
        };
        let token = &after[..end];
        if !token.is_empty() {
            display_width += UnicodeWidthStr::width(token);
            segments.push(TipSegment::Highlight(token.to_owned()));
        }
        remainder = &after[end + 1..];
    }
    RenderedTipCopy {
        segments,
        display_width,
    }
}

fn segments_to_markdown(segments: &[TipSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg {
            TipSegment::Plain(text) => out.push_str(text),
            TipSegment::Highlight(code) => {
                out.push('`');
                out.push_str(code);
                out.push('`');
            }
        }
    }
    out
}
