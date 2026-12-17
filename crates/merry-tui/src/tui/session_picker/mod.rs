//! Self-contained, strictly lower-triangular Session Picker workbench.
//! Internal dependency order: `time -> model -> state -> render_chrome -> render / store -> runner -> mod`.

mod model;
mod render;
mod render_chrome;
mod runner;
mod state;
mod store;
mod time;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use model::SessionPickerEntry;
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
    SessionPickerAsyncEvent, copy_session_id_to_clipboard, delete_session_persisted,
    load_picker_entries, rename_session_persisted, spawn_fts_search, spawn_preview_load,
};
