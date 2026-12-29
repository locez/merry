//! Pure local media path parsing for terminal drag-and-drop / bracketed paste
//! and blocking path resolution shared with `/attach`.

use super::input::DraftImage;
use merry::media::{MediaKind, MimeType};
use std::path::{Path, PathBuf};

/// Returns the attachable media MIME type inferred from `path`'s extension,
/// accepting only provider-supported raster images, audio, video, and PDF.
#[must_use]
pub(crate) fn media_mime_for_path(path: &Path) -> Option<MimeType> {
    let ext = path.extension()?.to_str()?;
    let mime = MimeType::from_extension(ext)?;
    (matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf"
    ) || matches!(mime.media_kind(), MediaKind::Audio | MediaKind::Video))
    .then_some(mime)
}

/// Parses a bracketed paste payload when the ENTIRE trimmed input consists of
/// one or more explicit local paths or local `file://` URIs pointing to
/// supported media file extensions (image, audio, video, or PDF).
///
/// Pure in-memory check: performs zero filesystem IO.
#[must_use]
pub(crate) fn parse_pasted_media_paths(text: &str) -> Option<Vec<String>> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    while let Some(raw_token) = next_shell_token(&mut rest).ok()? {
        let normalized =
            if let Some(uri_rest) = strip_ascii_prefix_ignore_case(&raw_token, "file://") {
                parse_local_file_uri(uri_rest)?
            } else if is_explicit_local_path(&raw_token) {
                raw_token
            } else {
                return None;
            };
        let base = normalized.rsplit(['/', '\\']).next().unwrap_or(&normalized);
        media_mime_for_path(Path::new(base))?;
        paths.push(normalized);
    }
    (!paths.is_empty()).then_some(paths)
}

/// Normalizes a single `/attach <raw_path>` argument, stripping quotes/escapes
/// and decoding local `file://` URIs while rejecting remote URLs.
pub(crate) fn normalize_attach_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("attachment path is empty".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("attachment path contains control characters".to_owned());
    }
    let unquoted_windows = !trimmed.contains(['\'', '"']) && is_windows_backslash_path(trimmed);
    let token = if !unquoted_windows && trimmed.contains(['\'', '"', '\\']) {
        let mut rest = trimmed;
        let first = next_shell_token(&mut rest)
            .map_err(|()| "invalid quoting or escaping in attachment path".to_owned())?
            .ok_or_else(|| "attachment path is empty".to_owned())?;
        if !rest.trim().is_empty() {
            return Err("expected a single attachment path".to_owned());
        }
        first
    } else {
        trimmed.to_owned()
    };
    if strip_ascii_prefix_ignore_case(&token, "http://").is_some()
        || strip_ascii_prefix_ignore_case(&token, "https://").is_some()
    {
        return Err("remote HTTP(S) URLs cannot be attached as local files".to_owned());
    }
    if let Some(uri_rest) = strip_ascii_prefix_ignore_case(&token, "file://") {
        return parse_local_file_uri(uri_rest)
            .ok_or_else(|| format!("unsupported or invalid file:// URI: {token}"));
    }
    Ok(token)
}

/// Resolves a single `/attach <raw_path>` argument into a lazy [`DraftImage`].
///
/// Performs blocking filesystem checks; call ONLY inside `spawn_blocking`.
pub(crate) fn resolve_attach_command_path(
    raw_path: &str,
    workspace_root: &Path,
) -> Result<DraftImage, String> {
    let normalized = normalize_attach_path(raw_path)?;
    resolve_media_file(&normalized, workspace_root, home_dir().as_deref())
}

/// Resolves one or more normalized local media paths into lazy [`DraftImage`]s.
///
/// Fails if ANY path is missing, not a regular file, or cannot be attached.
/// Performs blocking filesystem checks; call ONLY inside `spawn_blocking`.
pub(crate) fn resolve_attached_media_paths(
    paths: &[String],
    workspace_root: &Path,
) -> Result<Vec<DraftImage>, String> {
    if paths.is_empty() {
        return Err("no attachment paths provided".to_owned());
    }
    let home = home_dir();
    paths
        .iter()
        .map(|raw| resolve_media_file(raw, workspace_root, home.as_deref()))
        .collect()
}

fn resolve_media_file(
    raw: &str,
    workspace_root: &Path,
    home: Option<&Path>,
) -> Result<DraftImage, String> {
    let path = if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = home.ok_or_else(|| "cannot expand '~': HOME is not set".to_owned())?;
        home.join(rest.trim_start_matches(['/', '\\']))
    } else {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        }
    };
    if !path.is_file() {
        return Err(format!("attachment file not found: {}", path.display()));
    }
    DraftImage::from_file(&path).map_err(|error| error.to_string())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn is_windows_backslash_path(path: &str) -> bool {
    is_windows_drive_path(path)
        || path.starts_with(".\\")
        || path.starts_with("..\\")
        || path.starts_with("~\\")
}

fn is_explicit_local_path(path: &str) -> bool {
    (path.starts_with('/') && !path.starts_with("//"))
        || path.starts_with("~/")
        || path.starts_with("./")
        || path.starts_with("../")
        || is_windows_backslash_path(path)
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn parse_local_file_uri(rest: &str) -> Option<String> {
    if rest.contains(['?', '#']) {
        return None;
    }
    let slash_idx = rest.find('/')?;
    let host = &rest[..slash_idx];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let decoded = percent_decode_utf8(&rest[slash_idx..])?;
    if decoded.chars().any(char::is_control) {
        return None;
    }
    let normalized = if let Some(after_slash) = decoded.strip_prefix('/')
        && is_windows_drive_path(after_slash)
    {
        after_slash.to_owned()
    } else {
        decoded
    };
    is_explicit_local_path(&normalized).then_some(normalized)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = u8::try_from((*bytes.get(i + 1)? as char).to_digit(16)?).ok()?;
            let lo = u8::try_from((*bytes.get(i + 2)? as char).to_digit(16)?).ok()?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    None,
    Single,
    Double,
}

fn next_shell_token(rest: &mut &str) -> Result<Option<String>, ()> {
    *rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    if rest.is_empty() {
        return Ok(None);
    }
    let win_unquoted = is_windows_backslash_path(rest);
    let mut chars = rest.char_indices().peekable();
    let mut token = String::new();
    let mut quote = QuoteState::None;
    let mut consumed_end = rest.len();

    while let Some((idx, ch)) = chars.next() {
        if quote == QuoteState::None && matches!(ch, ' ' | '\t' | '\r' | '\n') {
            consumed_end = idx;
            break;
        }
        if ch.is_control() {
            return Err(());
        }
        match (quote, ch) {
            (QuoteState::None, '\'') => quote = QuoteState::Single,
            (QuoteState::None, '"') => quote = QuoteState::Double,
            (QuoteState::None, '\\') if !win_unquoted => {
                let Some((_, escaped)) = chars.next() else {
                    return Err(());
                };
                if escaped.is_control() {
                    return Err(());
                }
                token.push(escaped);
            }
            (QuoteState::Single, '\'') | (QuoteState::Double, '"') => quote = QuoteState::None,
            (QuoteState::Double, '\\') if chars.peek().is_some_and(|&(_, next)| next == '"') => {
                let _ = chars.next();
                token.push('"');
            }
            _ => token.push(ch),
        }
    }

    if quote != QuoteState::None || token.is_empty() {
        return Err(());
    }
    *rest = &rest[consumed_end..];
    Ok(Some(token))
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_attach_path, parse_pasted_media_paths, resolve_attach_command_path,
        resolve_attached_media_paths, resolve_media_file,
    };
    use std::path::Path;

    fn local_file_uri(path: &Path) -> String {
        let slash = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        if slash.starts_with('/') {
            format!("file://{slash}")
        } else {
            format!("file:///{slash}")
        }
    }

    #[test]
    fn parses_single_multiple_quoted_escaped_and_windows_media_paths() {
        assert_eq!(
            parse_pasted_media_paths("/tmp/report.pdf "),
            Some(vec!["/tmp/report.pdf".to_owned()])
        );
        assert_eq!(
            parse_pasted_media_paths("'/tmp/My Report.pdf' \"/tmp/voice note.mp3\"\n./clip.mp4"),
            Some(vec![
                "/tmp/My Report.pdf".to_owned(),
                "/tmp/voice note.mp3".to_owned(),
                "./clip.mp4".to_owned(),
            ])
        );
        assert_eq!(
            parse_pasted_media_paths(
                r"/tmp/My\ File\ \(1\).pdf ~/Downloads/it\'s\ song.flac '~/Downloads/a'\''b.ogg' ../img.webp"
            ),
            Some(vec![
                "/tmp/My File (1).pdf".to_owned(),
                "~/Downloads/it's song.flac".to_owned(),
                "~/Downloads/a'b.ogg".to_owned(),
                "../img.webp".to_owned(),
            ])
        );
        assert_eq!(
            parse_pasted_media_paths(
                "C:\\Users\\alice\\doc.pdf \"C:\\Users\\alice\\My Clip.mp4\" C:/Users\\alice\\a.wav .\\sub\\clip.mp4 ..\\img.webp ~\\demo.mp3"
            ),
            Some(vec![
                "C:\\Users\\alice\\doc.pdf".to_owned(),
                "C:\\Users\\alice\\My Clip.mp4".to_owned(),
                "C:/Users\\alice\\a.wav".to_owned(),
                ".\\sub\\clip.mp4".to_owned(),
                "..\\img.webp".to_owned(),
                "~\\demo.mp3".to_owned(),
            ])
        );
    }

    #[test]
    fn parses_local_file_uris_with_utf8_percent_decoding_and_rejects_remote_or_malformed() {
        assert_eq!(
            parse_pasted_media_paths(
                "file:///tmp/my%20file.pdf\r\nfile://localhost/tmp/%E6%BC%94%E7%A4%BA.mp3\r\nFILE:///C:/Users/alice/My%20Clip.mp4"
            ),
            Some(vec![
                "/tmp/my file.pdf".to_owned(),
                "/tmp/演示.mp3".to_owned(),
                "C:/Users/alice/My Clip.mp4".to_owned(),
            ])
        );

        for rejected in [
            "file://otherhost/tmp/report.pdf",
            "file://192.168.1.5/share/report.pdf",
            "file:////server/share/report.pdf",
            "file:///tmp/bad%ZZ.pdf",
            "file:///tmp/bad%2.pdf",
            "file:///tmp/bad%00.pdf",
            "file:///tmp/report.pdf?download=1",
            "file:///tmp/report.pdf#page=2",
            "https://example.com/report.pdf",
            "http://localhost:8080/clip.mp4",
            "//cdn.example.com/photo.png",
            r"\\server\share\report.pdf",
        ] {
            assert_eq!(
                parse_pasted_media_paths(rejected),
                None,
                "must reject {rejected:?}"
            );
        }
    }

    #[test]
    fn rejects_non_media_files_prose_slash_commands_and_malformed_quotes() {
        for rejected in [
            "",
            "   \n\t ",
            "/tmp/main.rs",
            "/tmp/notes.txt",
            "/tmp/README.md",
            "/tmp/data.json",
            "/tmp/Cargo.toml",
            "/tmp/data.csv",
            "/tmp/icon.svg",
            "/tmp/raw.bmp",
            "/tmp/report.pdf /tmp/main.rs",
            "Please summarize /tmp/report.pdf",
            "/tmp/report.pdf please summarize",
            "report.pdf",
            "assets/report.pdf",
            "/attach /tmp/report.pdf",
            "/attach foo.pdf",
            "'/tmp/unterminated.pdf",
            "/tmp/dangling\\",
            "/tmp/dir.pdf/",
            "/tmp/.pdf",
            "C:report.pdf",
        ] {
            assert_eq!(
                parse_pasted_media_paths(rejected),
                None,
                "must reject {rejected:?}"
            );
        }
    }

    #[test]
    fn normalizes_and_resolves_attach_and_pasted_paths_including_home_and_relative() {
        assert_eq!(
            normalize_attach_path("'/path/my file.pdf'").unwrap(),
            "/path/my file.pdf"
        );
        assert_eq!(
            normalize_attach_path(r"/path/my\ file.pdf").unwrap(),
            "/path/my file.pdf"
        );
        assert_eq!(
            normalize_attach_path("file:///path/my%20file.pdf").unwrap(),
            "/path/my file.pdf"
        );
        assert_eq!(
            normalize_attach_path("file://localhost/path/my%20file.mp3").unwrap(),
            "/path/my file.mp3"
        );
        assert_eq!(normalize_attach_path("~/demo.mp3").unwrap(), "~/demo.mp3");
        assert_eq!(normalize_attach_path("./clip.mp4").unwrap(), "./clip.mp4");
        assert_eq!(
            normalize_attach_path(r"C:\My Docs\a.pdf").unwrap(),
            r"C:\My Docs\a.pdf"
        );
        assert_eq!(
            normalize_attach_path(r".\sub\clip.mp4").unwrap(),
            r".\sub\clip.mp4"
        );
        assert_eq!(normalize_attach_path(r"~\demo.mp3").unwrap(), r"~\demo.mp3");
        assert!(normalize_attach_path(r"/tmp/a\ b.pdf extra").is_err());
        assert!(normalize_attach_path("file://otherhost/a.pdf").is_err());
        assert!(normalize_attach_path("https://example.com/a.pdf").is_err());

        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("ws");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&workspace).expect("mkdir ws");
        std::fs::create_dir_all(&home).expect("mkdir home");
        std::fs::write(workspace.join("clip.mp4"), b"\0\0\0\x18ftypmp42").expect("write mp4");
        std::fs::write(home.join("demo.mp3"), b"ID3\x04\0\0\0\0\0\0").expect("write mp3");
        let spaced_pdf = workspace.join("my report.pdf");
        std::fs::write(&spaced_pdf, b"%PDF-1.4\n").expect("write pdf");

        let from_home = resolve_media_file("~/demo.mp3", &workspace, Some(&home))
            .expect("home-relative file resolves");
        assert_eq!(from_home.file_placeholder(), "[Audio: demo.mp3]");

        let resolved = resolve_attached_media_paths(
            &[
                "./clip.mp4".to_owned(),
                spaced_pdf.to_string_lossy().into_owned(),
            ],
            &workspace,
        )
        .expect("all existing files should resolve");
        let placeholders: Vec<String> = resolved.iter().map(|d| d.file_placeholder()).collect();
        assert_eq!(
            placeholders,
            vec!["[Video: clip.mp4]", "[PDF: my report.pdf]"]
        );

        // Missing file causes whole batch to fail cleanly so pasted text can fall back.
        assert!(
            resolve_attached_media_paths(
                &["./clip.mp4".to_owned(), "./missing.pdf".to_owned()],
                &workspace,
            )
            .is_err()
        );

        // `/attach` with percent-encoded `file:///` URI resolves cleanly on Unix & Windows.
        let attached = resolve_attach_command_path(&local_file_uri(&spaced_pdf), &workspace)
            .expect("/attach file:// URI should resolve");
        assert_eq!(attached.file_placeholder(), "[PDF: my report.pdf]");
    }
}
