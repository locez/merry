//! Pre-delivery raster image normalization (with disk cache) and on-demand
//! PDF-to-PNG rasterization for coding runtimes.

use merry_core::{MediaKind, MimeType, media::probe_image_dimensions};
use merry_llm::{MediaCapabilities, ModelMedia, ModelMediaSource, sha256_hex};
use merry_runtime::{
    AdaptedMedia, DefaultMediaProcessor, MediaBytesLoader, MediaProcessor, MediaStoreFuture,
    RuntimeError, StoredMediaRef,
};
use merry_tools::normalize_image_for_delivery;
use tokio_util::sync::CancellationToken;

/// Adapts images (inline or oversized Files API normalization + disk cache) and
/// PDF attachments (rasterized PNG pages when the `pdf` feature is enabled).
#[derive(Debug, Default)]
pub struct PdfRasterizingMediaProcessor;

struct ImageBudget {
    mode: &'static str,
    max_side: u32,
    max_pixels: u64,
    max_bytes: usize,
}

fn image_budget(caps: &MediaCapabilities) -> ImageBudget {
    if caps.supports_files_api {
        return ImageBudget {
            mode: "files",
            max_side: 4_096,
            max_pixels: 16_777_216,
            max_bytes: 15 * 1024 * 1024,
        };
    }
    let to_raw = |b64: u64| usize::try_from((b64 / 4).saturating_mul(3)).unwrap_or(usize::MAX);
    let max_bytes = [
        Some(3_500_000),
        caps.inline_part_limit(MediaKind::Image).map(to_raw),
        caps.max_inline_request_bytes.map(to_raw),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(3_500_000);
    ImageBudget {
        mode: "inline",
        max_side: 2_000,
        max_pixels: 4_000_000,
        max_bytes,
    }
}

fn build_normalized_media(
    item: &StoredMediaRef,
    mime: MimeType,
    bytes: Vec<u8>,
    (w, h): (u32, u32),
) -> Result<ModelMedia, merry_llm::ModelError> {
    let mut s = item.summary.clone();
    (s.kind, s.mime_type, s.byte_len, s.sha256) = (
        mime.media_kind(),
        mime,
        bytes.len() as u64,
        sha256_hex(&bytes),
    );
    (s.width, s.height) = (Some(w), Some(h));
    ModelMedia::from_summary(
        &s,
        ModelMediaSource::InlineBytes {
            bytes: bytes.into(),
        },
    )
}

fn is_complete_cached_image(mime: &str, b: &[u8]) -> bool {
    match mime {
        "image/jpeg" => b.len() >= 4 && b.starts_with(&[0xff, 0xd8]) && b.ends_with(&[0xff, 0xd9]),
        "image/gif" => {
            b.len() >= 14
                && (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a"))
                && b.ends_with(&[0x3b])
        }
        "image/png" => {
            if !b.starts_with(b"\x89PNG\r\n\x1a\n") {
                return false;
            }
            let mut i = 8;
            while let Some(hdr) = b.get(i..i + 8) {
                let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                let Some(next) = (i + 12).checked_add(len) else {
                    return false;
                };
                if next > b.len() {
                    return false;
                }
                if &hdr[4..8] == b"IEND" {
                    return len == 0 && next == b.len();
                }
                i = next;
            }
            false
        }
        _ => false,
    }
}

async fn load_cached_image(
    item: &StoredMediaRef,
    loader: &dyn MediaBytesLoader,
    pfx: &str,
    b: &ImageBudget,
) -> Option<ModelMedia> {
    for (ext, mime_str) in [
        ("jpg", "image/jpeg"),
        ("png", "image/png"),
        ("gif", "image/gif"),
    ] {
        let Ok(Some(bytes)) = loader.get_cache_bytes(&format!("{pfx}.{ext}")).await else {
            continue;
        };
        if !is_complete_cached_image(mime_str, &bytes) {
            continue;
        }
        let mime = MimeType::new(mime_str).ok()?;
        let Some((w, h)) = probe_image_dimensions(&mime, &bytes) else {
            continue;
        };
        if bytes.len() <= b.max_bytes
            && w <= b.max_side
            && h <= b.max_side
            && u64::from(w) * u64::from(h) <= b.max_pixels
            && let Ok(media) = build_normalized_media(item, mime, bytes, (w, h))
        {
            return Some(media);
        }
    }
    None
}

async fn adapt_image(
    item: &StoredMediaRef,
    loader: &dyn MediaBytesLoader,
    caps: &MediaCapabilities,
    cancel: CancellationToken,
) -> Result<AdaptedMedia, RuntimeError> {
    let (s, b) = (&item.summary, image_budget(caps));
    let fits = s.mime_type.as_str() != "image/gif"
        && s.byte_len <= b.max_bytes as u64
        && s.width.zip(s.height).is_some_and(|(w, h)| {
            w <= b.max_side && h <= b.max_side && u64::from(w) * u64::from(h) <= b.max_pixels
        });
    if fits {
        return DefaultMediaProcessor
            .adapt_for_model(item, loader, caps, cancel)
            .await;
    }
    let invalid = |reason: String| RuntimeError::InvalidUserImageInput { reason };
    if cancel.is_cancelled() {
        return Err(invalid("image normalization cancelled".into()));
    }
    let pfx = format!(
        "cache/images/{}_{}_{}_{}",
        s.sha256, b.mode, b.max_side, b.max_bytes
    );
    if let Some(cached) = load_cached_image(item, loader, &pfx, &b).await {
        return Ok(AdaptedMedia::Deliver(vec![cached]));
    }
    let (raw, cancel_bg) = (loader.load_bytes(item).await?.to_vec(), cancel.clone());
    let (max_bytes, max_side, max_pixels) = (b.max_bytes, b.max_side, b.max_pixels);
    let res = tokio::task::spawn_blocking(move || {
        normalize_image_for_delivery(raw, max_bytes, max_side, max_pixels, &|| {
            cancel_bg.is_cancelled()
        })
    })
    .await
    .map_err(|e| invalid(e.to_string()))?;
    let normalized = match res {
        Ok(n) => n,
        Err(_) if cancel.is_cancelled() => {
            return Err(invalid("image normalization cancelled".into()));
        }
        Err(_) => {
            return DefaultMediaProcessor
                .adapt_for_model(item, loader, caps, cancel)
                .await;
        }
    };
    if let Some(ext) = match normalized.mime_type.as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        _ => None,
    } {
        let _ = loader
            .put_cache_bytes(&format!("{pfx}.{ext}"), &normalized.bytes)
            .await;
    }
    let media = build_normalized_media(
        item,
        normalized.mime_type,
        normalized.bytes,
        (normalized.width, normalized.height),
    )
    .map_err(|e| invalid(e.to_string()))?;
    Ok(AdaptedMedia::Deliver(vec![media]))
}

#[cfg(feature = "pdf")]
mod pdf {
    use super::*;
    use merry_runtime::UserMediaSource;
    use merry_tools::render_pdf_bytes_to_png_pages;

    const MAX_PAGES: usize = 20;
    const DEFAULT_PAGE_PNG_BYTES: usize = 1024 * 1024;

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

    pub(super) async fn adapt_pdf(
        item: &StoredMediaRef,
        loader: &dyn MediaBytesLoader,
        caps: &MediaCapabilities,
        cancel: CancellationToken,
    ) -> Result<AdaptedMedia, RuntimeError> {
        let s = &item.summary;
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
        let (mut out, mut used_b64, mut cache_ok) = (Vec::with_capacity(pages.len()), 0_u64, true);
        let part_cap = caps.inline_part_limit(MediaKind::Image);
        for (idx, page) in pages.into_iter().enumerate() {
            let UserMediaSource::Bytes(png) = page.source else {
                continue;
            };
            let b64 = (png.len() as u64).div_ceil(3).saturating_mul(4);
            if part_cap.is_some_and(|n| b64 > n) || req_cap.is_some_and(|n| used_b64 + b64 > n) {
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
    }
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
            let is_native_image = s.kind == MediaKind::Image
                && item.remote_url.is_none()
                && (caps.input_modalities.supports_mime_type(&s.mime_type)
                    || caps.input_modalities.is_empty());
            if is_native_image {
                return adapt_image(item, loader, caps, cancel).await;
            }
            #[cfg(feature = "pdf")]
            if s.mime_type.as_str() == "application/pdf"
                && item.remote_url.is_none()
                && !caps.input_modalities.pdf
                && caps.input_modalities.image
            {
                return pdf::adapt_pdf(item, loader, caps, cancel).await;
            }
            DefaultMediaProcessor
                .adapt_for_model(item, loader, caps, cancel)
                .await
        })
    }
}
