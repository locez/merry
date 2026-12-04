//! Pure data contracts for the Session Picker workbench.
//!
//! Strictly lower-triangular: depends only on `merry`, `merry-app`, and `std`
//! (never on `TuiState`, `Overlay`, `tui::runtime`, or `controller`).

use merry::{SessionPreview, coding::CodingSessionResumeFailure, events::SessionId};
use merry_app::session_list::TuiSessionMetadata;
use std::path::PathBuf;

/// Result returned by standalone `merry resume` session picking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPickerSelection {
    New,
    Resume(TuiSessionMetadata),
    Quit,
}

/// Modal notice shown over the session picker when a selected session cannot be
/// resumed directly (for example, an incompatible legacy format or active lock).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerNotice {
    pub(crate) kind: CodingSessionResumeFailure,
    pub(crate) session_dir: PathBuf,
}

/// One session row loaded into the picker along with its non-blocking lock state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerEntry {
    pub(crate) metadata: TuiSessionMetadata,
    pub(crate) in_use: bool,
}

/// Directory filter scope toggled via `Tab` or the header scope chip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionPickerScope {
    #[default]
    CurrentWorkspace,
    AllWorkspaces,
}

impl SessionPickerScope {
    #[must_use]
    pub(crate) const fn toggle(self) -> Self {
        match self {
            Self::CurrentWorkspace => Self::AllWorkspaces,
            Self::AllWorkspaces => Self::CurrentWorkspace,
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::CurrentWorkspace => "This dir",
            Self::AllWorkspaces => "All dirs",
        }
    }
}

/// Origin filter cycled via `Shift+Tab` / `Alt+O` or the header origin chip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionOriginFilter {
    #[default]
    All,
    Tui,
    Headless,
}

impl SessionOriginFilter {
    #[must_use]
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::All => Self::Tui,
            Self::Tui => Self::Headless,
            Self::Headless => Self::All,
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::All => "TUI+CLI",
            Self::Tui => "TUI",
            Self::Headless => "CLI",
        }
    }

    #[must_use]
    pub(crate) const fn matches(self, headless: bool) -> bool {
        match self {
            Self::All => true,
            Self::Tui => !headless,
            Self::Headless => headless,
        }
    }
}

/// Async load state for a single session's right-pane conversation preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreviewState {
    Loading,
    Loaded(SessionPreview),
    Unavailable(String),
}

/// Transient status message displayed in the picker footer bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PickerFeedback {
    pub(crate) message: String,
    pub(crate) is_error: bool,
}

/// Action emitted by `SessionPickerOverlay` to its host (either the live
/// controller overlay or the standalone `merry resume` runner).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPickerCommand {
    None,
    Close,
    Resume(TuiSessionMetadata),
    NewSession,
    SearchFts {
        query: String,
    },
    LoadPreview(SessionId),
    Rename {
        session_id: SessionId,
        topic: Option<String>,
    },
    Delete(SessionId),
    CopyId(SessionId),
}

/// Pointer hit target inside the Session Picker modal, shared between
/// `render.rs` and host click handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPickerPointer {
    Close,
    DismissBackdrop,
    ClearSearch,
    ToggleScope,
    CycleOrigin,
    OpenDetail,
    CloseDetail,
    SelectRow(SessionId),
    FooterResume,
    FooterNew,
    FooterRename,
    FooterDelete,
    FooterCopyId,
    RenameSave,
    RenameReset,
    RenameCancel,
    ConfirmDeleteCancel,
    ConfirmDeleteAccept,
    ConfirmSwitchCancel,
    ConfirmSwitchAccept,
    NoticeNew,
    NoticeBack,
    NoticeQuit,
}

/// Normalized display title for a session entry.
#[must_use]
pub(crate) fn session_display_title(metadata: &TuiSessionMetadata) -> &str {
    metadata
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .unwrap_or("Untitled session")
}
