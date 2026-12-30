//! Embedded Web application assets.

use axum::{
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));

const SHELL_PATH: &str = "index.html";
const HTML_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'";

pub(crate) async fn app_shell() -> Response {
    let Some((_, body)) = lookup_asset(EMBEDDED_ASSETS, SHELL_PATH) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(HTML_CSP),
            ),
        ],
        body,
    )
        .into_response()
}

pub(crate) async fn static_asset(Path(path): Path<String>) -> Response {
    let Some((content_type, body)) = resolve_static_asset(EMBEDDED_ASSETS, &path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        body,
    )
        .into_response()
}

fn resolve_static_asset<'a>(
    table: &'a [(&'a str, &'a str, &'a [u8])],
    path: &str,
) -> Option<(&'a str, &'a [u8])> {
    if path == SHELL_PATH {
        return None;
    }
    lookup_asset(table, path)
}

fn lookup_asset<'a>(
    table: &'a [(&'a str, &'a str, &'a [u8])],
    path: &str,
) -> Option<(&'a str, &'a [u8])> {
    if !is_safe_asset_path(path) {
        return None;
    }
    let idx = table.binary_search_by_key(&path, |entry| entry.0).ok()?;
    let entry = table.get(idx)?;
    Some((entry.1, entry.2))
}

fn is_safe_asset_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifest_is_sorted_and_contains_required_entrypoints() {
        assert!(
            EMBEDDED_ASSETS.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "EMBEDDED_ASSETS must be strictly sorted for binary search"
        );
        for required in ["index.html", "app.js", "app.css"] {
            assert!(
                lookup_asset(EMBEDDED_ASSETS, required).is_some(),
                "missing required asset {required}"
            );
        }
        assert!(
            resolve_static_asset(EMBEDDED_ASSETS, "index.html").is_none(),
            "index.html must only be served through app_shell"
        );
    }

    #[test]
    fn static_asset_resolver_supports_nested_paths_and_rejects_traversal() {
        const TABLE: &[(&str, &str, &[u8])] = &[
            ("app.js", "text/javascript; charset=utf-8", b"app"),
            ("index.html", "text/html; charset=utf-8", b"<html>"),
            ("model/types.js", "text/javascript; charset=utf-8", b"types"),
            (
                "render/diff-render.js",
                "text/javascript; charset=utf-8",
                b"diff",
            ),
            (
                "styles/01-tokens.css",
                "text/css; charset=utf-8",
                b":root{}",
            ),
        ];

        assert_eq!(
            resolve_static_asset(TABLE, "model/types.js"),
            Some(("text/javascript; charset=utf-8", &b"types"[..]))
        );
        assert_eq!(
            resolve_static_asset(TABLE, "render/diff-render.js"),
            Some(("text/javascript; charset=utf-8", &b"diff"[..]))
        );
        assert_eq!(
            resolve_static_asset(TABLE, "styles/01-tokens.css"),
            Some(("text/css; charset=utf-8", &b":root{}"[..]))
        );

        for rejected in [
            "",
            "index.html",
            "/app.js",
            "app.js/",
            "../app.js",
            "model/../app.js",
            "model/./types.js",
            "model//types.js",
            "model\\types.js",
            "missing.js",
        ] {
            assert!(
                resolve_static_asset(TABLE, rejected).is_none(),
                "path should be rejected: {rejected:?}"
            );
        }
    }
}
