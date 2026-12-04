//! Pure leaf helper for writing text to the host system clipboard.
//!
//! Kept independent of `TuiState` and `controller` so standalone dialogs,
//! setup flows, and the live controller all depend strictly downward.

pub(in crate::tui) async fn write_system_clipboard(text: &str) -> Result<(), String> {
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = text;
        Err("system clipboard is unavailable".to_owned())
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        let text = text.to_owned();
        match tokio::time::timeout(
            std::time::Duration::from_millis(300),
            tokio::task::spawn_blocking(move || {
                let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
                clipboard.set_text(text).map_err(|error| error.to_string())
            }),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(format!("clipboard task failed: {error}")),
            Err(_) => Err("clipboard timed out".to_owned()),
        }
    }
}
