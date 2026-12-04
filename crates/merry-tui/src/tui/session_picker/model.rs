//! Pure data contracts for the Session Picker workbench.

use merry::{SessionPreview, coding::CodingSessionResumeFailure, events::SessionId};
use merry_app::session_list::TuiSessionMetadata;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPickerSelection {
    New,
    Resume(TuiSessionMetadata),
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerNotice {
    pub(crate) kind: CodingSessionResumeFailure,
    pub(crate) session_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionPickerEntry {
    pub(crate) metadata: TuiSessionMetadata,
    pub(crate) in_use: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionPickerScope {
    #[default]
    CurrentWorkspace,
    AllWorkspaces,
}

impl SessionPickerScope {
    pub(crate) const fn toggle(self) -> Self {
        match self {
            Self::CurrentWorkspace => Self::AllWorkspaces,
            Self::AllWorkspaces => Self::CurrentWorkspace,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::CurrentWorkspace => "This dir",
            Self::AllWorkspaces => "All dirs",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionOriginFilter {
    #[default]
    All,
    Tui,
    Headless,
}

impl SessionOriginFilter {
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::All => Self::Tui,
            Self::Tui => Self::Headless,
            Self::Headless => Self::All,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::All => "TUI+CLI",
            Self::Tui => "TUI",
            Self::Headless => "CLI",
        }
    }

    pub(crate) const fn matches(self, headless: bool) -> bool {
        match self {
            Self::All => true,
            Self::Tui => !headless,
            Self::Headless => headless,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreviewState {
    Loading,
    Loaded(SessionPreview),
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PickerFeedback {
    pub(crate) message: String,
    pub(crate) is_error: bool,
}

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

pub(crate) fn session_display_title(metadata: &TuiSessionMetadata) -> &str {
    metadata
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .unwrap_or("Untitled session")
}
