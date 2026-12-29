//! Private Anthropic Files API (`ModelFileStore`).

use crate::{
    AnthropicProviderConfig, AnthropicProviderError,
    provider::{
        ReqwestChunkSource, anthropic_endpoint_url, anthropic_request_headers,
        attach_resolved_headers, bounded_url_host, map_status_error, map_transport_error,
        merge_anthropic_beta,
    },
    render::is_anthropic_image_mime,
};
use merry_core::{MediaKind, MimeType};
use merry_llm::{
    ModelError, ModelFileStore, ModelProviderFuture, ProviderErrorKind, ProviderFileHandle,
    ProviderFileUploadRequest as UpReq, ProviderFileUploadSource as Src,
    provider_support::{self as ps, BoundedReadError as ReadErr},
};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) struct AnthropicFileStore(AnthropicProviderConfig, reqwest::Client);

impl AnthropicFileStore {
    pub(crate) fn new(c: AnthropicProviderConfig, client: reqwest::Client) -> Self {
        Self(c, client)
    }

    async fn upload(
        &self,
        req: UpReq,
        cancel: CancellationToken,
    ) -> Result<ProviderFileHandle, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        if req.byte_len > 500 * 1024 * 1024 {
            return Err(ModelError::provider(
                ProviderErrorKind::PayloadTooLarge,
                "file exceeds 500 MiB limit",
            ));
        }
        let c = &self.0;
        let url = anthropic_endpoint_url(c.base_url(), "files")
            .map_err(|e| AnthropicProviderError::invalid_config(format!("files url: {e}")))?;
        let host = bounded_url_host(&url);
        let name = req
            .filename
            .as_deref()
            .map(|s| s.replace(['\r', '\n', '"', '\\', '/'], "_"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("upload.{}", req.mime_type.file_extension()));
        let part = match req.source {
            Src::FilePath(p) => {
                let f = tokio::fs::File::open(&p)
                    .await
                    .map_err(|e| ModelError::invalid_request(e.to_string()))?;
                match f.metadata().await.ok().map(|m| m.len()) {
                    Some(n) => Part::stream_with_length(reqwest::Body::from(f), n),
                    None => Part::stream(reqwest::Body::from(f)),
                }
            }
            Src::Bytes(b) => Part::bytes(b.to_vec()),
        }
        .file_name(name)
        .mime_str(req.mime_type.as_str())
        .map_err(|e| ModelError::invalid_request(e.to_string()))?;
        let mut hdrs = anthropic_request_headers(c, "application/json", None);
        merge_anthropic_beta(&mut hdrs, "files-api-2025-04-14");
        let http = attach_resolved_headers(
            self.1.post(url).multipart(Form::new().part("file", part)),
            &hdrs,
        )?;
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            r = http.send() => r.map_err(|e| map_transport_error(&e, host.as_deref()))?,
        };
        if !resp.status().is_success() {
            let k = ps::classify_http_status_code(resp.status().as_u16());
            return Err(map_status_error(resp, &cancel, k, c.provider_name().as_str()).await);
        }
        let raw = ps::read_bounded_exact(
            resp.content_length(),
            64 * 1024,
            &cancel,
            &mut ReqwestChunkSource(resp),
        )
        .await
        .map_err(|e| match e {
            ReadErr::Cancelled => ModelError::Cancelled,
            ReadErr::TooLarge => {
                ModelError::provider(ProviderErrorKind::Protocol, "file response too large")
            }
            ReadErr::Source(e) => map_transport_error(&e, host.as_deref()),
        })?;
        #[derive(Deserialize)]
        struct R {
            id: String,
            size_bytes: Option<u64>,
        }
        let p: R = serde_json::from_slice(&raw).map_err(|e| {
            ModelError::provider(ProviderErrorKind::Protocol, format!("file response: {e}"))
        })?;
        ps::validate_file_id_segment(&p.id)?;
        Ok(ProviderFileHandle {
            provider_scope: self.provider_scope(),
            file_id: p.id,
            file_uri: None,
            mime_type: req.mime_type,
            byte_len: p.size_bytes.unwrap_or(req.byte_len),
            expires_at_epoch_ms: None,
        })
    }
}

impl ModelFileStore for AnthropicFileStore {
    fn provider_scope(&self) -> String {
        ps::build_provider_scope("anthropic", self.0.base_url(), None, Some(self.0.api_key()))
    }

    fn supports_media(&self, kind: MediaKind, mime: &MimeType) -> bool {
        match kind {
            MediaKind::Image => is_anthropic_image_mime(mime),
            MediaKind::Document => matches!(mime.as_str(), "application/pdf" | "text/plain"),
            _ => false,
        }
    }

    fn upload_file<'a>(
        &'a self,
        r: UpReq,
        c: CancellationToken,
    ) -> ModelProviderFuture<'a, Result<ProviderFileHandle, ModelError>> {
        Box::pin(self.upload(r, c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnthropicProvider, parse::AnthropicStreamParser};
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use merry_llm::{ModelCard, ModelModalities, ModelProvider, ProviderHeaders};

    #[tokio::test]
    async fn uploads_file_merges_beta_header_and_maps_413_404_errors() {
        let app = Router::new().route(
            "/v1/files",
            post(|h: HeaderMap, b: Bytes| async move {
                assert_eq!(
                    h["anthropic-beta"],
                    "context-1m-2025-08-07,files-api-2025-04-14"
                );
                match std::str::from_utf8(&b).unwrap_or("") {
                    s if s.contains("MISSING") => (
                        StatusCode::NOT_FOUND,
                        r#"{"error":{"type":"not_found_error","message":"File not found: f"}}"#,
                    ),
                    s if s.contains("HUGE") => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        r#"{"error":{"type":"request_too_large","message":"big"}}"#,
                    ),
                    _ => (
                        StatusCode::OK,
                        r#"{"id":"file_011CNha8iCJc","size_bytes":8}"#,
                    ),
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let cfg = AnthropicProviderConfig::new("sk-ant-test")
            .unwrap()
            .with_base_url(&format!("http://{addr}"))
            .unwrap()
            .with_headers(
                ProviderHeaders::new([("anthropic-beta", "context-1m-2025-08-07")]).unwrap(),
            )
            .with_model_card(&ModelCard {
                input_modalities: Some(ModelModalities {
                    text: true,
                    image: true,
                    pdf: false,
                    ..Default::default()
                }),
                supports_structured_output: Some(true),
                ..Default::default()
            });
        let m = cfg.capabilities().media();
        assert!(cfg.files_api_enabled() && !m.input_modalities.pdf);
        assert!(cfg.capabilities().supports_structured_output());
        assert_eq!(
            (
                m.max_inline_image_bytes,
                m.max_inline_part_bytes,
                m.max_inline_request_bytes,
                m.max_media_items_per_request,
            ),
            (Some(5 << 20), Some(32 << 20), Some(32 << 20), Some(100))
        );
        assert!(
            AnthropicProvider::new(cfg.clone().with_files_api_enabled(false))
                .unwrap()
                .file_store()
                .is_none()
        );

        let store = AnthropicProvider::new(cfg).unwrap().file_store().unwrap();
        assert!(store.provider_scope().starts_with("anthropic:"));
        assert!(store.supports_media(MediaKind::Document, &MimeType::new("text/plain").unwrap()));
        let up = |m, s| {
            store.upload_file(
                UpReq {
                    mime_type: MimeType::new(m).unwrap(),
                    filename: None,
                    byte_len: 8,
                    sha256: "d".repeat(64),
                    source: s,
                },
                CancellationToken::new(),
            )
        };
        let p = std::env::temp_dir().join(format!("merry-ant-{}.pdf", std::process::id()));
        std::fs::write(&p, b"%PDF-1.7").unwrap();
        let h = up("application/pdf", Src::FilePath(p.clone()))
            .await
            .unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(h.file_id, "file_011CNha8iCJc");

        for (raw, exp) in [
            (b"MISSING".as_slice(), ProviderErrorKind::FileNotFound),
            (b"HUGE", ProviderErrorKind::PayloadTooLarge),
        ] {
            assert_eq!(
                up("text/plain", Src::Bytes(std::sync::Arc::from(raw)))
                    .await
                    .unwrap_err()
                    .kind(),
                exp
            );
        }
        let sse: ModelError = AnthropicStreamParser::new()
            .parse_sse_line(
                r#"data: {"type":"error","error":{"type":"request_too_large","message":"big"}}"#,
            )
            .unwrap_err()
            .into();
        assert_eq!(sse.kind(), ProviderErrorKind::PayloadTooLarge);
        let mut hdrs = Vec::new();
        merge_anthropic_beta(&mut hdrs, "files-api-2025-04-14");
        merge_anthropic_beta(&mut hdrs, "files-api-2025-04-14");
        assert_eq!(hdrs[0].value, "files-api-2025-04-14");
        // Client-side fail-fast rejects >500 MiB before network upload.
        let over = store
            .upload_file(
                UpReq {
                    mime_type: MimeType::new("application/pdf").unwrap(),
                    filename: None,
                    byte_len: 500 * 1024 * 1024 + 1,
                    sha256: "e".repeat(64),
                    source: Src::Bytes(std::sync::Arc::from(b"%PDF".as_slice())),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(over.kind(), ProviderErrorKind::PayloadTooLarge);
        srv.abort();
    }
}
