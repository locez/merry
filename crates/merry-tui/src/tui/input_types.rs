use merry::coding::RuntimeError;
use merry::media::{MediaKind, MimeType, UserMediaInput, UserMessageInput};
use std::{path::Path, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DraftImage {
    media: UserMediaInput,
}

impl DraftImage {
    #[cfg(test)]
    pub(crate) fn new(
        png_bytes: impl Into<Arc<[u8]>>,
        width: u32,
        height: u32,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            media: UserMediaInput::png("[Image #1]", png_bytes, width, height)?,
        })
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub(crate) fn from_encoded(
        mime_type: MimeType,
        bytes: impl Into<Arc<[u8]>>,
        width: u32,
        height: u32,
        filename: Option<String>,
    ) -> Result<Self, RuntimeError> {
        let mut media = UserMediaInput::from_bytes("[Image #1]", mime_type, bytes)?;
        media.width = Some(width);
        media.height = Some(height);
        media.filename = filename;
        Ok(Self { media })
    }

    pub(crate) fn from_file(path: &Path) -> Result<Self, RuntimeError> {
        Ok(Self {
            media: UserMediaInput::from_file_path("[Attachment #1]", path, None)?,
        })
    }

    #[must_use]
    pub(crate) fn is_image(&self) -> bool {
        self.media.kind() == MediaKind::Image
    }

    #[must_use]
    pub(crate) fn file_placeholder(&self) -> String {
        let tag = match (self.media.mime_type().as_str(), self.media.kind()) {
            ("application/pdf", _) => "PDF",
            (_, MediaKind::Audio) => "Audio",
            (_, MediaKind::Video) => "Video",
            (_, MediaKind::Image) => "Image",
            _ => "File",
        };
        let raw = self.media.filename.as_deref().unwrap_or("attachment");
        let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
        let name = clean.trim();
        let name = if name.is_empty() { "attachment" } else { name };
        format!("[{tag}: {name}]")
    }

    pub(crate) fn to_labeled_media(&self, label: &str) -> UserMediaInput {
        let mut media = self.media.clone();
        media.label = label.to_owned();
        media
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TuiSubmission {
    pub(crate) text: String,
    pub(crate) history_text: String,
    pub(crate) images: Vec<UserMediaInput>,
}

impl TuiSubmission {
    pub(crate) fn into_user_message_and_history(
        self,
    ) -> Result<(UserMessageInput, String), RuntimeError> {
        let Self {
            text,
            history_text,
            images,
        } = self;
        let message = UserMessageInput::new(&text, images)?;
        Ok((message, history_text))
    }
}
