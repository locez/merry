//! Single-use loopback HTTP/1.1 callback server bound strictly to `127.0.0.1`.

use super::{LoopbackCallbackParams, SiwcError, is_http_loopback};
use reqwest::Url;
use std::{io, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const PREFERRED_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub struct SiwcLoopbackServer {
    listener: TcpListener,
    port: u16,
}

impl SiwcLoopbackServer {
    pub async fn bind() -> Result<Self, SiwcError> {
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, PREFERRED_PORT)).await {
            Ok(l) => l,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .map_err(|e| SiwcError::LoopbackBind(e.to_string()))?
            }
            Err(e) => return Err(SiwcError::LoopbackBind(e.to_string())),
        };
        let port = listener
            .local_addr()
            .map_err(|e| SiwcError::LoopbackBind(e.to_string()))?
            .port();
        Ok(Self { listener, port })
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    pub async fn wait_for_callback(
        self,
        expected_state: &str,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<LoopbackCallbackParams, SiwcError> {
        let (listener, state) = (self.listener, expected_state.to_owned());
        let mut conns: JoinSet<Option<LoopbackCallbackParams>> = JoinSet::new();
        let result = tokio::time::timeout(timeout, async {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break Err(SiwcError::Cancelled),
                    Some(joined) = conns.join_next(), if !conns.is_empty() => {
                        if let Ok(Some(params)) = joined { break Ok(params); }
                    }
                    accepted = listener.accept(), if conns.len() < 8 => match accepted {
                        Ok((stream, _)) => {
                            let st = state.clone();
                            conns.spawn(async move { handle_conn(stream, &st).await });
                        }
                        Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {}
                        Err(e) => break Err(SiwcError::LoopbackBind(e.to_string())),
                    }
                }
            }
        })
        .await
        .unwrap_or(Err(SiwcError::TimedOut));

        drop(listener);
        conns.abort_all();
        while conns.join_next().await.is_some() {}
        result
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    expected_state: &str,
) -> Option<LoopbackCallbackParams> {
    let raw = read_headers(&mut stream).await?;
    let mut parts = raw.lines().next().unwrap_or("").split_whitespace();
    let (Some(method), Some(target), Some(ver)) = (parts.next(), parts.next(), parts.next()) else {
        let _ = write_http(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "Bad request.\n",
        )
        .await;
        return None;
    };
    if !ver.starts_with("HTTP/1.") || method != "GET" {
        let status = if method != "GET" {
            "405 Method Not Allowed"
        } else {
            "400 Bad Request"
        };
        let _ = write_http(
            &mut stream,
            status,
            "text/plain; charset=utf-8",
            "Invalid request.\n",
        )
        .await;
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        let _ = write_http(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Not found.\n",
        )
        .await;
        return None;
    }
    let Ok(params) = parse_callback_query(query) else {
        let _ = write_html(
            &mut stream,
            "400 Bad Request",
            "Invalid Callback",
            "Callback query could not be parsed.",
        )
        .await;
        return None;
    };
    if params.state.as_deref() != Some(expected_state) {
        let _ = write_html(
            &mut stream,
            "400 Bad Request",
            "State Mismatch",
            "Callback does not match the active Merry sign-in session.",
        )
        .await;
        return None;
    }
    let (status, title, msg) = if let Some(code) = params.error.as_deref() {
        let desc = params
            .error_description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Authorization declined.");
        (
            "200 OK",
            "ChatGPT Sign-in Cancelled",
            format!(
                "Sign-in did not complete ({}): {}",
                html_escape(code),
                html_escape(desc)
            ),
        )
    } else if params.code.as_deref().is_none_or(|c| c.trim().is_empty()) {
        (
            "400 Bad Request",
            "Invalid Callback",
            "Missing authorization code.".to_owned(),
        )
    } else {
        (
            "200 OK",
            "Signed in to Merry",
            "Authentication callback received. You can close this tab and return to Merry."
                .to_owned(),
        )
    };
    let _ = write_html(&mut stream, status, title, &msg).await;
    Some(params)
}

async fn read_headers(stream: &mut TcpStream) -> Option<String> {
    let (mut buf, mut chunk) = (Vec::with_capacity(1024), [0u8; 1024]);
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return None;
        }
        let n = tokio::time::timeout(rem, stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        if buf.len().saturating_add(n) > MAX_HEADER_BYTES {
            let _ = write_http(
                stream,
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "Headers too large.\n",
            )
            .await;
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buf[..pos]).into_owned());
        }
    }
}

async fn write_html(
    stream: &mut TcpStream,
    status: &str,
    title: &str,
    body_safe: &str,
) -> io::Result<()> {
    let t = html_escape(title);
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>{t}</title>\
         <style>body{{font-family:system-ui,sans-serif;background:#0f172a;color:#f8fafc;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}main{{max-width:32rem;padding:2rem;border-radius:12px;background:#1e293b;}}</style></head>\
         <body><main><h1>{t}</h1><p>{body_safe}</p></main><script>history.replaceState({{}},document.title,'{CALLBACK_PATH}');</script></body></html>"
    );
    write_http(stream, status, "text/html; charset=utf-8", &html).await
}

async fn write_http(stream: &mut TcpStream, status: &str, ct: &str, body: &str) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\n\
         Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "loopback write timed out"))?
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

pub fn parse_manual_callback_url(
    raw: &str,
    expected_redirect_uri: &str,
) -> Result<LoopbackCallbackParams, SiwcError> {
    let expected = validate_loopback_redirect_uri(expected_redirect_uri)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(SiwcError::InvalidCallback(
            "callback URL is empty or invalid".into(),
        ));
    }
    let parsed =
        Url::parse(trimmed).map_err(|_| SiwcError::InvalidCallback("not a valid URL".into()))?;
    if parsed.scheme() != expected.scheme()
        || parsed.host_str() != expected.host_str()
        || parsed.port() != expected.port()
        || parsed.path() != expected.path()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(SiwcError::InvalidCallback(format!(
            "callback URL must match {expected_redirect_uri} without userinfo or fragment"
        )));
    }
    parse_callback_query(
        parsed
            .query()
            .ok_or_else(|| SiwcError::InvalidCallback("missing query".into()))?,
    )
}

pub(super) fn validate_loopback_redirect_uri(uri: &str) -> Result<Url, SiwcError> {
    let u = Url::parse(uri).map_err(|_| SiwcError::InvalidConfig("invalid redirect_uri".into()))?;
    if is_http_loopback(uri)
        && u.path() == "/auth/callback"
        && u.query().is_none()
        && u.fragment().is_none()
        && u.username().is_empty()
        && u.password().is_none()
    {
        Ok(u)
    } else {
        Err(SiwcError::InvalidConfig(
            "redirect_uri must be http://127.0.0.1:<port>/auth/callback".into(),
        ))
    }
}

fn parse_callback_query(query: &str) -> Result<LoopbackCallbackParams, SiwcError> {
    let mut rewritten = String::with_capacity(query.len());
    for (idx, pair) in query.split('&').filter(|s| !s.is_empty()).enumerate() {
        let bytes = pair.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] == b'%'
                && (i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit())
            {
                return Err(SiwcError::InvalidCallback(
                    "malformed percent-encoding".into(),
                ));
            }
        }
        if idx > 0 {
            rewritten.push('&');
        }
        if let Some((k, v)) = pair.split_once('=')
            && matches!(k, "code" | "state" | "client_id")
        {
            rewritten.push_str(k);
            rewritten.push('=');
            rewritten.push_str(&v.replace('+', "%2B"));
        } else {
            rewritten.push_str(pair);
        }
    }
    let url = Url::parse(&format!("http://localhost/?{rewritten}"))
        .map_err(|_| SiwcError::InvalidCallback("invalid callback query".into()))?;
    let mut p = LoopbackCallbackParams::default();
    for (k, v) in url.query_pairs() {
        let slot = match k.as_ref() {
            "code" => Some(&mut p.code),
            "state" => Some(&mut p.state),
            "client_id" => Some(&mut p.client_id),
            "scope" => Some(&mut p.scope),
            "error" => Some(&mut p.error),
            "error_description" => Some(&mut p.error_description),
            _ => None,
        };
        if let Some(slot) = slot {
            if slot.is_some() {
                return Err(SiwcError::InvalidCallback(format!("duplicate `{k}`")));
            }
            *slot = Some(v.into_owned());
        }
    }
    Ok(p)
}
