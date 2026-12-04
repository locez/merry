//! Self-contained, strictly lower-triangular Session Picker workbench.
//!
//! Internal dependency order (zero cycles):
//! `time -> model -> state -> render / store -> runner -> mod`

mod model;
mod render;
mod runner;
mod state;
mod store;
mod time;

#[cfg(test)]
mod tests;

pub(crate) use model::{
    SessionPickerCommand, SessionPickerNotice, SessionPickerPointer, SessionPickerSelection,
};
pub(crate) use render::{
    render_session_picker, session_picker_is_detail_pane, session_picker_pointer,
    session_picker_viewport_metrics,
};
pub(crate) use runner::{SessionPickerLaunchOptions, pick_session};
pub(crate) use state::SessionPickerOverlay;
pub(crate) use store::{
    delete_session_persisted, load_picker_entries, load_session_preview, rename_session_persisted,
    search_session_ids,
};
