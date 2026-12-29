//! Private OpenAI Files API (`ModelFileStore`).

use crate::{
    OpenAiAuth, OpenAiProtocol, OpenAiProviderConfig, OpenAiProviderError,
    image::is_openai_image_mime,
    provider::{
        ReqwestChunkSource, attach_resolved_headers, bounded_url_host, finalize_status_error,
        map_transport_error, openai_headers, read_status_error_payload, resolve_bearer_token,
    },
    siwc_error::map_auth_token_error_to_model,
};
use merry_core::{MediaKind, MimeType};
use merry_llm::{
    BearerTokenRefresh, ModelError, ModelFileStore, ModelProviderFuture, ProviderErrorKind,
    ProviderFileHandle, ProviderFileUploadRequest as UpReq, ProviderFileUploadSource as Src,
    provider_support::{self as ps, BoundedReadError as ReadErr},
};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) struct OpenAiFileStore(OpenAiProviderConfig, reqwest::Client);

impl OpenAiFileStore {
    pub(crate) fn new(c: OpenAiProviderConfig, client: reqwest::Client) -> Self {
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
        if req.byte_len > 512 * 1024 * 1024 {
            return Err(ModelError::provider(
                ProviderErrorKind::PayloadTooLarge,
                "file exceeds 512 MiB limit",
            ));
        }
        let c = &self.0;
        let tok = resolve_bearer_token(c.auth(), BearerTokenRefresh::IfNeeded, &cancel)
            .await
            .map_err(map_auth_token_error_to_model)?;
        let url = reqwest::Url::parse(&format!("{}/files", c.base_url().trim_end_matches('/')))
            .map_err(|e| OpenAiProviderError::invalid_config(format!("files url: {e}")))?;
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
        let purpose = if req.mime_type.media_kind() == MediaKind::Image {
            "vision"
        } else {
            "user_data"
        };
        let form = Form::new().text("purpose", purpose).part("file", part);
        let hdrs = openai_headers(c, &tok, "application/json", false, None);
        let http = attach_resolved_headers(self.1.post(url).multipart(form), &hdrs)?;
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(ModelError::Cancelled),
            r = http.send() => r.map_err(|e| map_transport_error(&e, c.protocol(), host.as_deref()))?,
        };
        if !resp.status().is_success() {
            let err = read_status_error_payload(resp, &cancel).await?;
            return Err(finalize_status_error(
                err,
                c.protocol(),
                c.provider_name().as_str(),
                c.is_chatgpt_plan(),
            ));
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
            ReadErr::Source(e) => map_transport_error(&e, c.protocol(), host.as_deref()),
        })?;
        #[derive(Deserialize)]
        struct R {
            id: String,
            bytes: Option<u64>,
            expires_at: Option<u64>,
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
            byte_len: p.bytes.unwrap_or(req.byte_len),
            expires_at_epoch_ms: p.expires_at.map(|s| s.saturating_mul(1_000)),
        })
    }
}

impl ModelFileStore for OpenAiFileStore {
    fn provider_scope(&self) -> String {
        let extra = match (self.0.organization(), self.0.project()) {
            (None, None) => None,
            (o, p) => Some(format!("{}|{}", o.unwrap_or(""), p.unwrap_or(""))),
        };
        let sec = match self.0.auth() {
            OpenAiAuth::ApiKey(k) => Some(k.as_str()),
            _ => None,
        };
        ps::build_provider_scope("openai", self.0.base_url(), extra.as_deref(), sec)
    }

    fn supports_media(&self, kind: MediaKind, mime: &MimeType) -> bool {
        match kind {
            MediaKind::Image => {
                self.0.protocol() == OpenAiProtocol::Responses && is_openai_image_mime(mime)
            }
            MediaKind::Document => mime.as_str() == "application/pdf",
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
    use crate::OpenAiProvider;
    use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
    use merry_llm::{ModelCard, ModelModalities, ModelProvider};

    #[tokio::test]
    async fn uploads_file_path_and_bytes_and_gates_capabilities() {
        let app = Router::new().route(
            "/v1/files",
            post(|h: HeaderMap, b: Bytes| async move {
                assert_eq!(h["authorization"], "Bearer sk-test");
                let tag = if String::from_utf8_lossy(&b).contains("vision") {
                    "img"
                } else {
                    "pdf"
                };
                format!(r#"{{"id":"file-{tag}","bytes":8,"expires_at":1700000000}}"#)
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let base = OpenAiProviderConfig::new("sk-test").unwrap();
        let m = base.capabilities().media();
        assert!(
            base.files_api_enabled()
                && m.max_inline_request_bytes == Some(50 << 20)
                && m.max_inline_part_bytes == Some(20 << 20)
        );
        let custom = base.with_base_url(&format!("http://{addr}/v1")).unwrap();
        assert!(
            !custom.files_api_enabled()
                && OpenAiProvider::new(custom.clone())
                    .unwrap()
                    .file_store()
                    .is_none()
        );
        let cfg = custom
            .with_files_api_enabled(true)
            .with_model_card(&ModelCard {
                input_modalities: Some(ModelModalities {
                    audio: true,
                    ..Default::default()
                }),
                ..Default::default()
            });
        assert!(cfg.capabilities().media().input_modalities.audio);
        let store = OpenAiProvider::new(cfg.clone())
            .unwrap()
            .file_store()
            .unwrap();
        assert!(store.provider_scope().starts_with("openai:"));
        assert!(store.supports_media(MediaKind::Image, &MimeType::new("image/png").unwrap()));
        let chat_store =
            OpenAiProvider::new(cfg.with_protocol(OpenAiProtocol::ChatCompletions).unwrap())
                .unwrap()
                .file_store()
                .unwrap();
        assert!(!chat_store.supports_media(MediaKind::Image, &MimeType::new("image/png").unwrap()));
        assert!(chat_store.supports_media(
            MediaKind::Document,
            &MimeType::new("application/pdf").unwrap()
        ));
        let up = |m, s| {
            store.upload_file(
                UpReq {
                    mime_type: MimeType::new(m).unwrap(),
                    filename: None,
                    byte_len: 8,
                    sha256: "a".repeat(64),
                    source: s,
                },
                CancellationToken::new(),
            )
        };
        let p = std::env::temp_dir().join(format!("merry-oai-{}.pdf", std::process::id()));
        std::fs::write(&p, b"%PDF-1.7").unwrap();
        let h1 = up("application/pdf", Src::FilePath(p.clone()))
            .await
            .unwrap();
        let _ = std::fs::remove_file(&p);
        let h2 = up(
            "image/png",
            Src::Bytes(std::sync::Arc::from(&b"\x89PNG\r\n\x1a\n!"[..])),
        )
        .await
        .unwrap();
        assert_eq!(
            (
                h1.file_id.as_str(),
                h1.expires_at_epoch_ms,
                h2.file_id.as_str()
            ),
            ("file-pdf", Some(1_700_000_000_000), "file-img")
        );
        srv.abort();
    }
}
