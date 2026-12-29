//! On-demand PDF-to-PNG rasterization with disk-backed page caching for vision-only models.

use merry_core::{MediaKind, MimeType, media::probe_image_dimensions};
use merry_llm::{MediaCapabilities, ModelMedia};
use merry_runtime::{
    AdaptedMedia, DefaultMediaProcessor, MediaBytesLoader, MediaProcessor, MediaStoreFuture,
    RuntimeError, StoredMediaRef, UserMediaSource,
};
use merry_tools::render_pdf_bytes_to_png_pages;
use tokio_util::sync::CancellationToken;

const MAX_PAGES: usize = 20;
const DEFAULT_PAGE_PNG_BYTES: usize = 1024 * 1024;

/// Adapts PDF attachments into cached PNG pages when the model supports images but not native PDFs.
#[derive(Debug, Default)]
pub struct PdfRasterizingMediaProcessor;

fn page_budgets(caps: &MediaCapabilities) -> (usize, usize) {
    let limit = caps
        .max_media_items_per_request
        .map_or(MAX_PAGES, |n| n as usize)
        .clamp(1, MAX_PAGES);
    let mut per_page = DEFAULT_PAGE_PNG_BYTES;
    if let Some(part) = caps.inline_part_limit(MediaKind::Image) {
        per_page = per_page.min((part.saturating_mul(3) / 4) as usize);
    }
    if let Some(req) = caps.max_inline_request_bytes {
        let raw = (req.saturating_mul(3) / 4) as usize;
        per_page = per_page.min((raw / limit).max(16 * 1024).min(raw));
    }
    (limit, per_page.max(1024))
}

fn artifact_id_suffix(item: &StoredMediaRef) -> String {
    item.summary
        .artifact_id
        .as_ref()
        .map(|a| format!(" artifact_id={a}"))
        .unwrap_or_default()
}

fn finish_adapted(item: &StoredMediaRef, pages: Vec<ModelMedia>, total: usize) -> AdaptedMedia {
    let id = artifact_id_suffix(item);
    let label = &item.summary.label;
    if pages.is_empty() {
        AdaptedMedia::DemoteToArtifact {
            note: format!(
                "[PDF {label}{id}: no pages fit inline budget ({total} pages); use read_file(pages=...) or format=\"text\"]"
            ),
        }
    } else if pages.len() < total {
        let note = format!(
            "[PDF {label}{id}: rendered pages 1-{} of {total}; use read_file(pages=...) for remaining pages]",
            pages.len()
        );
        AdaptedMedia::DeliverWithNote { media: pages, note }
    } else {
        AdaptedMedia::Deliver(pages)
    }
}

async fn load_cached(
    item: &StoredMediaRef,
    loader: &dyn MediaBytesLoader,
    pfx: &str,
) -> Option<(Vec<ModelMedia>, usize)> {
    let raw = loader.get_cache_bytes(&format!("{pfx}.txt")).await.ok()??;
    let (n, total) = std::str::from_utf8(&raw).ok()?.trim().split_once('/')?;
    let (n, total): (usize, usize) = (n.parse().ok()?, total.parse().ok()?);
    if n == 0 || n > MAX_PAGES || n > total {
        return None;
    }
    let png_mime = MimeType::new("image/png").ok()?;
    let mut out = Vec::with_capacity(n);
    for p in 1..=n {
        let png = loader
            .get_cache_bytes(&format!("{pfx}_p{p}.png"))
            .await
            .ok()??;
        let (w, h) = probe_image_dimensions(&png_mime, &png)?;
        out.push(ModelMedia::png(&format!("{}#page={p}", item.summary.label), png, w, h).ok()?);
    }
    Some((out, total))
}

impl MediaProcessor for PdfRasterizingMediaProcessor {
    fn adapt_for_model<'a>(
        &'a self,
        item: &'a StoredMediaRef,
        loader: &'a dyn MediaBytesLoader,
        caps: &'a MediaCapabilities,
        cancel: CancellationToken,
    ) -> MediaStoreFuture<'a, Result<AdaptedMedia, RuntimeError>> {
        Box::pin(async move {
            let s = &item.summary;
            let pdf = s.mime_type.as_str() == "application/pdf" && item.remote_url.is_none();
            if !(pdf && !caps.input_modalities.pdf && caps.input_modalities.image) {
                return DefaultMediaProcessor
                    .adapt_for_model(item, loader, caps, cancel)
                    .await;
            }
            let invalid = |reason: String| RuntimeError::InvalidUserImageInput { reason };
            if cancel.is_cancelled() {
                return Err(invalid("PDF rasterization cancelled".into()));
            }
            let (limit, per_page) = page_budgets(caps);
            let req_cap = caps.max_inline_request_bytes;
            let pfx = format!(
                "cache/pdf_pages/{}_{limit}_{per_page}_{}",
                s.sha256,
                req_cap.unwrap_or(0)
            );
            if let Some((cached, total)) = load_cached(item, loader, &pfx).await {
                return Ok(finish_adapted(item, cached, total));
            }
            let bytes = loader.load_bytes(item).await?;
            let task = tokio::task::spawn_blocking(move || {
                render_pdf_bytes_to_png_pages(&bytes, limit, Some(per_page))
            });
            let Ok((pages, total)) = task.await.map_err(|e| invalid(e.to_string()))? else {
                let id = artifact_id_suffix(item);
                return Ok(AdaptedMedia::DemoteToArtifact {
                    note: format!("[PDF {}{id}: failed to rasterize]", s.label),
                });
            };
            let (mut out, mut used_b64, mut cache_ok) =
                (Vec::with_capacity(pages.len()), 0_u64, true);
            let part_cap = caps.inline_part_limit(MediaKind::Image);
            for (idx, page) in pages.into_iter().enumerate() {
                let UserMediaSource::Bytes(png) = page.source else {
                    continue;
                };
                let b64 = (png.len() as u64).div_ceil(3).saturating_mul(4);
                if part_cap.is_some_and(|n| b64 > n) || req_cap.is_some_and(|n| used_b64 + b64 > n)
                {
                    break;
                }
                used_b64 += b64;
                cache_ok &= loader
                    .put_cache_bytes(&format!("{pfx}_p{}.png", idx + 1), &png)
                    .await
                    .is_ok();
                let label = format!("{}#page={}", s.label, idx + 1);
                let (w, h) = (page.width.unwrap_or(1), page.height.unwrap_or(1));
                out.push(ModelMedia::png(&label, png, w, h).map_err(|e| invalid(e.to_string()))?);
            }
            if cache_ok && !out.is_empty() {
                let _ = loader
                    .put_cache_bytes(
                        &format!("{pfx}.txt"),
                        format!("{}/{total}", out.len()).as_bytes(),
                    )
                    .await;
            }
            Ok(finish_adapted(item, out, total))
        })
    }
}
