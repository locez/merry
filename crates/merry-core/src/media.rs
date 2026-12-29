//! Provider-neutral media kinds, MIME types, summaries, and pure-Rust validators.

use crate::{ArtifactId, CoreError};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};
use std::fmt;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MIME_TABLE: &str = "png=image/png jpg=image/jpeg gif=image/gif webp=image/webp \
    bmp=image/bmp svg=image/svg+xml mp3=audio/mpeg wav=audio/wav wav=audio/x-wav \
    ogg=audio/ogg flac=audio/flac m4a=audio/mp4 m4a=audio/m4a aac=audio/aac weba=audio/webm \
    mp4=video/mp4 webm=video/webm mov=video/quicktime mkv=video/x-matroska \
    pdf=application/pdf txt=text/plain md=text/markdown csv=text/csv json=application/json";

const fn bad(reason: &'static str) -> CoreError {
    CoreError::InvalidMedia { reason }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
    Binary,
}

impl MediaKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Document => "document",
            Self::Binary => "binary",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct MimeType(String);

impl MimeType {
    pub fn new(v: &str) -> Result<Self, CoreError> {
        let ok = |x: &str| {
            !x.is_empty()
                && x.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        };
        let Some((t, s)) = v.split_once('/') else {
            return Err(bad("invalid mime type"));
        };
        if v.len() <= 128 && v.trim() == v && ok(t) && ok(s) {
            return Ok(Self(v.to_ascii_lowercase()));
        }
        Err(bad("invalid mime type"))
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
    #[must_use]
    pub fn media_kind(&self) -> MediaKind {
        match self.0.split_once('/') {
            Some(("image", _)) => MediaKind::Image,
            Some(("audio", _)) => MediaKind::Audio,
            Some(("video", _)) => MediaKind::Video,
            Some(("text", _) | ("application", "pdf" | "json" | "xml")) => MediaKind::Document,
            _ => MediaKind::Binary,
        }
    }
    #[must_use]
    pub fn file_extension(&self) -> &'static str {
        let mut it = MIME_TABLE.split(' ').filter_map(|p| p.split_once('='));
        it.find(|(_, m)| *m == self.0).map_or("bin", |(e, _)| e)
    }
    #[must_use]
    pub fn from_extension(ext: &str) -> Option<Self> {
        let low = ext.trim_start_matches('.').to_ascii_lowercase();
        let k = if low == "jpeg" { "jpg" } else { &low };
        let mut it = MIME_TABLE.split(' ').filter_map(|p| p.split_once('='));
        it.find(|(e, _)| *e == k).map(|(_, m)| Self(m.into()))
    }
}

impl fmt::Display for MimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for MimeType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::new(&String::deserialize(d)?).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<ArtifactId>,
    pub kind: MediaKind,
    pub mime_type: MimeType,
    pub label: String,
    pub byte_len: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_count: Option<u32>,
}

#[must_use]
pub fn is_valid_sha256(v: &str) -> bool {
    v.len() == 64 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn validate_media_magic_bytes(mime: &MimeType, b: &[u8]) -> Result<(), CoreError> {
    if b.is_empty() {
        return Err(bad("empty media payload"));
    }
    let riff = |t: &[u8]| b.get(..4) == Some(b"RIFF") && b.get(8..12) == Some(t);
    let mp3 = b.starts_with(b"ID3") || (b.len() >= 2 && b[0] == 0xff && b[1] & 0xe0 == 0xe0);
    let ok = match mime.as_str() {
        "image/png" => b.starts_with(PNG_SIG),
        "image/jpeg" => b.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a"),
        "image/webp" => riff(b"WEBP"),
        "application/pdf" => b.starts_with(b"%PDF-"),
        "audio/wav" | "audio/x-wav" => riff(b"WAVE"),
        "audio/ogg" => b.starts_with(b"OggS"),
        "audio/flac" => b.starts_with(b"fLaC"),
        "audio/mpeg" => mp3,
        "video/mp4" | "audio/mp4" | "audio/m4a" | "video/quicktime" => b.get(4..8) == Some(b"ftyp"),
        "video/webm" | "audio/webm" | "video/x-matroska" => {
            b.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        }
        _ => true,
    };
    ok.then_some(()).ok_or(bad("media magic bytes mismatch"))
}

pub fn validate_remote_http_url(url: &str) -> Result<(), CoreError> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let auth = rest
        .and_then(|r| r.split(['/', '?', '#']).next())
        .unwrap_or("");
    let bad_c = url.chars().any(|c| c.is_control() || c.is_whitespace());
    if !auth.is_empty() && !auth.contains('@') && url.len() <= 2048 && !bad_c {
        return Ok(());
    }
    Err(bad("invalid remote http(s) URL"))
}

#[must_use]
pub fn probe_image_dimensions(mime: &MimeType, b: &[u8]) -> Option<(u32, u32)> {
    let le = |i| u32::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let be = |i| u32::from(u16::from_be_bytes([b[i], b[i + 1]]));
    let d = match mime.as_str() {
        "image/png" if b.len() >= 24 && b.starts_with(PNG_SIG) && &b[12..16] == b"IHDR" => (
            u32::from_be_bytes([b[16], b[17], b[18], b[19]]),
            u32::from_be_bytes([b[20], b[21], b[22], b[23]]),
        ),
        "image/gif" if b.len() >= 10 && matches!(&b[..6], b"GIF87a" | b"GIF89a") => (le(6), le(8)),
        "image/jpeg" if b.starts_with(&[0xff, 0xd8]) => probe_jpeg(b, be)?,
        "image/webp" if b.len() >= 30 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" => {
            probe_webp(b, le)?
        }
        _ => return None,
    };
    (d.0 > 0 && d.1 > 0).then_some(d)
}

fn probe_jpeg(b: &[u8], be: impl Fn(usize) -> u32) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        i += b.get(i..)?.iter().position(|&x| x == 0xff)?;
        while b.get(i) == Some(&0xff) {
            i += 1;
        }
        let m = *b.get(i)?;
        i += 1;
        if matches!(m, 0x01 | 0xd0..=0xd9) {
            continue;
        }
        let n = (i + 2 <= b.len()).then(|| be(i) as usize)?;
        if n < 2 || i + n > b.len() {
            return None;
        }
        if matches!(m, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) && n >= 7 {
            return Some((be(i + 5), be(i + 3)));
        }
        i += n;
    }
}

fn probe_webp(b: &[u8], le: impl Fn(usize) -> u32) -> Option<(u32, u32)> {
    match &b[12..16] {
        b"VP8X" => Some((
            1 + u32::from_le_bytes([b[24], b[25], b[26], 0]),
            1 + u32::from_le_bytes([b[27], b[28], b[29], 0]),
        )),
        b"VP8L" if b[20] == 0x2f => {
            let v = u32::from_le_bytes([b[21], b[22], b[23], b[24]]);
            Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
        }
        b"VP8 " => Some((le(26) & 0x3fff, le(28) & 0x3fff)),
        _ => None,
    }
}
