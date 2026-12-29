//! PDF file detection, response contract, and feature-gated `hayro` dispatch.

use std::{fs, path::Path};

use merry_core::MimeType;
use merry_runtime::ToolExecutionOutcome;
use serde::{Deserialize, Serialize};

#[cfg(not(feature = "pdf"))]
use crate::errors::{DomainError, ERROR_INVALID_DOCUMENT};
use crate::{
    config::WorkspaceToolLimits, errors::BlockingToolError, path::ValidatedToolPath,
    read::input::PdfReadFormat,
};

#[cfg(all(test, feature = "pdf"))]
pub(crate) use super::pdf_hayro::parse_page_range;

/// Maximum PDF file size accepted by `read_file` (50 MiB).
pub(super) const MAX_PDF_BYTES: usize = 50 * 1024 * 1024;
const PDF_MAGIC: &[u8; 5] = b"%PDF-";

/// Structured success envelope produced by `read_file` when rendering PDF pages as images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReadPdfPagesSuccess {
    /// Always `true` for a successful PDF page render.
    pub ok: bool,
    /// Stable tool name (`read_file`).
    pub tool: String,
    /// Content kind discriminant (`pdf_pages`).
    pub kind: String,
    /// Normalized display path.
    pub path: String,
    /// Total number of pages in the PDF document.
    pub total_pages: usize,
    /// One-based page numbers rendered and attached in order.
    pub rendered_pages: Vec<usize>,
    /// Source PDF file size in bytes.
    pub source_bytes: usize,
    /// Combined PNG byte size of all attached page images.
    pub total_png_bytes: usize,
}

/// Detects whether a file should be handled as a PDF document.
pub(super) fn is_pdf_file(path: &Path, sniff_bytes: &[u8]) -> bool {
    sniff_bytes.starts_with(PDF_MAGIC) || super::has_extension(path, "pdf")
}

pub(super) struct PdfReadRequest<'a> {
    pub(super) path: &'a Path,
    pub(super) sniff: &'a [u8],
    pub(super) file_bytes: u64,
    pub(super) pages: Option<&'a str>,
    pub(super) format: PdfReadFormat,
    pub(super) start_line: usize,
    pub(super) max_lines: usize,
}

pub(super) fn read_resolved_pdf(
    relative: &ValidatedToolPath,
    file: &mut fs::File,
    request: PdfReadRequest<'_>,
    limits: &WorkspaceToolLimits,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ToolExecutionOutcome, BlockingToolError> {
    if request.pages.is_none() && request.format != PdfReadFormat::Text {
        let mime = MimeType::new("application/pdf").expect("static pdf mime");
        return super::read_media_file(
            relative,
            request.path,
            mime,
            request.sniff,
            request.file_bytes,
            (MAX_PDF_BYTES / (1024 * 1024)) as u64,
        );
    }
    #[cfg(feature = "pdf")]
    {
        super::pdf_hayro::read_resolved_pdf(relative, file, request, limits, is_cancelled)
    }
    #[cfg(not(feature = "pdf"))]
    {
        let _ = (relative, file, limits);
        let _ = (request.start_line, request.max_lines);
        if is_cancelled() {
            return Err(BlockingToolError::Cancelled);
        }
        Err(DomainError::new(
            ERROR_INVALID_DOCUMENT,
            "PDF page rendering and text extraction are disabled in this build (compiled without the `pdf` feature)",
        )
        .into())
    }
}
