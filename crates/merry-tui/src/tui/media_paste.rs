//! Local media path parsing for drag-and-drop / bracketed paste and `/attach`.

use super::input::DraftImage;
use merry::media::{MediaKind, MimeType};
use std::path::{Path, PathBuf};

/// Attachable media MIME type: provider-supported raster images, PDF, audio, or video.
#[must_use]
pub(crate) fn media_mime_for_path(path: &Path) -> Option<MimeType> {
    let mime = MimeType::from_extension(path.extension()?.to_str()?)?;
    (matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf"
    ) || matches!(mime.media_kind(), MediaKind::Audio | MediaKind::Video))
    .then_some(mime)
}

/// Parses pasted explicit local paths or `file://` URIs with attachable media extensions.
#[must_use]
pub(crate) fn parse_pasted_media_paths(text: &str) -> Option<Vec<String>> {
    let mut rest = text.trim();
    let mut paths = Vec::new();
    while !rest.is_empty() {
        let raw = next_shell_token(&mut rest)?;
        let path = match raw.split_once("://") {
            Some((s, uri)) if s.eq_ignore_ascii_case("file") => parse_local_file_uri(uri)?,
            _ if is_explicit_local_path(&raw) => raw,
            _ => return None,
        };
        media_mime_for_path(Path::new(path.rsplit(['/', '\\']).next().unwrap_or(&path)))?;
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

/// Normalizes one `/attach` argument, stripping quotes/escapes and decoding `file://` URIs.
pub(crate) fn normalize_attach_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("attachment path is empty or contains control characters".into());
    }
    let token = if trimmed.contains(['\'', '"'])
        || (trimmed.contains('\\') && !is_windows_backslash_path(trimmed))
    {
        let mut rest = trimmed;
        let t = next_shell_token(&mut rest).ok_or("invalid attachment path syntax")?;
        rest.is_empty()
            .then_some(t)
            .ok_or("expected a single attachment path")?
    } else {
        trimmed.to_owned()
    };
    match token.split_once("://") {
        Some((s, _)) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => {
            Err("remote HTTP(S) URLs cannot be attached as local files".into())
        }
        Some((s, uri)) if s.eq_ignore_ascii_case("file") => parse_local_file_uri(uri)
            .ok_or_else(|| format!("unsupported or invalid file:// URI: {token}")),
        _ => Ok(token),
    }
}

/// Resolves a single `/attach` argument into a lazy [`DraftImage`] (blocking IO).
pub(crate) fn resolve_attach_command_path(raw: &str, root: &Path) -> Result<DraftImage, String> {
    resolve_media_file(&normalize_attach_path(raw)?, root, home_dir().as_deref())
}

/// Resolves normalized local media paths into lazy [`DraftImage`]s (blocking IO).
pub(crate) fn resolve_attached_media_paths(
    paths: &[String],
    root: &Path,
) -> Result<Vec<DraftImage>, String> {
    if paths.is_empty() {
        return Err("no attachment paths provided".into());
    }
    let home = home_dir();
    paths
        .iter()
        .map(|p| resolve_media_file(p, root, home.as_deref()))
        .collect()
}

fn resolve_media_file(raw: &str, root: &Path, home: Option<&Path>) -> Result<DraftImage, String> {
    let path = match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        Some(rest) => home
            .ok_or("cannot expand '~': HOME is not set")?
            .join(rest.trim_start_matches(['/', '\\'])),
        None => root.join(raw),
    };
    if !path.is_file() {
        return Err(format!("attachment file not found: {}", path.display()));
    }
    DraftImage::from_file(&path).map_err(|e| e.to_string())
}

fn home_dir() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn is_windows_drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [d, b':', b'\\' | b'/', ..] if d.is_ascii_alphabetic())
}

fn is_windows_backslash_path(path: &str) -> bool {
    is_windows_drive_path(path) || [".\\", "..\\", "~\\"].iter().any(|p| path.starts_with(p))
}

fn is_explicit_local_path(path: &str) -> bool {
    (path.starts_with('/') && !path.starts_with("//"))
        || ["~/", "./", "../"].iter().any(|p| path.starts_with(p))
        || is_windows_backslash_path(path)
}

fn parse_local_file_uri(rest: &str) -> Option<String> {
    let (host, raw_path) = rest.split_once('/')?;
    if rest.contains(['?', '#']) || (!host.is_empty() && !host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let mut out = vec![b'/'];
    let mut bytes = raw_path.bytes();
    let hex = |x: Option<u8>| char::from(x?).to_digit(16);
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            u8::try_from((hex(bytes.next())? << 4) | hex(bytes.next())?).ok()?
        } else {
            b
        });
    }
    let mut path = String::from_utf8(out).ok()?;
    if path.strip_prefix('/').is_some_and(is_windows_drive_path) {
        path.remove(0);
    }
    (!path.chars().any(char::is_control) && is_explicit_local_path(&path)).then_some(path)
}

fn next_shell_token(rest: &mut &str) -> Option<String> {
    let win = is_windows_backslash_path(rest);
    let mut it = rest.char_indices().peekable();
    let mut token = String::new();
    let mut quote = None;
    while let Some((idx, ch)) = it.next() {
        match (quote, ch) {
            (None, ' ' | '\t' | '\r' | '\n') => {
                *rest = rest[idx..].trim_start_matches([' ', '\t', '\r', '\n']);
                return (!token.is_empty()).then_some(token);
            }
            (_, c) if c.is_control() => return None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '\\') if !win => token.push(it.next().filter(|&(_, c)| !c.is_control())?.1),
            (Some(q), c) if q == c => quote = None,
            (Some('"'), '\\') if it.next_if(|&(_, c)| c == '"').is_some() => token.push('"'),
            _ => token.push(ch),
        }
    }
    *rest = "";
    (quote.is_none() && !token.is_empty()).then_some(token)
}

#[cfg(test)]
pub(super) fn local_file_uri(path: &Path) -> String {
    let s = path
        .to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "%20");
    format!("file://{}{s}", if s.starts_with('/') { "" } else { "/" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pasted_local_paths_and_file_uris_and_rejects_invalid_inputs() {
        let accepted: &[(&str, &[&str])] = &[
            ("/tmp/report.pdf ", &["/tmp/report.pdf"]),
            (
                "'/tmp/My Report.pdf' \"/tmp/voice note.mp3\"\n./clip.mp4",
                &["/tmp/My Report.pdf", "/tmp/voice note.mp3", "./clip.mp4"],
            ),
            (
                r"/tmp/My\ File\ \(1\).pdf ~/Downloads/it\'s\ song.flac '~/Downloads/a'\''b.ogg' ../img.webp",
                &[
                    "/tmp/My File (1).pdf",
                    "~/Downloads/it's song.flac",
                    "~/Downloads/a'b.ogg",
                    "../img.webp",
                ],
            ),
            (
                "C:\\Users\\alice\\doc.pdf \"C:\\Users\\alice\\My Clip.mp4\" C:/Users\\alice\\a.wav .\\sub\\clip.mp4 ..\\img.webp ~\\demo.mp3",
                &[
                    "C:\\Users\\alice\\doc.pdf",
                    "C:\\Users\\alice\\My Clip.mp4",
                    "C:/Users\\alice\\a.wav",
                    ".\\sub\\clip.mp4",
                    "..\\img.webp",
                    "~\\demo.mp3",
                ],
            ),
            (
                "file:///tmp/my%20file.pdf\r\nfile://localhost/tmp/%E6%BC%94%E7%A4%BA.mp3\r\nFILE:///C:/Users/alice/My%20Clip.mp4",
                &[
                    "/tmp/my file.pdf",
                    "/tmp/演示.mp3",
                    "C:/Users/alice/My Clip.mp4",
                ],
            ),
        ];
        for (input, expected) in accepted {
            let expected: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(parse_pasted_media_paths(input), Some(expected), "{input:?}");
        }

        for rejected in [
            "   \n\t ",
            "/tmp/main.rs",
            "/tmp/notes.txt",
            "/tmp/data.json",
            "/tmp/icon.svg",
            "/tmp/raw.bmp",
            "/tmp/report.pdf /tmp/main.rs",
            "Please summarize /tmp/report.pdf",
            "/tmp/report.pdf please summarize",
            "assets/report.pdf",
            "/attach /tmp/report.pdf",
            "'/tmp/unterminated.pdf",
            "/tmp/dangling\\",
            "/tmp/dir.pdf/",
            "/tmp/.pdf",
            "/tmp/a\x00b.pdf",
            "C:report.pdf",
            "file://otherhost/tmp/report.pdf",
            "file:////server/share/report.pdf",
            "file:///tmp/bad%ZZ.pdf",
            "file:///tmp/bad%2.pdf",
            "file:///tmp/bad%00.pdf",
            "file:///tmp/report.pdf?download=1",
            "file:///tmp/report.pdf#page=2",
            "https://example.com/report.pdf",
            "//cdn.example.com/photo.png",
            r"\\server\share\report.pdf",
        ] {
            assert_eq!(parse_pasted_media_paths(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn normalizes_and_resolves_attach_and_pasted_paths_including_home_and_relative() {
        for (raw, expected) in [
            ("'/path/my file.pdf'", "/path/my file.pdf"),
            (r"/path/my\ file.pdf", "/path/my file.pdf"),
            ("file:///path/my%20file.pdf", "/path/my file.pdf"),
            ("file://localhost/path/my%20file.mp3", "/path/my file.mp3"),
            ("~/demo.mp3", "~/demo.mp3"),
            (r"C:\My Docs\a.pdf", r"C:\My Docs\a.pdf"),
            (r".\sub\clip.mp4", r".\sub\clip.mp4"),
            (r"~\demo.mp3", r"~\demo.mp3"),
        ] {
            assert_eq!(normalize_attach_path(raw).as_deref(), Ok(expected));
        }
        for rejected in [
            "",
            "/tmp/a\x00.pdf",
            r"/tmp/a\ b.pdf extra",
            "file://otherhost/a.pdf",
            "http://example.com/a.pdf",
            "https://example.com/a.pdf",
        ] {
            assert!(normalize_attach_path(rejected).is_err(), "{rejected:?}");
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let (ws, home) = (temp.path(), temp.path().join("home"));
        std::fs::create_dir_all(&home).expect("mkdir home");
        std::fs::write(ws.join("clip.mp4"), b"\0\0\0\x18ftypmp42").expect("write mp4");
        std::fs::write(home.join("demo.mp3"), b"ID3\x04\0\0\0\0\0\0").expect("write mp3");

        let from_home = resolve_media_file("~/demo.mp3", ws, Some(&home)).expect("home resolve");
        assert_eq!(from_home.file_placeholder(), "[Audio: demo.mp3]");
        let missing = ["./clip.mp4".into(), "./missing.pdf".into()];
        assert!(resolve_attached_media_paths(&missing, ws).is_err());
    }
}
