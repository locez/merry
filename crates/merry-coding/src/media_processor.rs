//! On-demand PDF-to-PNG rasterization for vision-only models.

use merry_llm::{MediaCapabilities, ModelMedia};
use merry_runtime::{
    AdaptedMedia, DefaultMediaProcessor, MAX_USER_IMAGES, MediaBytesLoader, MediaProcessor,
    MediaStoreFuture, RuntimeError, StoredMediaRef, UserMediaSource,
};
use tokio_util::sync::CancellationToken;

/// Adapts PDF attachments into PNG pages when the model supports images but not native PDFs.
#[derive(Debug, Default)]
pub struct PdfRasterizingMediaProcessor;

impl MediaProcessor for PdfRasterizingMediaProcessor {
    fn adapt_for_model<'a>(
        &'a self,
        m: &'a StoredMediaRef,
        l: &'a dyn MediaBytesLoader,
        c: &'a MediaCapabilities,
        tok: CancellationToken,
    ) -> MediaStoreFuture<'a, Result<AdaptedMedia, RuntimeError>> {
        Box::pin(async move {
            let pdf = m.summary.mime_type.as_str() == "application/pdf" && m.remote_url.is_none();
            if !(pdf && !c.input_modalities.pdf && c.input_modalities.image) {
                return DefaultMediaProcessor.adapt_for_model(m, l, c, tok).await;
            }
            let err = |reason: String| RuntimeError::InvalidUserImageInput { reason };
            if tok.is_cancelled() {
                return Err(err("PDF rasterization cancelled".into()));
            }
            let bytes = l.load_bytes(m).await?;
            let task = tokio::task::spawn_blocking(move || {
                merry_tools::render_pdf_bytes_to_png_pages(&bytes, MAX_USER_IMAGES)
            });
            let Ok(pages) = task.await.map_err(|e| err(e.to_string()))? else {
                let note = format!("[PDF {} failed to rasterize]", m.summary.label);
                return Ok(AdaptedMedia::DemoteToArtifact { note });
            };
            let mut out = Vec::with_capacity(pages.len());
            for (i, p) in pages.into_iter().enumerate() {
                if let UserMediaSource::Bytes(b) = p.source {
                    let lbl = format!("{}#page={}", m.summary.label, i + 1);
                    let png = ModelMedia::png(&lbl, b, p.width.unwrap_or(1), p.height.unwrap_or(1));
                    out.push(png.map_err(|e| err(e.to_string()))?);
                }
            }
            Ok(AdaptedMedia::Deliver(out))
        })
    }
}
