use crate::{GeminiProviderConfig, gemini_url, map_status_error, read_bounded_json, send_gemini};
use merry_core::{MediaKind, MimeType, media::validate_remote_http_url};
use merry_llm::{
    ModelError, ModelFileStore, ModelProviderFuture, ProviderErrorKind as Kind, ProviderFileHandle,
    ProviderFileUploadRequest, ProviderFileUploadSource, provider_support as ps,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn pe(k: Kind, m: impl Into<String>) -> ModelError {
    ModelError::provider(k, m)
}

#[derive(Debug, Clone)]
pub(crate) struct GeminiFileStore {
    config: GeminiProviderConfig,
    client: reqwest::Client,
}

impl GeminiFileStore {
    pub(crate) fn new(config: GeminiProviderConfig, client: reqwest::Client) -> Self {
        Self { config, client }
    }

    async fn req_ok(
        &self,
        req: reqwest::RequestBuilder,
        url: &reqwest::Url,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, ModelError> {
        let resp = send_gemini(&self.config, req, url, "application/json", None, cancel).await?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let pname = self.config.provider_name().as_str();
        Err(map_status_error(resp, cancel, pname, false).await)
    }

    async fn upload_inner(
        &self,
        req: ProviderFileUploadRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderFileHandle, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        if req.byte_len > 2 * 1024 * 1024 * 1024 {
            return Err(pe(Kind::PayloadTooLarge, "file exceeds 2 GiB limit"));
        }
        let io = |e: std::io::Error| ModelError::invalid_request(e.to_string());
        let (body, byte_len) = match req.source {
            ProviderFileUploadSource::FilePath(p) => {
                let f = tokio::fs::File::open(&p).await.map_err(io)?;
                let len = f.metadata().await.map_err(io)?.len();
                (reqwest::Body::from(f), len)
            }
            ProviderFileUploadSource::Bytes(b) => (reqwest::Body::from(b.to_vec()), b.len() as u64),
        };
        let (len_s, mime_s) = (byte_len.to_string(), req.mime_type.as_str());
        let start_url = gemini_url(self.config.base_url(), true, &[])?;
        let meta = match req.filename.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(n) => json!({ "file": { "display_name": n } }),
            None => json!({}),
        };
        let sreq = self
            .client
            .post(start_url.clone())
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Command", "start")
            .header("X-Goog-Upload-Header-Content-Length", &len_s)
            .header("X-Goog-Upload-Header-Content-Type", mime_s)
            .json(&meta);
        let sresp = self.req_ok(sreq, &start_url, &cancel).await?;
        let raw_up = sresp
            .headers()
            .get("x-goog-upload-url")
            .and_then(|v| v.to_str().ok());
        let raw_up = raw_up.ok_or_else(|| pe(Kind::Protocol, "missing upload url"))?;
        let up_url = start_url
            .join(raw_up)
            .map_err(|e| pe(Kind::Protocol, format!("bad url: {e}")))?;
        if start_url.origin() != up_url.origin() {
            return Err(pe(Kind::Protocol, "cross-origin upload URL"));
        }
        let ureq = self
            .client
            .post(up_url.clone())
            .header("X-Goog-Upload-Offset", "0")
            .header("X-Goog-Upload-Command", "upload, finalize")
            .header("Content-Length", &len_s)
            .header("Content-Type", mime_s)
            .body(body);
        let unwrap = |v: Value| {
            if v["file"].is_object() {
                v["file"].clone()
            } else {
                v
            }
        };
        let resp = self.req_ok(ureq, &up_url, &cancel).await?;
        let mut file = unwrap(read_bounded_json(resp, 1024 * 1024, &cancel).await?);
        let name = file["name"].as_str().unwrap_or("");
        let file_id = name.strip_prefix("files/").unwrap_or(name).to_owned();
        ps::validate_file_id_segment(&file_id)?;

        let mut delay = Duration::from_millis(200);
        for _ in 0..60 {
            match file["state"].as_str() {
                None | Some("ACTIVE") => break,
                Some("PROCESSING") => {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(ModelError::Cancelled),
                        () = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(Duration::from_secs(2));
                    let url = gemini_url(self.config.base_url(), false, &["files", &file_id])?;
                    let get = self.client.get(url.clone());
                    let r = self.req_ok(get, &url, &cancel).await?;
                    file = unwrap(read_bounded_json(r, 1024 * 1024, &cancel).await?);
                }
                Some("FAILED") => {
                    let m = file["error"]["message"].as_str();
                    let m = m.and_then(ps::bounded_provider_error_message);
                    let d = m.as_deref().unwrap_or("processing failed");
                    return Err(pe(Kind::InvalidRequest, format!("Gemini file failed: {d}")));
                }
                Some(s) => return Err(pe(Kind::Protocol, format!("bad file state {s:?}"))),
            }
        }
        if file["state"].as_str() == Some("PROCESSING") {
            return Err(pe(Kind::Unavailable, "Gemini file processing timed out"));
        }
        let mime_type = file["mimeType"]
            .as_str()
            .and_then(|m| MimeType::new(m).ok());
        let file_uri = file["uri"]
            .as_str()
            .filter(|u| validate_remote_http_url(u).is_ok());
        Ok(ProviderFileHandle {
            provider_scope: self.provider_scope(),
            file_id,
            file_uri: file_uri.map(str::to_owned),
            mime_type: mime_type.unwrap_or(req.mime_type),
            byte_len,
            expires_at_epoch_ms: file["expirationTime"].as_str().and_then(parse_rfc3339_ms),
        })
    }
}

impl ModelFileStore for GeminiFileStore {
    fn provider_scope(&self) -> String {
        let c = &self.config;
        ps::build_provider_scope("gemini", c.base_url(), None, Some(&c.api_key))
    }
    fn supports_media(&self, kind: MediaKind, mime: &MimeType) -> bool {
        let m = self.config.capabilities().media().input_modalities;
        kind != MediaKind::Binary && m.supports_mime_type(mime)
    }
    fn upload_file<'a>(
        &'a self,
        req: ProviderFileUploadRequest,
        cancel: CancellationToken,
    ) -> ModelProviderFuture<'a, Result<ProviderFileHandle, ModelError>> {
        Box::pin(self.upload_inner(req, cancel))
    }
}

fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let b = s.as_bytes();
    let ok = b.len() >= 20 && b[4] == b'-' && b[7] == b'-' && b[13] == b':' && b[16] == b':';
    if !ok || !matches!(b[10], b'T' | b't') {
        return None;
    }
    let p = |a, z| s.get(a..z)?.parse::<u32>().ok().map(i64::from);
    let [y, mo, d] = [p(0, 4)?, p(5, 7)?, p(8, 10)?];
    let [h, m, sc] = [p(11, 13)?, p(14, 16)?, p(17, 19)?];
    let ok_d = y >= 1970 && (1..=12).contains(&mo) && (1..=31).contains(&d);
    if !ok_d || h > 23 || m > 59 || sc > 60 {
        return None;
    }
    let (tz, frac) = match s[19..].strip_prefix('.') {
        None => (&s[19..], ""),
        Some(r) => {
            let k = r.bytes().take_while(u8::is_ascii_digit).count();
            (k > 0).then_some((&r[k..], &r[..k]))?
        }
    };
    let off = match tz.as_bytes() {
        [b'Z' | b'z'] => 0i64,
        [sg @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (oh, om) = (tz[1..3].parse::<u32>().ok()?, tz[4..6].parse::<u32>().ok()?);
            let secs = (oh < 24 && om < 60).then_some(i64::from(oh * 3_600 + om * 60))?;
            secs * if *sg == b'-' { -1 } else { 1 }
        }
        _ => return None,
    };
    let mut ms = 0u64;
    for (i, c) in frac.bytes().take(3).enumerate() {
        ms += u64::from(c - b'0') * [100, 10, 1][i];
    }
    let yr = y - i64::from(mo <= 2);
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let yoe = yr.rem_euclid(400);
    let days = yr.div_euclid(400) * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let secs = u64::try_from(days.checked_mul(86_400)? + h * 3_600 + m * 60 + sc - off).ok()?;
    secs.checked_mul(1_000)?.checked_add(ms)
}
