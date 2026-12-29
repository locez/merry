//! Validated user messages admitted into runtime steps.

use crate::{
    EphemeralContextScope, EphemeralTurnContext, PromptBlock, RuntimeError,
    prompt::merge_prompt_blocks,
};
use merry_core::{
    ArtifactId, MediaKind, MimeType,
    media::{probe_image_dimensions, validate_media_magic_bytes, validate_remote_http_url},
};
use merry_llm::{ModelContent, ModelMedia};
use std::{borrow::Cow, path::PathBuf, sync::Arc};

/// Maximum number of media attachments accepted in one user message.
pub const MAX_USER_IMAGES: usize = 100;
/// Maximum encoded PNG size accepted for one image.
pub const MAX_USER_IMAGE_PNG_BYTES: usize = 10 * 1024 * 1024;
/// Legacy 20 MiB inline-budget constant retained for tool/adapter callers.
pub const MAX_USER_IMAGE_TOTAL_PNG_BYTES: usize = 20 * 1024 * 1024;
/// In-memory OOM cap for raw `UserMediaSource::Bytes` in one user message (256 MiB).
const MAX_USER_MESSAGE_IN_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Maximum width or height accepted for one image.
pub const MAX_USER_IMAGE_DIMENSION: u32 = 8_000;
/// Maximum decoded pixel count accepted for one image.
pub const MAX_USER_IMAGE_PIXELS: u64 = 32_000_000;

/// Source for one user- or tool-supplied multimodal media attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserMediaSource {
    Bytes(Arc<[u8]>),
    FilePath(PathBuf),
    RemoteUrl(String),
    Artifact(ArtifactId),
}

/// Returns the canonical one-based label for a user image.
pub fn user_image_label(index: usize) -> Result<String, RuntimeError> {
    if index == 0 {
        return Err(invalid_image("user image label index must start at one"));
    }
    Ok(format!("[Image #{index}]"))
}

/// A validated multimodal media attachment supplied by a user or tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMediaInput {
    pub label: String,
    pub mime_type: MimeType,
    pub source: UserMediaSource,
    pub filename: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub page_count: Option<u32>,
}

impl UserMediaInput {
    fn make(
        label: &str,
        mime_type: MimeType,
        source: UserMediaSource,
        filename: Option<String>,
        dims: Option<(u32, u32)>,
    ) -> Result<Self, RuntimeError> {
        if label.trim().is_empty() || label.chars().any(char::is_control) {
            return Err(invalid_image(
                "user media label must be non-blank and control-free",
            ));
        }
        if let Some((w, h)) = dims {
            if w == 0 || h == 0 || w > MAX_USER_IMAGE_DIMENSION || h > MAX_USER_IMAGE_DIMENSION {
                return Err(invalid_image("user image dimensions must be in 1..=8000"));
            }
            if u64::from(w).saturating_mul(u64::from(h)) > MAX_USER_IMAGE_PIXELS {
                return Err(invalid_image(
                    "one user image must not exceed 32 million pixels",
                ));
            }
        }
        Ok(Self {
            label: label.to_owned(),
            mime_type,
            source,
            filename,
            width: dims.map(|d| d.0),
            height: dims.map(|d| d.1),
            duration_ms: None,
            page_count: None,
        })
    }

    pub fn png(
        label: &str,
        png_bytes: impl Into<Arc<[u8]>>,
        w: u32,
        h: u32,
    ) -> Result<Self, RuntimeError> {
        let b = png_bytes.into();
        let mime = MimeType::new("image/png").expect("static png mime");
        validate_media_magic_bytes(&mime, &b)
            .map_err(|_| invalid_image("user image bytes must contain normalized PNG data"))?;
        if b.len() > MAX_USER_IMAGE_PNG_BYTES {
            return Err(invalid_image(
                "one user image encoded PNG must be at most 10 MiB",
            ));
        }
        Self::make(label, mime, UserMediaSource::Bytes(b), None, Some((w, h)))
    }

    pub fn from_bytes(
        label: &str,
        mime: MimeType,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<Self, RuntimeError> {
        let b = bytes.into();
        validate_media_magic_bytes(&mime, &b).map_err(|e| invalid_image(e.to_string()))?;
        let dims = probe_image_dimensions(&mime, &b);
        Self::make(label, mime, UserMediaSource::Bytes(b), None, dims)
    }

    pub fn from_file_path(
        label: &str,
        path: impl Into<PathBuf>,
        mime: Option<MimeType>,
    ) -> Result<Self, RuntimeError> {
        let path = path.into();
        let mime = match mime {
            Some(m) => m,
            None => path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(MimeType::from_extension)
                .ok_or_else(|| invalid_image("cannot infer MIME type from file extension"))?,
        };
        let name = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        let dims = (mime.media_kind() == MediaKind::Image)
            .then(|| {
                use std::io::Read;
                let mut hdr = [0u8; 65_536];
                let n = std::fs::File::open(&path).ok()?.read(&mut hdr).ok()?;
                probe_image_dimensions(&mime, &hdr[..n])
            })
            .flatten();
        Self::make(label, mime, UserMediaSource::FilePath(path), name, dims)
    }

    pub fn from_remote_url(
        label: &str,
        mime: MimeType,
        url: impl Into<String>,
    ) -> Result<Self, RuntimeError> {
        let url = url.into();
        validate_remote_http_url(&url).map_err(|e| invalid_image(e.to_string()))?;
        Self::make(label, mime, UserMediaSource::RemoteUrl(url), None, None)
    }

    pub fn from_artifact(
        label: &str,
        mime: MimeType,
        id: ArtifactId,
    ) -> Result<Self, RuntimeError> {
        Self::make(label, mime, UserMediaSource::Artifact(id), None, None)
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
    #[must_use]
    pub fn kind(&self) -> MediaKind {
        self.mime_type.media_kind()
    }
    #[must_use]
    pub fn mime_type(&self) -> &MimeType {
        &self.mime_type
    }
    #[must_use]
    pub fn inline_bytes(&self) -> Option<&[u8]> {
        match &self.source {
            UserMediaSource::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn model_media_sync(&self) -> Result<ModelMedia, merry_llm::ModelError> {
        let mut m = match &self.source {
            UserMediaSource::Bytes(b) => {
                ModelMedia::inline_bytes(self.mime_type.clone(), &self.label, Arc::clone(b))?
            }
            UserMediaSource::RemoteUrl(u) => {
                ModelMedia::remote_url(self.mime_type.clone(), &self.label, u.clone())?
            }
            _ => {
                return Err(merry_llm::ModelError::invalid_request(
                    "file/artifact media requires async resolution",
                ));
            }
        };
        m.filename.clone_from(&self.filename);
        if self.width.is_some() && self.height.is_some() {
            (m.width, m.height) = (self.width, self.height);
        }
        (m.duration_ms, m.page_count) = (self.duration_ms, self.page_count);
        Ok(m)
    }
}

/// One validated user message with zero or more multimodal media attachments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessageInput {
    text: String,
    media: Vec<UserMediaInput>,
}

impl UserMessageInput {
    /// Creates a text-only user message.
    pub fn text_only(text: &str) -> Result<Self, RuntimeError> {
        Self::new(text, Vec::new())
    }

    /// Creates a user message with ordered media attachments (blank text allowed when media non-empty).
    pub fn new(text: &str, media: Vec<UserMediaInput>) -> Result<Self, RuntimeError> {
        let sanitized = sanitize_freeform_text(text);
        let text = sanitized.as_ref();
        if media.is_empty() {
            validate_user_text(text)?;
        }
        if media.len() > MAX_USER_IMAGES {
            return Err(invalid_image(format!(
                "one user message may contain at most {MAX_USER_IMAGES} media attachments"
            )));
        }
        let mut total_inline_bytes = 0_usize;
        for item in &media {
            if let Some(bytes) = item.inline_bytes() {
                total_inline_bytes = total_inline_bytes
                    .checked_add(bytes.len())
                    .ok_or_else(|| invalid_image("user media total byte count overflowed"))?;
            }
        }
        if total_inline_bytes > MAX_USER_MESSAGE_IN_MEMORY_BYTES {
            return Err(invalid_image(
                "one user message in-memory media data must total at most 256 MiB",
            ));
        }
        let final_text = if text.trim().is_empty() {
            media
                .iter()
                .map(UserMediaInput::label)
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            sanitized.into_owned()
        };
        Ok(Self {
            text: final_text,
            media,
        })
    }

    /// Full user text (auto-labeled from attached media when text was blank).
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Ordered multimodal media attachments.
    #[must_use]
    pub fn media(&self) -> &[UserMediaInput] {
        &self.media
    }

    pub(crate) fn model_content(&self) -> Result<ModelContent, merry_llm::ModelError> {
        if self.media.is_empty() {
            return ModelContent::text(self.text());
        }
        let media = self
            .media
            .iter()
            .map(UserMediaInput::model_media_sync)
            .collect::<Result<Vec<_>, _>>()?;
        ModelContent::user_with_media(self.text(), media)
    }
}

/// Input snapshot for a runtime step.
///
/// Runtime state such as context, artifacts, tool continuations, and ledger
/// facts is read from the owning session rather than passed as raw chat history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepInput {
    user_messages: Vec<UserMessageInput>,
    user_texts: Vec<String>,
    loop_control_texts: Vec<String>,
    dynamic_steering_notes: Vec<String>,
    ephemeral_context: Option<EphemeralTurnContext>,
    hook_ephemeral_blocks: Vec<PromptBlock>,
}

impl StepInput {
    /// Creates a user-text step input.
    pub fn user_text(text: &str) -> Result<Self, RuntimeError> {
        Self::user_texts([text])
    }

    /// Creates a step input with multiple consecutive text-only user messages.
    pub fn user_texts<I, S>(texts: I) -> Result<Self, RuntimeError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let messages = texts
            .into_iter()
            .map(|text| UserMessageInput::text_only(text.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_user_messages(messages)
    }

    /// Creates a step input with consecutive validated user messages.
    pub fn from_user_messages<I>(messages: I) -> Result<Self, RuntimeError>
    where
        I: IntoIterator<Item = UserMessageInput>,
    {
        let user_messages = messages.into_iter().collect::<Vec<_>>();
        if user_messages.is_empty() {
            return Err(RuntimeError::InvalidStepInput {
                reason: "user text burst must contain at least one message",
            });
        }
        let user_texts = user_messages
            .iter()
            .map(|message| message.text().to_owned())
            .collect();

        Ok(Self {
            user_messages,
            user_texts,
            loop_control_texts: Vec::new(),
            dynamic_steering_notes: Vec::new(),
            ephemeral_context: None,
            hook_ephemeral_blocks: Vec::new(),
        })
    }

    /// Attaches turn-level non-persisted ephemeral prompt blocks to this step input.
    #[must_use]
    pub fn with_ephemeral_context(mut self, context: EphemeralTurnContext) -> Self {
        self.ephemeral_context = (!context.is_empty()).then_some(context);
        self
    }

    /// Returns any turn-level ephemeral context attached to this input.
    #[must_use]
    pub fn ephemeral_context(&self) -> Option<&EphemeralTurnContext> {
        self.ephemeral_context.as_ref()
    }

    pub(crate) fn loop_control_text(text: &str) -> Result<Self, RuntimeError> {
        let message = UserMessageInput::text_only(text)?;
        Ok(Self {
            user_messages: Vec::new(),
            user_texts: Vec::new(),
            loop_control_texts: vec![message.text().to_owned()],
            dynamic_steering_notes: Vec::new(),
            ephemeral_context: None,
            hook_ephemeral_blocks: Vec::new(),
        })
    }

    pub(crate) fn no_new_user_input() -> Self {
        Self {
            user_messages: Vec::new(),
            user_texts: Vec::new(),
            loop_control_texts: Vec::new(),
            dynamic_steering_notes: Vec::new(),
            ephemeral_context: None,
            hook_ephemeral_blocks: Vec::new(),
        }
    }

    /// Appends a non-persisted dynamic steering note delivered in the trailing
    /// turn-volatile segment without polluting user history.
    pub(crate) fn append_steering_note(&mut self, text: &str) -> Result<(), RuntimeError> {
        let message = UserMessageInput::text_only(text)?;
        self.dynamic_steering_notes.push(message.text().to_owned());
        Ok(())
    }

    /// Appends a non-persisted loop-control message delivered in the trailing
    /// turn-volatile segment without polluting durable user history.
    pub(crate) fn append_loop_control_text(&mut self, text: &str) -> Result<(), RuntimeError> {
        let message = UserMessageInput::text_only(text)?;
        self.loop_control_texts.push(message.text().to_owned());
        Ok(())
    }

    pub(crate) fn set_ephemeral_context(&mut self, context: EphemeralTurnContext) {
        self.ephemeral_context = (!context.is_empty()).then_some(context);
    }

    pub(crate) fn append_hook_ephemeral_blocks(&mut self, blocks: Vec<PromptBlock>) {
        merge_prompt_blocks(&mut self.hook_ephemeral_blocks, blocks);
    }

    /// Borrows the first user text for this step.
    #[must_use]
    pub fn text(&self) -> &str {
        self.user_texts
            .first()
            .map(String::as_str)
            .expect("StepInput::text is available only for user text inputs")
    }

    /// Borrows the persistent user texts for this step.
    #[must_use]
    pub fn texts(&self) -> &[String] {
        &self.user_texts
    }

    /// Borrows the validated persistent user messages for this step.
    #[must_use]
    pub fn user_messages(&self) -> &[UserMessageInput] {
        &self.user_messages
    }

    pub(crate) fn user_messages_for_history(&self) -> &[UserMessageInput] {
        &self.user_messages
    }

    pub(crate) fn loop_control_texts(&self) -> &[String] {
        &self.loop_control_texts
    }

    pub(crate) fn dynamic_steering_notes(&self) -> &[String] {
        &self.dynamic_steering_notes
    }

    /// Returns the merged ephemeral blocks for this step (turn-level blocks
    /// first, with hook-level blocks replacing any matching tag in place).
    pub(crate) fn resolved_ephemeral_blocks(&self) -> Vec<PromptBlock> {
        let mut blocks = self
            .ephemeral_context
            .as_ref()
            .map(|ctx| ctx.blocks().to_vec())
            .unwrap_or_default();
        merge_prompt_blocks(&mut blocks, self.hook_ephemeral_blocks.iter().cloned());
        blocks
    }

    /// Returns the rendered `FirstStep`-scoped ephemeral blocks that will not
    /// persist to later steps of this turn (used to keep the soft compaction
    /// trigger unaffected by one-shot context while preserving the hard window
    /// ceiling).
    pub(crate) fn first_step_ephemeral_blocks(&self) -> Vec<PromptBlock> {
        let Some(context) = self.ephemeral_context.as_ref() else {
            return Vec::new();
        };
        if context.scope() != EphemeralContextScope::FirstStep {
            return Vec::new();
        }
        let mut blocks = context.blocks().to_vec();
        for hook_block in &self.hook_ephemeral_blocks {
            if let Some(existing) = blocks
                .iter_mut()
                .find(|item| item.tag() == hook_block.tag())
            {
                *existing = hook_block.clone();
            }
        }
        blocks
    }
}

/// Normalizes CRLF (`\r\n`) and bare CR (`\r`) line breaks into `\n`.
///
/// Borrows `text` without allocating when it contains no carriage returns.
#[must_use]
pub fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    Cow::Owned(normalized)
}

pub(crate) fn is_stripped_control_char(ch: char) -> bool {
    ch.is_control() && ch != '\n' && ch != '\t'
}

/// Sanitizes untrusted freeform natural-language text for runtime storage and
/// model requests.
///
/// - Normalizes CRLF (`\r\n`) and bare CR (`\r`) line breaks into `\n`.
/// - Preserves `\n` and `\t`.
/// - Strips all other Unicode control characters (`char::is_control()`),
///   including NUL (`\0`), BEL (`\x07`), ESC (`\x1b`), DEL (`\x7f`), and C1
///   controls, so dirty upstream text never aborts a turn or leaks terminal
///   escape sequences.
/// - Borrows `text` without allocating when it is already clean.
#[must_use]
pub fn sanitize_freeform_text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_stripped_control_char) {
        return Cow::Borrowed(text);
    }

    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut stripped_controls = 0_usize;
    let mut stripped_nuls = 0_usize;
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            cleaned.push('\n');
        } else if ch == '\0' {
            stripped_nuls += 1;
            stripped_controls += 1;
        } else if is_stripped_control_char(ch) {
            stripped_controls += 1;
        } else {
            cleaned.push(ch);
        }
    }

    if stripped_nuls > 0 {
        tracing::warn!(
            event = "input.sanitized_control_chars",
            stripped_controls,
            stripped_nuls,
            "stripped NUL and control characters from freeform text"
        );
    } else if stripped_controls > 0 {
        tracing::debug!(
            event = "input.sanitized_control_chars",
            stripped_controls,
            "stripped non-whitespace control characters from freeform text"
        );
    }

    Cow::Owned(cleaned)
}

pub(crate) fn validate_user_text(text: &str) -> Result<(), RuntimeError> {
    if text.trim().is_empty() {
        return Err(RuntimeError::InvalidStepInput {
            reason: "user text must not be blank",
        });
    }

    Ok(())
}

fn invalid_image(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidUserImageInput {
        reason: reason.into(),
    }
}
