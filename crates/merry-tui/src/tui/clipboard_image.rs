use super::input::DraftImage;
use super::media_paste::media_mime_for_path;
use image::{
    AnimationDecoder, DynamicImage, GenericImageView, ImageFormat, ImageReader, RgbaImage,
};
use merry::coding::RuntimeError;
use merry::events::{MAX_USER_IMAGE_DIMENSION, MAX_USER_IMAGE_PIXELS, MAX_USER_IMAGES};
use merry::media::{MediaKind, MimeType};
use std::{
    fs::File,
    io::{Cursor, Read},
    path::Path,
    sync::Arc,
};
use thiserror::Error;

pub(crate) const MAX_CLIPBOARD_IMAGE_SOURCE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardImage {
    mime_type: MimeType,
    bytes: Arc<[u8]>,
    width: u32,
    height: u32,
}

impl ClipboardImage {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn mime_type(&self) -> &MimeType {
        &self.mime_type
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn into_draft_image(
        self,
        filename: Option<String>,
    ) -> Result<DraftImage, RuntimeError> {
        DraftImage::from_encoded(
            self.mime_type,
            self.bytes,
            self.width,
            self.height,
            filename,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardRgba {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, Error)]
pub(crate) enum ClipboardImageError {
    #[error("clipboard unavailable: {0}")]
    ClipboardUnavailable(String),
    #[error("no usable image on clipboard: {0}")]
    NoImage(String),
    #[error("clipboard image source is invalid: {0}")]
    InvalidSource(String),
    #[error("clipboard image format is unsupported")]
    UnsupportedFormat,
    #[error("clipboard image decode failed: {0}")]
    Decode(String),
    #[error("clipboard image encode failed: {0}")]
    Encode(String),
    #[error("clipboard image exceeds limit: {0}")]
    Limit(&'static str),
}

pub(crate) fn read_clipboard_media() -> Result<Vec<DraftImage>, ClipboardImageError> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| ClipboardImageError::ClipboardUnavailable(error.to_string()))?;
    let files = clipboard.get().file_list().unwrap_or_default();
    read_clipboard_media_with_fallback(
        files.iter().map(std::path::PathBuf::as_path),
        || {
            let image = clipboard
                .get_image()
                .map_err(|error| ClipboardImageError::NoImage(error.to_string()))?;
            Ok(ClipboardRgba {
                width: image.width,
                height: image.height,
                bytes: image.bytes.into_owned(),
            })
        },
        read_platform_encoded_fallback,
    )
}

fn read_clipboard_media_with_fallback<'a, I, F, G>(
    paths: I,
    rgba_reader: F,
    encoded_fallback: G,
) -> Result<Vec<DraftImage>, ClipboardImageError>
where
    I: IntoIterator<Item = &'a Path>,
    F: FnOnce() -> Result<ClipboardRgba, ClipboardImageError>,
    G: FnOnce() -> Option<Result<ClipboardImage, ClipboardImageError>>,
{
    let (attachments, file_error) = collect_clipboard_media_files(paths);
    if !attachments.is_empty() {
        return Ok(attachments);
    }
    if let Some(error) = file_error {
        return Err(error);
    }
    read_clipboard_image_with_fallback(rgba_reader, encoded_fallback)?
        .into_draft_image(None)
        .map(|draft| vec![draft])
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))
}

fn collect_clipboard_media_files<'a, I>(paths: I) -> (Vec<DraftImage>, Option<ClipboardImageError>)
where
    I: IntoIterator<Item = &'a Path>,
{
    let mut attachments = Vec::new();
    let mut first_limit_error = None;
    for path in paths {
        if attachments.len() >= MAX_USER_IMAGES {
            break;
        }
        let mime = media_mime_for_path(path);
        if let Some(ref mime) = mime
            && (mime.as_str() == "application/pdf"
                || matches!(mime.media_kind(), MediaKind::Audio | MediaKind::Video))
        {
            if path.is_file()
                && let Ok(draft) = DraftImage::from_file(path)
            {
                attachments.push(draft);
            }
            continue;
        }
        if mime.is_some() || path.extension().is_none() {
            match normalize_image_file_to_draft(path) {
                Ok(draft) => attachments.push(draft),
                Err(error @ (ClipboardImageError::Limit(_) | ClipboardImageError::Encode(_))) => {
                    first_limit_error.get_or_insert(error);
                }
                Err(_) => {}
            }
        }
    }
    (attachments, first_limit_error)
}

fn normalize_image_file_to_draft(path: &Path) -> Result<DraftImage, ClipboardImageError> {
    let image = normalize_file_candidate(path)?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    image
        .into_draft_image(filename)
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))
}

fn read_clipboard_image_with_fallback<F, G>(
    rgba_reader: F,
    encoded_fallback: G,
) -> Result<ClipboardImage, ClipboardImageError>
where
    F: FnOnce() -> Result<ClipboardRgba, ClipboardImageError>,
    G: FnOnce() -> Option<Result<ClipboardImage, ClipboardImageError>>,
{
    let primary =
        rgba_reader().and_then(|rgba| normalize_rgba(rgba.width, rgba.height, &rgba.bytes));
    match primary {
        Ok(image) => Ok(image),
        Err(error @ (ClipboardImageError::Limit(_) | ClipboardImageError::Encode(_))) => Err(error),
        Err(primary_error) => match encoded_fallback() {
            Some(Ok(image)) => Ok(image),
            Some(Err(
                fallback_error @ (ClipboardImageError::Limit(_)
                | ClipboardImageError::Encode(_)
                | ClipboardImageError::Decode(_)
                | ClipboardImageError::UnsupportedFormat),
            )) => Err(fallback_error),
            Some(Err(_)) | None => Err(primary_error),
        },
    }
}

#[cfg(not(target_os = "macos"))]
fn read_platform_encoded_fallback() -> Option<Result<ClipboardImage, ClipboardImageError>> {
    None
}

/// Fallback macOS pasteboard image reader for non-TIFF pasteboard payloads.
///
/// `arboard` on macOS reads only `NSPasteboardTypeTIFF` and decodes it via
/// `image`'s TIFF decoder, which misses PNG/JPEG/GIF/WebP-only pasteboards and
/// some wide-gamut or compressed macOS TIFF variants. Using `/usr/bin/osascript`
/// with JXA lets AppKit read direct encoded image types or render any `NSImage`
/// pasteboard payload to PNG without temp files or `unsafe` FFI.
#[cfg(target_os = "macos")]
fn read_platform_encoded_fallback() -> Option<Result<ClipboardImage, ClipboardImageError>> {
    Some(read_macos_pasteboard_encoded_image())
}

#[cfg(target_os = "macos")]
const MACOS_PASTEBOARD_IMAGE_SCRIPT: &str = r#"
ObjC.import("AppKit");
ObjC.import("Foundation");
ObjC.import("stdlib");

function run() {
  var pb = $.NSPasteboard.generalPasteboard;
  if (!pb || pb.isNil()) {
    $.exit(2);
  }
  var maxBytes = 20971520;
  var directTypes = [
    $.NSPasteboardTypePNG,
    $("public.jpeg"),
    $("com.compuserve.gif"),
    $("org.webmproject.webp"),
  ];
  var data = null;
  for (var i = 0; i < directTypes.length; i++) {
    var candidate = pb.dataForType(directTypes[i]);
    if (candidate && !candidate.isNil() && candidate.length > 0) {
      data = candidate;
      break;
    }
  }
  if (!data) {
    var image = $.NSImage.alloc.initWithPasteboard(pb);
    if (image && !image.isNil()) {
      var tiff = image.TIFFRepresentation;
      if (tiff && !tiff.isNil() && tiff.length > 0) {
        var rep = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (rep && !rep.isNil()) {
          data = rep.representationUsingTypeProperties(
            $.NSBitmapImageFileTypePNG,
            $({}),
          );
        }
      }
    }
  }
  if (!data || data.isNil() || data.length === 0) {
    $.exit(3);
  }
  if (data.length > maxBytes) {
    $.exit(4);
  }
  $.NSFileHandle.fileHandleWithStandardOutput.writeData(data);
  $.exit(0);
}
"#;

#[cfg(target_os = "macos")]
fn read_macos_pasteboard_encoded_image() -> Result<ClipboardImage, ClipboardImageError> {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    const TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_STDERR_BYTES: u64 = 4096;

    let mut child = Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", MACOS_PASTEBOARD_IMAGE_SCRIPT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| ClipboardImageError::ClipboardUnavailable(error.to_string()))?;

    let stdout = child.stdout.take().ok_or_else(|| {
        ClipboardImageError::ClipboardUnavailable("osascript stdout pipe unavailable".to_owned())
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        ClipboardImageError::ClipboardUnavailable("osascript stderr pipe unavailable".to_owned())
    })?;

    let stdout_handle = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let limit =
            u64::try_from(MAX_CLIPBOARD_IMAGE_SOURCE_BYTES + 1).expect("source limit fits u64");
        stdout.take(limit).read_to_end(&mut bytes)?;
        Ok::<Vec<u8>, std::io::Error>(bytes)
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.take(MAX_STDERR_BYTES).read_to_end(&mut bytes)?;
        Ok::<Vec<u8>, std::io::Error>(bytes)
    });

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(ClipboardImageError::ClipboardUnavailable(
                        "macOS clipboard image read timed out".to_owned(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(ClipboardImageError::ClipboardUnavailable(error.to_string()));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| {
            ClipboardImageError::ClipboardUnavailable("stdout reader panicked".to_owned())
        })?
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))?;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| {
            ClipboardImageError::ClipboardUnavailable("stderr reader panicked".to_owned())
        })?
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))?;

    let status = status?;
    match status.code() {
        Some(0) => {
            if stdout_bytes.len() > MAX_CLIPBOARD_IMAGE_SOURCE_BYTES {
                return Err(ClipboardImageError::Limit(
                    "encoded source must be at most 20 MiB",
                ));
            }
            if stdout_bytes.is_empty() {
                return Err(ClipboardImageError::NoImage(
                    "clipboard does not contain an image".to_owned(),
                ));
            }
            normalize_encoded_image(&stdout_bytes)
        }
        Some(2) => Err(ClipboardImageError::ClipboardUnavailable(
            "macOS general pasteboard is unavailable".to_owned(),
        )),
        Some(3) => Err(ClipboardImageError::NoImage(
            "clipboard does not contain an image".to_owned(),
        )),
        Some(4) => Err(ClipboardImageError::Limit(
            "encoded source must be at most 20 MiB",
        )),
        _ => {
            let detail = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
            Err(ClipboardImageError::NoImage(if detail.is_empty() {
                "macOS pasteboard image read failed".to_owned()
            } else {
                detail
            }))
        }
    }
}

fn normalize_file_candidate(path: &Path) -> Result<ClipboardImage, ClipboardImageError> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))?;
    if !metadata.is_file() {
        return Err(ClipboardImageError::InvalidSource(
            "clipboard path is not a regular file".to_owned(),
        ));
    }
    if metadata.len()
        > u64::try_from(MAX_CLIPBOARD_IMAGE_SOURCE_BYTES).expect("source limit fits u64")
    {
        return Err(ClipboardImageError::Limit(
            "source file must be at most 20 MiB",
        ));
    }

    let file =
        File::open(path).map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))?;
    let mut bytes = Vec::with_capacity(
        usize::try_from(metadata.len()).unwrap_or(MAX_CLIPBOARD_IMAGE_SOURCE_BYTES),
    );
    file.take(u64::try_from(MAX_CLIPBOARD_IMAGE_SOURCE_BYTES + 1).expect("bounded read fits u64"))
        .read_to_end(&mut bytes)
        .map_err(|error| ClipboardImageError::InvalidSource(error.to_string()))?;
    if bytes.len() > MAX_CLIPBOARD_IMAGE_SOURCE_BYTES {
        return Err(ClipboardImageError::Limit(
            "source file must be at most 20 MiB",
        ));
    }
    normalize_encoded_image(&bytes)
}

const MAX_CLIPBOARD_EMBEDDED_DIMENSION: u32 = 2_000;
const MAX_CLIPBOARD_EMBEDDED_PIXELS: u64 = 2_073_600;
const MAX_CLIPBOARD_EMBEDDED_BYTES: usize = 3 * 1024 * 1024;
const MIN_CLIPBOARD_IMAGE_DIMENSION: u32 = 128;

fn fits_embedded(w: u32, h: u32, len: usize) -> bool {
    w <= MAX_CLIPBOARD_EMBEDDED_DIMENSION
        && h <= MAX_CLIPBOARD_EMBEDDED_DIMENSION
        && u64::from(w) * u64::from(h) <= MAX_CLIPBOARD_EMBEDDED_PIXELS
        && len <= MAX_CLIPBOARD_EMBEDDED_BYTES
}

fn normalize_encoded_image(bytes: &[u8]) -> Result<ClipboardImage, ClipboardImageError> {
    if bytes.len() > MAX_CLIPBOARD_IMAGE_SOURCE_BYTES {
        return Err(ClipboardImageError::Limit(
            "encoded source must be at most 20 MiB",
        ));
    }
    let format = image::guess_format(bytes)
        .map_err(|error| ClipboardImageError::Decode(error.to_string()))?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        _ => return Err(ClipboardImageError::UnsupportedFormat),
    };
    let dimensions = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|error| ClipboardImageError::Decode(error.to_string()))?;
    validate_dimensions(dimensions.0, dimensions.1)?;
    let within_embedded = fits_embedded(dimensions.0, dimensions.1, bytes.len());
    if format == ImageFormat::Gif {
        let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
            .map_err(|error| ClipboardImageError::Decode(error.to_string()))?;
        let mut frames = decoder.into_frames();
        let first = frames
            .next()
            .transpose()
            .map_err(|error| ClipboardImageError::Decode(error.to_string()))?
            .ok_or_else(|| ClipboardImageError::Decode("GIF contains no frames".to_owned()))?;
        if frames.next().is_some() || !within_embedded {
            return normalize_dynamic_image(DynamicImage::ImageRgba8(first.into_buffer()));
        }
    }
    if within_embedded {
        return Ok(ClipboardImage {
            mime_type: MimeType::new(mime).expect("static mime"),
            bytes: Arc::from(bytes),
            width: dimensions.0,
            height: dimensions.1,
        });
    }
    let image = image::load_from_memory_with_format(bytes, format)
        .map_err(|error| ClipboardImageError::Decode(error.to_string()))?;
    normalize_dynamic_image(image)
}

fn normalize_rgba(
    width: usize,
    height: usize,
    bytes: &[u8],
) -> Result<ClipboardImage, ClipboardImageError> {
    let width = u32::try_from(width)
        .map_err(|_| ClipboardImageError::Limit("image width exceeds supported integer range"))?;
    let height = u32::try_from(height)
        .map_err(|_| ClipboardImageError::Limit("image height exceeds supported integer range"))?;
    validate_dimensions(width, height)?;
    let expected_bytes = usize::try_from(
        u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(ClipboardImageError::Limit("RGBA byte count overflowed"))?,
    )
    .map_err(|_| ClipboardImageError::Limit("RGBA byte count exceeds platform limits"))?;
    if bytes.len() != expected_bytes {
        return Err(ClipboardImageError::InvalidSource(
            "RGBA buffer length does not match width and height".to_owned(),
        ));
    }
    let rgba = RgbaImage::from_raw(width, height, bytes.to_vec()).ok_or_else(|| {
        ClipboardImageError::InvalidSource("RGBA buffer layout is invalid".to_owned())
    })?;
    normalize_dynamic_image(DynamicImage::ImageRgba8(rgba))
}

fn encode_jpeg_q85(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let owned;
    let rgb = if let Some(rgb) = image.as_rgb8() {
        rgb
    } else {
        owned = if image.color().has_alpha() {
            let rgba = image.to_rgba8();
            image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [r, g, b, a] = rgba.get_pixel(x, y).0;
                let (a, inv) = (u32::from(a), 255 - u32::from(a));
                let mix = |c: u8| ((u32::from(c) * a + 255 * inv + 127) / 255) as u8;
                image::Rgb([mix(r), mix(g), mix(b)])
            })
        } else {
            image.to_rgb8()
        };
        &owned
    };
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85).encode_image(rgb)?;
    Ok(buf)
}

fn normalize_dynamic_image(image: DynamicImage) -> Result<ClipboardImage, ClipboardImageError> {
    let (orig_w, orig_h) = image.dimensions();
    validate_dimensions(orig_w, orig_h)?;
    let orig_max = orig_w.max(orig_h);
    let mut max_side = MAX_CLIPBOARD_EMBEDDED_DIMENSION.min(orig_max);
    let orig_px = u64::from(orig_w) * u64::from(orig_h);
    if orig_px > MAX_CLIPBOARD_EMBEDDED_PIXELS {
        let scale = (MAX_CLIPBOARD_EMBEDDED_PIXELS as f64 / orig_px as f64).sqrt();
        max_side = max_side.min(((f64::from(orig_max) * scale).floor() as u32).max(1));
    }
    loop {
        let resized;
        let cur = if max_side < orig_max {
            resized = image.resize(max_side, max_side, image::imageops::FilterType::Lanczos3);
            &resized
        } else {
            &image
        };
        let (width, height) = cur.dimensions();
        let mut buf = Cursor::new(Vec::new());
        cur.write_to(&mut buf, ImageFormat::Png)
            .map_err(|error| ClipboardImageError::Encode(error.to_string()))?;
        let png = buf.into_inner();
        if fits_embedded(width, height, png.len()) {
            return Ok(ClipboardImage {
                mime_type: MimeType::new("image/png")
                    .map_err(|error| ClipboardImageError::Encode(error.to_string()))?,
                bytes: png.into(),
                width,
                height,
            });
        }
        if png.len() > MAX_CLIPBOARD_EMBEDDED_BYTES && fits_embedded(width, height, 0) {
            let jpeg = encode_jpeg_q85(cur)
                .map_err(|error| ClipboardImageError::Encode(error.to_string()))?;
            if fits_embedded(width, height, jpeg.len()) {
                return Ok(ClipboardImage {
                    mime_type: MimeType::new("image/jpeg")
                        .map_err(|error| ClipboardImageError::Encode(error.to_string()))?,
                    bytes: jpeg.into(),
                    width,
                    height,
                });
            }
        }
        if max_side <= MIN_CLIPBOARD_IMAGE_DIMENSION {
            validate_encoded_png_size(png.len())?;
        }
        max_side = (max_side * 3 / 4).max(MIN_CLIPBOARD_IMAGE_DIMENSION);
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), ClipboardImageError> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(ClipboardImageError::Limit("image pixel count overflowed"))?;
    if width == 0 || height == 0 {
        Err(ClipboardImageError::Limit(
            "image dimensions must be greater than zero",
        ))
    } else if width > MAX_USER_IMAGE_DIMENSION || height > MAX_USER_IMAGE_DIMENSION {
        Err(ClipboardImageError::Limit(
            "image dimensions must not exceed 8000 pixels",
        ))
    } else if pixels > MAX_USER_IMAGE_PIXELS {
        Err(ClipboardImageError::Limit(
            "image must not exceed 32 million pixels",
        ))
    } else {
        Ok(())
    }
}

fn validate_encoded_png_size(size: usize) -> Result<(), ClipboardImageError> {
    (size <= MAX_CLIPBOARD_EMBEDDED_BYTES)
        .then_some(())
        .ok_or(ClipboardImageError::Limit(
            "normalized PNG must be at most 3 MiB",
        ))
}

#[cfg(test)]
mod tests {
    use super::{
        ClipboardRgba, MAX_CLIPBOARD_IMAGE_SOURCE_BYTES, normalize_encoded_image,
        normalize_file_candidate, normalize_rgba, read_clipboard_media_with_fallback,
        validate_dimensions, validate_encoded_png_size,
    };
    use image::{Delay, DynamicImage, Frame, GenericImageView, ImageFormat, Rgba, RgbaImage};
    use std::{
        io::Cursor,
        sync::atomic::{AtomicBool, Ordering},
    };

    fn encoded_fixture(format: ImageFormat, color: Rgba<u8>) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 3, color));
        let mut bytes = Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, format)
            .expect("fixture should encode");
        bytes.into_inner()
    }

    fn animated_gif_fixture() -> Vec<u8> {
        let first = RgbaImage::from_pixel(2, 2, Rgba([255, 0, 0, 255]));
        let second = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 255, 255]));
        let mut bytes = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut bytes)
            .encode_frames([
                Frame::from_parts(first, 0, 0, Delay::from_numer_denom_ms(1, 1)),
                Frame::from_parts(second, 0, 0, Delay::from_numer_denom_ms(1, 1)),
            ])
            .expect("animated GIF fixture should encode");
        bytes
    }

    #[test]
    fn preserves_native_png_jpeg_static_gif_and_webp_without_reencoding() {
        for (format, expected_mime) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Gif, "image/gif"),
            (ImageFormat::WebP, "image/webp"),
        ] {
            let raw = encoded_fixture(format, Rgba([10, 20, 30, 255]));
            let normalized =
                normalize_encoded_image(&raw).expect("supported fixture should normalize");

            assert_eq!((normalized.width(), normalized.height()), (2, 3));
            assert_eq!(normalized.mime_type().as_str(), expected_mime);
            assert_eq!(normalized.bytes(), raw.as_slice());
            assert_eq!(
                image::load_from_memory(normalized.bytes())
                    .expect("preserved image should decode")
                    .dimensions(),
                (2, 3)
            );
        }
    }

    #[test]
    fn animated_gif_normalization_uses_the_first_frame() {
        let normalized =
            normalize_encoded_image(&animated_gif_fixture()).expect("GIF should normalize");
        assert_eq!(normalized.mime_type().as_str(), "image/png");
        let decoded = image::load_from_memory(normalized.bytes())
            .expect("normalized PNG should decode")
            .to_rgba8();

        assert_eq!(decoded.get_pixel(0, 0), &Rgba([255, 0, 0, 255]));
    }

    #[test]
    fn raw_rgba_normalization_validates_layout_and_preserves_pixels() {
        let rgba = [255, 0, 0, 255, 0, 255, 0, 128];
        let normalized = normalize_rgba(2, 1, &rgba).expect("valid RGBA should normalize");
        let decoded = image::load_from_memory(normalized.bytes())
            .expect("normalized PNG should decode")
            .to_rgba8();

        assert_eq!(decoded.as_raw(), &rgba);
        assert!(normalize_rgba(2, 1, &rgba[..7]).is_err());

        // Oversized 3000x1500 RGBA downscales within 2000px / 2.07 Mpx / 3 MiB PNG cap.
        let large = normalize_rgba(3_000, 1_500, &vec![42u8; 3_000 * 1_500 * 4])
            .expect("large RGBA downscales");
        assert!(large.width() <= 2_000 && large.height() <= 2_000);
        assert!(u64::from(large.width()) * u64::from(large.height()) <= 2_073_600);
        assert!(large.bytes().len() <= 3 * 1024 * 1024);

        // Noisy 1400x1000 RGBA (>3 MiB as PNG) falls back to JPEG Q=85 without crushing dims.
        let (w, h) = (1_400_usize, 1_000_usize);
        let mut noisy = vec![0u8; w * h * 4];
        let mut s = 0x9e37_79b9_7f4a_7c15_u64;
        for chunk in noisy.as_chunks_mut::<4>().0 {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            chunk[0] = (s >> 16) as u8;
            chunk[1] = (s >> 24) as u8;
            chunk[2] = (s >> 32) as u8;
            chunk[3] = 255;
        }
        let jpeg = normalize_rgba(w, h, &noisy).expect("noisy RGBA encodes via JPEG fallback");
        assert_eq!(jpeg.mime_type().as_str(), "image/jpeg");
        assert_eq!((jpeg.width(), jpeg.height()), (1_400, 1_000));
        assert!(jpeg.bytes().len() <= 3 * 1024 * 1024);
        assert_eq!(
            image::load_from_memory(jpeg.bytes())
                .expect("JPEG fallback should decode")
                .dimensions(),
            (1_400, 1_000)
        );
    }

    #[test]
    fn file_candidates_are_preferred_and_invalid_files_fall_back_to_rgba() {
        let temp = tempfile::tempdir().expect("tempdir");
        let valid_path = temp.path().join("clipboard.webp");
        std::fs::write(
            &valid_path,
            encoded_fixture(ImageFormat::WebP, Rgba([1, 2, 3, 255])),
        )
        .expect("valid fixture should write");
        let fallback_called = AtomicBool::new(false);
        let normalized = read_clipboard_media_with_fallback(
            [valid_path.as_path()],
            || {
                fallback_called.store(true, Ordering::SeqCst);
                Err(super::ClipboardImageError::NoImage(
                    "fallback must not run".to_owned(),
                ))
            },
            || None,
        )
        .expect("valid file candidate should win");
        assert_eq!(normalized.len(), 1);
        let media = normalized[0].to_labeled_media("[Image #1]");
        assert_eq!((media.width, media.height), (Some(2), Some(3)));
        assert!(!fallback_called.load(Ordering::SeqCst));

        let invalid_path = temp.path().join("not-an-image.bin");
        std::fs::write(&invalid_path, b"not an image").expect("invalid fixture should write");
        let normalized = read_clipboard_media_with_fallback(
            [invalid_path.as_path()],
            || {
                Ok(ClipboardRgba {
                    width: 1,
                    height: 1,
                    bytes: vec![9, 8, 7, 255],
                })
            },
            || None,
        )
        .expect("RGBA should be used after invalid file");
        assert_eq!(normalized.len(), 1);
        let media = normalized[0].to_labeled_media("[Image #1]");
        assert_eq!((media.width, media.height), (Some(1), Some(1)));
    }

    #[test]
    fn source_encoded_and_dimension_limits_reject_before_unbounded_work() {
        let temp = tempfile::tempdir().expect("tempdir");
        let oversized = temp.path().join("oversized.png");
        let file = std::fs::File::create(&oversized).expect("fixture should create");
        file.set_len(u64::try_from(MAX_CLIPBOARD_IMAGE_SOURCE_BYTES + 1).expect("limit fits u64"))
            .expect("sparse fixture should resize");

        assert!(normalize_file_candidate(&oversized).is_err());
        assert!(validate_dimensions(8_001, 1).is_err());
        assert!(validate_dimensions(8_000, 4_001).is_err());
        assert!(validate_encoded_png_size(10 * 1024 * 1024 + 1).is_err());

        // Oversized image in file_list() fails fast with Limit without invoking RGBA or JXA fallback.
        let fallback_called = AtomicBool::new(false);
        let err = read_clipboard_media_with_fallback(
            [oversized.as_path()],
            || {
                fallback_called.store(true, Ordering::SeqCst);
                Err(super::ClipboardImageError::NoImage("unused".to_owned()))
            },
            || {
                fallback_called.store(true, Ordering::SeqCst);
                None
            },
        )
        .expect_err("oversized file_list image must fail with Limit");
        assert!(matches!(err, super::ClipboardImageError::Limit(_)));
        assert!(!fallback_called.load(Ordering::SeqCst));
    }

    #[test]
    fn encoded_fallback_recovers_when_rgba_read_misses_clipboard_image() {
        let fallback_image =
            normalize_encoded_image(&encoded_fixture(ImageFormat::Png, Rgba([4, 5, 6, 255])))
                .expect("png fixture");
        let expected = fallback_image
            .clone()
            .into_draft_image(None)
            .expect("draft image");
        let recovered = read_clipboard_media_with_fallback(
            std::iter::empty::<&std::path::Path>(),
            || {
                Err(super::ClipboardImageError::NoImage(
                    "no TIFF payload".to_owned(),
                ))
            },
            || Some(Ok(fallback_image)),
        )
        .expect("encoded fallback should recover PNG-only pasteboard");
        assert_eq!(recovered, vec![expected]);

        let fallback_called = AtomicBool::new(false);
        let limit_error = read_clipboard_media_with_fallback(
            std::iter::empty::<&std::path::Path>(),
            || Err(super::ClipboardImageError::Limit("too big")),
            || {
                fallback_called.store(true, Ordering::SeqCst);
                None
            },
        )
        .expect_err("limit errors must not invoke fallback");
        assert!(matches!(limit_error, super::ClipboardImageError::Limit(_)));
        assert!(!fallback_called.load(Ordering::SeqCst));
    }

    #[test]
    fn file_list_attaches_pdf_audio_video_and_mixed_media_and_falls_back_on_non_media() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pdf_path = temp.path().join("brief.pdf");
        let mp3_path = temp.path().join("voice.mp3");
        let mp4_path = temp.path().join("clip.mp4");
        let png_path = temp.path().join("shot.png");
        let txt_path = temp.path().join("notes.txt");
        std::fs::write(&pdf_path, b"%PDF-1.4\n").expect("write pdf");
        std::fs::write(&mp3_path, b"ID3\x04\0\0\0\0\0\0").expect("write mp3");
        std::fs::write(&mp4_path, b"\0\0\0\x18ftypmp42").expect("write mp4");
        std::fs::write(
            &png_path,
            encoded_fixture(ImageFormat::Png, Rgba([7, 8, 9, 255])),
        )
        .expect("write png");
        std::fs::write(&txt_path, b"plain text").expect("write txt");

        let fallback_called = AtomicBool::new(false);
        let mixed = super::read_clipboard_media_with_fallback(
            [
                txt_path.as_path(),
                pdf_path.as_path(),
                mp3_path.as_path(),
                mp4_path.as_path(),
                png_path.as_path(),
            ],
            || {
                fallback_called.store(true, Ordering::SeqCst);
                Err(super::ClipboardImageError::NoImage(
                    "rgba fallback must not run".to_owned(),
                ))
            },
            || None,
        )
        .expect("mixed media file_list should attach all supported media files");
        let placeholders: Vec<String> = mixed.iter().map(|d| d.file_placeholder()).collect();
        assert_eq!(
            placeholders,
            vec![
                "[PDF: brief.pdf]",
                "[Audio: voice.mp3]",
                "[Video: clip.mp4]",
                "[Image: shot.png]",
            ]
        );
        assert!(!mixed[0].is_image() && !mixed[1].is_image() && !mixed[2].is_image());
        assert!(mixed[3].is_image());
        // PDF/Audio/Video remain lazy FilePath attachments; image goes through normalizer.
        assert!(
            mixed[0]
                .to_labeled_media("[PDF: brief.pdf]")
                .inline_bytes()
                .is_none()
        );
        assert!(
            mixed[1]
                .to_labeled_media("[Audio: voice.mp3]")
                .inline_bytes()
                .is_none()
        );
        assert!(
            mixed[2]
                .to_labeled_media("[Video: clip.mp4]")
                .inline_bytes()
                .is_none()
        );
        assert!(
            mixed[3]
                .to_labeled_media("[Image #1]")
                .inline_bytes()
                .is_some()
        );
        assert!(!fallback_called.load(Ordering::SeqCst));

        // Non-media file_list falls back cleanly to RGBA clipboard image.
        let fallback_rgba = super::read_clipboard_media_with_fallback(
            [txt_path.as_path()],
            || {
                Ok(ClipboardRgba {
                    width: 1,
                    height: 1,
                    bytes: vec![1, 2, 3, 255],
                })
            },
            || None,
        )
        .expect("non-media file_list should fall back to RGBA");
        assert_eq!(fallback_rgba.len(), 1);
        assert!(fallback_rgba[0].is_image());

        // Caps batch at MAX_USER_IMAGES to avoid unbounded IO.
        let many: Vec<_> = (0..merry::events::MAX_USER_IMAGES + 5)
            .map(|_| pdf_path.as_path())
            .collect();
        let capped = super::read_clipboard_media_with_fallback(
            many,
            || Err(super::ClipboardImageError::NoImage("unused".to_owned())),
            || None,
        )
        .expect("capped batch should succeed");
        assert_eq!(capped.len(), merry::events::MAX_USER_IMAGES);
    }
}
