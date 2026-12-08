//! Single-use loopback HTTP/1.1 callback server bound strictly to `127.0.0.1`.

use super::{SiwcError, codec::parse_callback_query, oauth::LoopbackCallbackParams};
use std::{io, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const PREFERRED_LOOPBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const MAX_CONCURRENT_CONNECTIONS: usize = 8;
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_HEADER_BYTES: usize = 16 * 1024;

const FAVICON_DATA_URI: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' rx='8' fill='%23111827'/%3E%3Ctext x='16' y='22' text-anchor='middle' fill='%23f9fafb' font-family='sans-serif' font-size='18'%3EM%3C/text%3E%3C/svg%3E";

/// Single-use local loopback server accepting `/auth/callback`.
#[derive(Debug)]
pub struct SiwcLoopbackServer {
    listener: TcpListener,
    port: u16,
}

impl SiwcLoopbackServer {
    /// Binds `127.0.0.1:1455`, falling back to `127.0.0.1:0` only on
    /// `AddrInUse` or `PermissionDenied`.
    pub async fn bind() -> Result<Self, SiwcError> {
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, PREFERRED_LOOPBACK_PORT)).await
        {
            Ok(listener) => listener,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .map_err(|fallback_err| SiwcError::LoopbackBind {
                        reason: fallback_err.to_string(),
                    })?
            }
            Err(error) => {
                return Err(SiwcError::LoopbackBind {
                    reason: error.to_string(),
                });
            }
        };
        let port = listener
            .local_addr()
            .map_err(|error| SiwcError::LoopbackBind {
                reason: error.to_string(),
            })?
            .port();
        Ok(Self { listener, port })
    }

    /// Returns the bound IPv4 loopback port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns the exact loopback `redirect_uri` for this server.
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// Waits for a valid callback matching `expected_state`, rejecting invalid
    /// requests without stopping the listener until a matching callback arrives,
    /// `timeout` elapses, or `cancel` fires.
    pub async fn wait_for_callback(
        self,
        expected_state: &str,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<LoopbackCallbackParams, SiwcError> {
        let listener = self.listener;
        let expected_state = expected_state.to_owned();
        let mut connections: JoinSet<Option<LoopbackCallbackParams>> = JoinSet::new();

        let wait_fut = async {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        break Err(SiwcError::Cancelled);
                    }
                    Some(joined) = connections.join_next(), if !connections.is_empty() => {
                        if let Ok(Some(params)) = joined {
                            break Ok(params);
                        }
                    }
                    accepted = listener.accept(), if connections.len() < MAX_CONCURRENT_CONNECTIONS => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let state = expected_state.clone();
                                connections.spawn(async move {
                                    handle_connection(stream, &state).await
                                });
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::Interrupted
                                        | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::ConnectionReset
                                ) =>
                            {
                                continue;
                            }
                            Err(error) => {
                                break Err(SiwcError::LoopbackBind {
                                    reason: error.to_string(),
                                });
                            }
                        }
                    }
                }
            }
        };

        let result = match tokio::time::timeout(timeout, wait_fut).await {
            Ok(outcome) => outcome,
            Err(_) => Err(SiwcError::TimedOut),
        };

        drop(listener);
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        result
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    expected_state: &str,
) -> Option<LoopbackCallbackParams> {
    let raw_headers = match read_http_headers(&mut stream).await {
        Ok(Some(headers)) => headers,
        Ok(None) | Err(_) => return None,
    };

    let request_line = raw_headers.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "Malformed HTTP request.\n",
        )
        .await;
        return None;
    };
    if !version.starts_with("HTTP/1.") {
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "Unsupported HTTP version.\n",
        )
        .await;
        return None;
    }
    if method != "GET" {
        let _ = write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method not allowed.\n",
        )
        .await;
        return None;
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        let _ = write_response(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Not found.\n",
        )
        .await;
        return None;
    }

    let params = match parse_callback_query(query) {
        Ok(params) => params,
        Err(_) => {
            let body = render_html_page(
                "Invalid Sign-in Callback",
                "The sign-in callback query could not be parsed. You may retry sign-in from Merry.",
            );
            let _ = write_response(
                &mut stream,
                "400 Bad Request",
                "text/html; charset=utf-8",
                &body,
            )
            .await;
            return None;
        }
    };

    // Always validate `state` before inspecting `error` or `code`.
    if params.state.as_deref() != Some(expected_state) {
        let body = render_html_page(
            "Sign-in State Mismatch",
            "This callback does not match the active Merry sign-in session. Return to Merry and try again.",
        );
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &body,
        )
        .await;
        return None;
    }

    let (status, body) = if let Some(error_code) = params.error.as_deref() {
        let detail = params
            .error_description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("Authorization was declined.");
        let safe_message = format!(
            "ChatGPT sign-in did not complete ({}): {}",
            html_escape(error_code),
            html_escape(detail)
        );
        (
            "200 OK",
            render_html_page("ChatGPT Sign-in Cancelled", &safe_message),
        )
    } else if params.code.as_deref().is_none_or(|c| c.trim().is_empty()) {
        (
            "400 Bad Request",
            render_html_page(
                "Invalid Sign-in Callback",
                "The sign-in callback is missing an authorization code. Return to Merry and try again.",
            ),
        )
    } else {
        (
            "200 OK",
            render_html_page(
                "Signed in to Merry",
                "Authentication callback received. You can close this tab and return to Merry.",
            ),
        )
    };

    let _ = write_response(&mut stream, status, "text/html; charset=utf-8", &body).await;
    Some(params)
}

async fn read_http_headers(stream: &mut TcpStream) -> io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + CONNECTION_READ_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let read = match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Ok(None),
        };
        if read == 0 {
            return Ok(None);
        }
        if buf.len().saturating_add(read) > MAX_REQUEST_HEADER_BYTES {
            let _ = write_response(
                stream,
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "Request headers too large.\n",
            )
            .await;
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_text = String::from_utf8_lossy(&buf[..pos]).into_owned();
            return Ok(Some(header_text));
        }
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n\r\n\
         {body}",
        body.len()
    );
    let write_fut = async {
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await?;
        let _ = stream.shutdown().await;
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), write_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "loopback response write timed out"))?
}

fn render_html_page(title: &str, body_html_safe: &str) -> String {
    let escaped_title = html_escape(title);
    format!(
        "<!DOCTYPE html>\
<html lang=\"en\">\
<head>\
<meta charset=\"utf-8\">\
<meta name=\"referrer\" content=\"no-referrer\">\
<link rel=\"icon\" href=\"{FAVICON_DATA_URI}\">\
<title>{escaped_title}</title>\
<style>body{{font-family:system-ui,-apple-system,sans-serif;background:#0f172a;color:#f8fafc;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}main{{max-width:32rem;padding:2rem;border-radius:12px;background:#1e293b;box-shadow:0 12px 32px rgba(0,0,0,.35);}}h1{{margin:0 0 .75rem;font-size:1.25rem;}}p{{margin:0;line-height:1.5;color:#cbd5e1;}}</style>\
</head>\
<body>\
<main><h1>{escaped_title}</h1><p>{body_html_safe}</p></main>\
<script>history.replaceState({{}}, document.title, '{CALLBACK_PATH}');</script>\
</body>\
</html>"
    )
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            ch if ch.is_control() => {}
            other => out.push(other),
        }
    }
    out
}
