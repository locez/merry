//! Settings categories, items, labels, descriptions, and behavior predicates.

use crate::{config::HeaderItemKind, tui::keymap::KeyAction};

/// Top-level category in the grouped Settings Workbench.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsCategory {
    #[default]
    Appearance,
    Interaction,
    Models,
    Context,
    Agents,
    Permissions,
    Shortcuts,
}

impl SettingsCategory {
    pub(crate) const ALL: [Self; 7] = [
        Self::Appearance,
        Self::Interaction,
        Self::Models,
        Self::Context,
        Self::Agents,
        Self::Permissions,
        Self::Shortcuts,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Interaction => "Interaction",
            Self::Models => "Models",
            Self::Context => "Context",
            Self::Agents => "Agents",
            Self::Permissions => "Permissions",
            Self::Shortcuts => "Shortcuts",
        }
    }

    pub(crate) const fn summary(self) -> &'static str {
        match self {
            Self::Appearance => "Theme, header, layout",
            Self::Interaction => "Scroll, copy & output",
            Self::Models => "Provider, model, effort",
            Self::Context => "Window & auto compaction",
            Self::Agents => "Subagents & parallel tools",
            Self::Permissions => "Sandbox, access & review",
            Self::Shortcuts => "Keyboard shortcuts",
        }
    }

    pub(crate) fn items(self) -> &'static [SettingItem] {
        match self {
            Self::Appearance => &[
                SettingItem::CodeTheme,
                SettingItem::UiTheme,
                SettingItem::TransparentBackground,
                SettingItem::Animations,
                SettingItem::BrandMark,
                SettingItem::MaxReadingWidth,
                SettingItem::HeaderItem(HeaderItemKind::Workspace),
                SettingItem::HeaderItem(HeaderItemKind::Topic),
                SettingItem::HeaderItem(HeaderItemKind::Model),
                SettingItem::HeaderItem(HeaderItemKind::Context),
                SettingItem::HeaderItem(HeaderItemKind::Cache),
                SettingItem::HeaderItem(HeaderItemKind::Rate),
                SettingItem::HeaderItem(HeaderItemKind::Tokens),
            ],
            Self::Interaction => &[
                SettingItem::MouseScrollLines,
                SettingItem::ShowSuccessfulCommandOutput,
                SettingItem::CopyButtonPosition,
                SettingItem::ShowTips,
            ],
            Self::Models => &[
                SettingItem::ActiveProvider,
                SettingItem::ActiveModel,
                SettingItem::ReasoningEffort,
                SettingItem::ServiceTier,
                SettingItem::CompactionProvider,
                SettingItem::CompactionModel,
                SettingItem::CompactionReasoning,
                SettingItem::ApprovalReviewProvider,
                SettingItem::ApprovalReviewModel,
                SettingItem::ApprovalReviewReasoning,
                SettingItem::WaitOnQuotaExhausted,
                SettingItem::ManageProviders,
            ],
            Self::Context => &[
                SettingItem::ContextWindow,
                SettingItem::AutoCompaction,
                SettingItem::ContextStrategy,
                SettingItem::RetainedModelTurns,
            ],
            Self::Agents => &[
                SettingItem::Subagents,
                SettingItem::MaxThreads,
                SettingItem::SubagentLimitBehavior,
                SettingItem::MaxParallelToolCalls,
                SettingItem::SubagentDefaultProvider,
                SettingItem::SubagentDefaultModel,
                SettingItem::SubagentDefaultReasoning,
                SettingItem::SubagentRoleSelector,
                SettingItem::SubagentRoleEnabled,
                SettingItem::SubagentRoleProvider,
                SettingItem::SubagentRoleModel,
                SettingItem::SubagentRoleReasoning,
                SettingItem::SubagentRoleMaxTurns,
                SettingItem::SubagentRoleTimeout,
            ],
            Self::Permissions => &[
                SettingItem::PermissionSandbox,
                SettingItem::PermissionMode,
                SettingItem::PermissionAutoFallback,
                SettingItem::PermissionNetwork,
                SettingItem::PermissionSshAgent,
                SettingItem::PermissionGpgAgent,
                SettingItem::PermissionDbus,
            ],
            Self::Shortcuts => &[
                SettingItem::Shortcut(KeyAction::Submit),
                SettingItem::Shortcut(KeyAction::InsertNewline),
                SettingItem::Shortcut(KeyAction::PasteImage),
                SettingItem::Shortcut(KeyAction::TogglePlan),
                SettingItem::Shortcut(KeyAction::OpenCommandDetails),
                #[cfg(feature = "web")]
                SettingItem::Shortcut(KeyAction::OpenSessionInBrowser),
                SettingItem::Shortcut(KeyAction::ReviewPreviousUserInput),
                SettingItem::Shortcut(KeyAction::JumpToLatestResponse),
                SettingItem::Shortcut(KeyAction::Interrupt),
                SettingItem::Shortcut(KeyAction::CancelInputOrQuit),
                SettingItem::Shortcut(KeyAction::Quit),
                SettingItem::Shortcut(KeyAction::ScrollUp),
                SettingItem::Shortcut(KeyAction::ScrollDown),
                SettingItem::Shortcut(KeyAction::HistoryPrevious),
                SettingItem::Shortcut(KeyAction::HistoryNext),
                SettingItem::Shortcut(KeyAction::HistorySearch),
                SettingItem::Shortcut(KeyAction::ToggleComment),
            ],
        }
    }

    pub(crate) fn step(self, delta: isize) -> Self {
        let index = Self::ALL
            .iter()
            .position(|candidate| *candidate == self)
            .unwrap_or(0);
        let len = Self::ALL.len();
        let next = if delta < 0 {
            (index + len - 1) % len
        } else {
            (index + 1) % len
        };
        Self::ALL[next]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingItem {
    CodeTheme,
    UiTheme,
    TransparentBackground,
    Animations,
    BrandMark,
    MaxReadingWidth,
    HeaderItem(HeaderItemKind),
    MouseScrollLines,
    ShowSuccessfulCommandOutput,
    CopyButtonPosition,
    ShowTips,
    ActiveProvider,
    ActiveModel,
    ReasoningEffort,
    ServiceTier,
    CompactionProvider,
    CompactionModel,
    CompactionReasoning,
    ApprovalReviewProvider,
    ApprovalReviewModel,
    ApprovalReviewReasoning,
    WaitOnQuotaExhausted,
    ManageProviders,
    ContextWindow,
    AutoCompaction,
    ContextStrategy,
    RetainedModelTurns,
    Subagents,
    MaxThreads,
    SubagentLimitBehavior,
    MaxParallelToolCalls,
    SubagentDefaultProvider,
    SubagentDefaultModel,
    SubagentDefaultReasoning,
    SubagentRoleSelector,
    SubagentRoleEnabled,
    SubagentRoleProvider,
    SubagentRoleModel,
    SubagentRoleReasoning,
    SubagentRoleMaxTurns,
    SubagentRoleTimeout,
    PermissionSandbox,
    PermissionMode,
    PermissionAutoFallback,
    PermissionNetwork,
    PermissionSshAgent,
    PermissionGpgAgent,
    PermissionDbus,
    Shortcut(KeyAction),
}

impl SettingItem {
    pub(crate) const fn category(self) -> SettingsCategory {
        match self {
            Self::CodeTheme
            | Self::UiTheme
            | Self::TransparentBackground
            | Self::Animations
            | Self::BrandMark
            | Self::MaxReadingWidth
            | Self::HeaderItem(_) => SettingsCategory::Appearance,
            Self::MouseScrollLines
            | Self::ShowSuccessfulCommandOutput
            | Self::CopyButtonPosition
            | Self::ShowTips => SettingsCategory::Interaction,
            Self::ActiveProvider
            | Self::ActiveModel
            | Self::ReasoningEffort
            | Self::ServiceTier
            | Self::CompactionProvider
            | Self::CompactionModel
            | Self::CompactionReasoning
            | Self::ApprovalReviewProvider
            | Self::ApprovalReviewModel
            | Self::ApprovalReviewReasoning
            | Self::WaitOnQuotaExhausted
            | Self::ManageProviders => SettingsCategory::Models,
            Self::ContextWindow
            | Self::AutoCompaction
            | Self::ContextStrategy
            | Self::RetainedModelTurns => SettingsCategory::Context,
            Self::Subagents
            | Self::MaxThreads
            | Self::SubagentLimitBehavior
            | Self::MaxParallelToolCalls
            | Self::SubagentDefaultProvider
            | Self::SubagentDefaultModel
            | Self::SubagentDefaultReasoning
            | Self::SubagentRoleSelector
            | Self::SubagentRoleEnabled
            | Self::SubagentRoleProvider
            | Self::SubagentRoleModel
            | Self::SubagentRoleReasoning
            | Self::SubagentRoleMaxTurns
            | Self::SubagentRoleTimeout => SettingsCategory::Agents,
            Self::PermissionSandbox
            | Self::PermissionMode
            | Self::PermissionAutoFallback
            | Self::PermissionNetwork
            | Self::PermissionSshAgent
            | Self::PermissionGpgAgent
            | Self::PermissionDbus => SettingsCategory::Permissions,
            Self::Shortcut(_) => SettingsCategory::Shortcuts,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::CodeTheme => "Code theme",
            Self::UiTheme => "UI theme",
            Self::TransparentBackground => "Transparent bg",
            Self::Animations => "Animations",
            Self::BrandMark => "Brand mark",
            Self::MaxReadingWidth => "Max reading width",
            Self::HeaderItem(HeaderItemKind::Workspace) => "Header: workspace",
            Self::HeaderItem(HeaderItemKind::Topic) => "Header: topic",
            Self::HeaderItem(HeaderItemKind::Model) => "Header: model",
            Self::HeaderItem(HeaderItemKind::Context) => "Header: context",
            Self::HeaderItem(HeaderItemKind::Cache) => "Header: cache",
            Self::HeaderItem(HeaderItemKind::Rate) => "Header: rate",
            Self::HeaderItem(HeaderItemKind::Tokens) => "Header: tokens",
            Self::MouseScrollLines => "Mouse scroll lines",
            Self::ShowSuccessfulCommandOutput => "Command output preview",
            Self::CopyButtonPosition => "Copy button",
            Self::ShowTips => "Tips",
            Self::ActiveProvider => "Provider",
            Self::ActiveModel => "Model",
            Self::ReasoningEffort => "Reasoning effort",
            Self::ServiceTier => "Service tier",
            Self::CompactionProvider => "Compaction provider",
            Self::CompactionModel => "Compaction model",
            Self::CompactionReasoning => "Compaction effort",
            Self::ApprovalReviewProvider => "Review provider",
            Self::ApprovalReviewModel => "Review model",
            Self::ApprovalReviewReasoning => "Review effort",
            Self::WaitOnQuotaExhausted => "Wait on quota limit",
            Self::ManageProviders => "Providers",
            Self::ContextWindow => "Context window",
            Self::AutoCompaction => "Auto compaction",
            Self::ContextStrategy => "Context strategy",
            Self::RetainedModelTurns => "Retained model turns",
            Self::Subagents => "Subagents",
            Self::MaxThreads => "Max threads",
            Self::SubagentLimitBehavior => "Thread limit policy",
            Self::MaxParallelToolCalls => "Max parallel tools",
            Self::SubagentDefaultProvider => "Subagent provider",
            Self::SubagentDefaultModel => "Subagent model",
            Self::SubagentDefaultReasoning => "Subagent effort",
            Self::SubagentRoleSelector => "Role",
            Self::SubagentRoleEnabled => "  Enabled",
            Self::SubagentRoleProvider => "  Provider",
            Self::SubagentRoleModel => "  Model",
            Self::SubagentRoleReasoning => "  Effort",
            Self::SubagentRoleMaxTurns => "  Max turns",
            Self::SubagentRoleTimeout => "  Timeout",
            Self::PermissionSandbox => "Sandbox",
            Self::PermissionMode => "Permission mode",
            Self::PermissionAutoFallback => "Auto fallback",
            Self::PermissionNetwork => "Network access",
            Self::PermissionSshAgent => "SSH agent",
            Self::PermissionGpgAgent => "GPG agent",
            Self::PermissionDbus => "Session D-Bus",
            Self::Shortcut(KeyAction::Submit) => "Submit",
            Self::Shortcut(KeyAction::InsertNewline) => "Insert newline",
            Self::Shortcut(KeyAction::PasteImage) => "Paste image",
            Self::Shortcut(KeyAction::TogglePlan) => "Toggle plan",
            Self::Shortcut(KeyAction::OpenCommandDetails) => "Command output",
            #[cfg(feature = "web")]
            Self::Shortcut(KeyAction::OpenSessionInBrowser) => "Open in browser",
            Self::Shortcut(KeyAction::ReviewPreviousUserInput) => "Previous user input",
            Self::Shortcut(KeyAction::JumpToLatestResponse) => "Latest response",
            Self::Shortcut(KeyAction::Interrupt) => "Interrupt run",
            Self::Shortcut(KeyAction::CancelInputOrQuit) => "Clear / quit",
            Self::Shortcut(KeyAction::Quit) => "Quit",
            Self::Shortcut(KeyAction::ScrollUp) => "Scroll up",
            Self::Shortcut(KeyAction::ScrollDown) => "Scroll down",
            Self::Shortcut(KeyAction::HistoryPrevious) => "History previous",
            Self::Shortcut(KeyAction::HistoryNext) => "History next",
            Self::Shortcut(KeyAction::HistorySearch) => "History search",
            Self::Shortcut(KeyAction::ToggleComment) => "Toggle comment",
            Self::Shortcut(KeyAction::OpenCommandPanel) => "Command palette",
            Self::Shortcut(KeyAction::FocusPendingDock) => "Focus pending dock",
            Self::Shortcut(KeyAction::SendComments) => "Send comments",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::CodeTheme => "Syntax highlight theme for fenced code blocks in the timeline.",
            Self::UiTheme => "Color palette preset for the TUI cockpit and modals.",
            Self::TransparentBackground => {
                "Clear canvas, status, and modal backgrounds to inherit your terminal wallpaper."
            }
            Self::Animations => "Enable smooth timeline scroll and activity shimmer animations.",
            Self::BrandMark => "Header brand glyph style (emoji or snowflake).",
            Self::MaxReadingWidth => {
                "Maximum column width for prose wrapping (0 = unlimited, or 40..240)."
            }
            Self::HeaderItem(_) => {
                "Toggle whether this pill appears in the top header bar. Reset restores defaults."
            }
            Self::MouseScrollLines => "Lines scrolled per coalesced mouse-wheel notch (1..10).",
            Self::ShowSuccessfulCommandOutput => {
                "Display bounded output previews for successful shell commands and file reads."
            }
            Self::CopyButtonPosition => {
                "Corner placement for clickable copy buttons (top-left, top-right, bottom-left, bottom-right)."
            }
            Self::ShowTips => {
                "Show occasional feature and shortcut tips on startup and idle waits."
            }
            Self::ActiveProvider => {
                "Last-used provider remembered across sessions (Enter manages providers)."
            }
            Self::ActiveModel => {
                "Model for the active provider (Enter searches API or accepts custom ID)."
            }
            Self::ReasoningEffort => {
                "Reasoning effort for the active provider (Left/Right presets, Enter custom)."
            }
            Self::ServiceTier => {
                "Provider-specific service tier or speed mode for the active provider (e.g. OpenAI service_tier or Anthropic fast mode)."
            }
            Self::CompactionProvider => {
                "Provider for context compaction (applies live; Reset inherits primary)."
            }
            Self::CompactionModel => {
                "Model for context compaction (Enter searches API or custom ID; applies live)."
            }
            Self::CompactionReasoning => {
                "Reasoning effort for context compaction (Left/Right presets, Enter custom)."
            }
            Self::ApprovalReviewProvider => {
                "Provider for AI permission review (applies live; Reset inherits primary)."
            }
            Self::ApprovalReviewModel => {
                "Model for AI permission review (Enter searches API or custom ID; applies live)."
            }
            Self::ApprovalReviewReasoning => {
                "Reasoning effort for AI permission review (Left/Right presets, Enter custom)."
            }
            Self::WaitOnQuotaExhausted => {
                "Wait and automatically resume on 429 quota exhaustion (up to 6h; Esc cancels; applies live)."
            }
            Self::ManageProviders => {
                "Add, edit, copy API keys, test connections, or delete saved providers."
            }
            Self::ContextWindow => {
                "Override effective context window tokens used for compaction thresholds."
            }
            Self::AutoCompaction => "Automatically compact older history before hitting limits.",
            Self::ContextStrategy => "How aggressively automatic compaction summarizes old turns.",
            Self::RetainedModelTurns => "Recent model turns kept verbatim after compaction.",
            Self::Subagents => "Allow spawning delegated child subagents during this session.",
            Self::MaxThreads => "Maximum concurrent subagent threads allowed at once.",
            Self::SubagentLimitBehavior => "Whether new subagents queue or fail at the thread cap.",
            Self::MaxParallelToolCalls => {
                "Max parallel-safe tool calls per turn (1..32; applies live)."
            }
            Self::SubagentDefaultProvider => {
                "Default provider for spawned subagents (Reset inherits primary)."
            }
            Self::SubagentDefaultModel => {
                "Default model for spawned subagents (Enter searches API or custom ID)."
            }
            Self::SubagentDefaultReasoning => {
                "Default reasoning effort for spawned subagents (Left/Right or Enter)."
            }
            Self::SubagentRoleSelector => {
                "Choose which subagent role to configure below (Left/Right or Enter)."
            }
            Self::SubagentRoleEnabled => "Enable or disable the selected subagent role.",
            Self::SubagentRoleProvider => {
                "Provider override for the selected subagent role (Reset inherits default)."
            }
            Self::SubagentRoleModel => {
                "Model override for the selected subagent role (Enter searches API or custom ID)."
            }
            Self::SubagentRoleReasoning => {
                "Reasoning effort override for the selected subagent role (Left/Right or Enter)."
            }
            Self::SubagentRoleMaxTurns => {
                "Maximum model turns per run for the selected subagent role."
            }
            Self::SubagentRoleTimeout => {
                "Wall-clock timeout in seconds for the selected subagent role."
            }
            Self::PermissionSandbox => {
                "Execution isolation: workspace sandbox or off (unrestricted); CLI flags take precedence."
            }
            Self::PermissionMode => {
                "Tool approval policy: auto / ask / always-approve / deny (applies live)."
            }
            Self::PermissionAutoFallback => {
                "Fallback when auto AI review denies or cannot decide: ask or deny (applies live)."
            }
            Self::PermissionNetwork => {
                "Outbound network policy inside the workspace sandbox: deny / ask / allow."
            }
            Self::PermissionSshAgent => {
                "SSH_AUTH_SOCK forwarding policy inside the workspace sandbox: deny / ask / allow."
            }
            Self::PermissionGpgAgent => {
                "GPG agent socket forwarding policy inside the workspace sandbox: deny / ask / allow."
            }
            Self::PermissionDbus => {
                "Session D-Bus socket forwarding policy inside the workspace sandbox: deny / ask / allow."
            }
            Self::Shortcut(_) => {
                "Press Enter and press a key combo to rebind live (r resets to default)."
            }
        }
    }

    pub(crate) const fn is_next_session(self) -> bool {
        matches!(
            self,
            Self::SubagentDefaultProvider
                | Self::SubagentDefaultModel
                | Self::SubagentDefaultReasoning
                | Self::SubagentRoleEnabled
                | Self::SubagentRoleProvider
                | Self::SubagentRoleModel
                | Self::SubagentRoleReasoning
                | Self::SubagentRoleMaxTurns
                | Self::SubagentRoleTimeout
        )
    }

    /// On/off settings: Enter or Space flips them instead of opening an option list.
    pub(crate) const fn is_toggle(self) -> bool {
        matches!(
            self,
            Self::TransparentBackground
                | Self::Animations
                | Self::HeaderItem(_)
                | Self::ShowSuccessfulCommandOutput
                | Self::ShowTips
                | Self::WaitOnQuotaExhausted
                | Self::AutoCompaction
                | Self::Subagents
                | Self::SubagentRoleEnabled
        )
    }

    /// Whether Left/Right step this setting's value in place.
    pub(crate) const fn adjusts_with_arrows(self) -> bool {
        !self.is_action_only() && !self.opens_model_picker() && !matches!(self, Self::Shortcut(_))
    }

    pub(crate) const fn is_action_only(self) -> bool {
        matches!(self, Self::ManageProviders)
    }

    pub(crate) const fn is_ui_only(self) -> bool {
        self.is_next_session()
            || matches!(
                self,
                Self::CodeTheme
                    | Self::UiTheme
                    | Self::TransparentBackground
                    | Self::Animations
                    | Self::BrandMark
                    | Self::MaxReadingWidth
                    | Self::HeaderItem(_)
                    | Self::MouseScrollLines
                    | Self::ShowSuccessfulCommandOutput
                    | Self::CopyButtonPosition
                    | Self::ShowTips
                    | Self::Shortcut(_)
            )
    }

    pub(crate) const fn opens_inline_editor(self) -> bool {
        matches!(self, Self::ContextWindow | Self::MaxReadingWidth)
    }

    pub(crate) const fn opens_model_picker(self) -> bool {
        matches!(
            self,
            Self::ActiveModel
                | Self::CompactionModel
                | Self::ApprovalReviewModel
                | Self::SubagentDefaultModel
                | Self::SubagentRoleModel
        )
    }

    pub(crate) const fn opens_reasoning_picker(self) -> bool {
        matches!(
            self,
            Self::ReasoningEffort
                | Self::CompactionReasoning
                | Self::ApprovalReviewReasoning
                | Self::SubagentDefaultReasoning
                | Self::SubagentRoleReasoning
        )
    }
}
