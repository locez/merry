//! Async Chrome DevTools Protocol (CDP) JSON-RPC client and telemetry ring buffers.

use super::ws::{WsMessage, WsReader, WsWriter};
use crate::ssrf::{check_ssrf_url, check_ssrf_url_static, validate_browser_data_url};
use merry_runtime::{LivePolicyHandle, NetworkAccessDecision, normalize_network_domain};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use url::Url;

const MAX_CONSOLE_ENTRIES: usize = 200;
const MAX_NETWORK_ENTRIES: usize = 200;
const FETCH_PAUSE_QUEUE_CAPACITY: usize = 256;
const FETCH_SSRF_DNS_TIMEOUT: Duration = Duration::from_secs(5);

type CdpPending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Recorded browser console message or uncaught exception.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConsoleEntry {
    pub(crate) level: String,
    pub(crate) text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) line: Option<u64>,
}

/// Recorded browser network request lifecycle entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NetworkEntry {
    pub(crate) request_id: String,
    pub(crate) method: String,
    pub(crate) url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resource_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_headers: Option<Value>,
    pub(crate) finished: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) encoded_data_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error_text: Option<String>,
}

#[derive(Default)]
struct TelemetryState {
    console: VecDeque<ConsoleEntry>,
    network_order: VecDeque<String>,
    network_entries: HashMap<String, NetworkEntry>,
}

impl TelemetryState {
    fn push_console(&mut self, entry: ConsoleEntry) {
        if self.console.len() >= MAX_CONSOLE_ENTRIES {
            self.console.pop_front();
        }
        self.console.push_back(entry);
    }

    fn upsert_network_request(
        &mut self,
        request_id: String,
        method: String,
        url: String,
        resource_type: Option<String>,
    ) {
        if !self.network_entries.contains_key(&request_id) {
            if self.network_order.len() >= MAX_NETWORK_ENTRIES
                && let Some(evicted) = self.network_order.pop_front()
            {
                self.network_entries.remove(&evicted);
            }
            self.network_order.push_back(request_id.clone());
        }
        self.network_entries.insert(
            request_id.clone(),
            NetworkEntry {
                request_id,
                method,
                url,
                resource_type,
                status: None,
                status_text: None,
                mime_type: None,
                response_headers: None,
                finished: false,
                encoded_data_length: None,
                error_text: None,
            },
        );
    }

    fn update_network_response(
        &mut self,
        request_id: &str,
        status: u16,
        status_text: Option<String>,
        mime_type: Option<String>,
        headers: Option<Value>,
        resource_type: Option<String>,
    ) {
        if let Some(entry) = self.network_entries.get_mut(request_id) {
            entry.status = Some(status);
            entry.status_text = status_text;
            entry.mime_type = mime_type;
            entry.response_headers = headers;
            if entry.resource_type.is_none() {
                entry.resource_type = resource_type;
            }
        }
    }

    fn finish_network_request(&mut self, request_id: &str, encoded_data_length: Option<u64>) {
        if let Some(entry) = self.network_entries.get_mut(request_id) {
            entry.finished = true;
            entry.encoded_data_length = encoded_data_length;
        }
    }

    fn fail_network_request(&mut self, request_id: &str, error_text: Option<String>) {
        if let Some(entry) = self.network_entries.get_mut(request_id) {
            entry.finished = true;
            entry.error_text = error_text.or_else(|| Some("request failed".to_owned()));
        }
    }
}

enum OutgoingCommand {
    Text(String),
    Pong(Vec<u8>),
    Close,
}

/// Reason a browser document navigation or redirect was intercepted by CDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BlockedNavigationReason {
    /// Blocked by unbypassable SSRF or `data:` validation.
    Ssrf(String),
    /// Hard-denied by configured `network = "deny"` or `allow_local = false`.
    NetworkDenied(String),
    /// Redirected/navigated to an unapproved external domain requiring approval.
    RequireReview { host: String },
}

/// Captured intercepted document navigation/redirect reported back to `browser_tab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedNavigation {
    pub(crate) url: String,
    pub(crate) reason: BlockedNavigationReason,
}

/// Shared network admission guard installed on a [`CdpSession`] to inspect
/// `Fetch.requestPaused` events for SSRF and domain consistency.
#[derive(Clone)]
pub(crate) struct CdpNetworkGuard {
    pub(crate) allow_local: bool,
    pub(crate) live_network_policy: Option<LivePolicyHandle>,
    pub(crate) once_domains: Arc<Mutex<Vec<String>>>,
    pub(crate) active_authorized_host: Arc<Mutex<Option<String>>>,
}

/// Evaluates network host admission for an already-open tab, treating the tab's
/// `active_authorized_host` (if matching `raw_host`) as an active once-grant
/// while still enforcing live `CapabilityPolicy::Deny` floors.
pub(crate) fn evaluate_network_host_with_active_tab(
    policy: &LivePolicyHandle,
    raw_host: &str,
    once_domains: &[String],
    active_authorized_host: Option<&str>,
) -> NetworkAccessDecision {
    if let Some(active) = active_authorized_host
        && normalize_network_domain(raw_host).as_deref() == Some(active)
    {
        let active_once = [active.to_owned()];
        return policy.evaluate_network_host(raw_host, &active_once);
    }
    policy.evaluate_network_host(raw_host, once_domains)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchRequestPausedParams {
    #[serde(deserialize_with = "deserialize_lenient_string")]
    request_id: String,
    request: CdpRequestPayload,
    #[serde(default)]
    resource_type: Option<String>,
}

/// Active multiplexed CDP session.
pub(crate) struct CdpSession {
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    outgoing_tx: mpsc::Sender<OutgoingCommand>,
    pending: CdpPending,
    telemetry: Arc<Mutex<TelemetryState>>,
    blocked_navigation: Arc<Mutex<Option<BlockedNavigation>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl CdpSession {
    /// Starts the CDP multiplex tasks over an established WebSocket connection.
    #[cfg(test)]
    pub(crate) fn from_ws<R, W>(ws_reader: WsReader<R>, ws_writer: WsWriter<W>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_ws_with_guard(ws_reader, ws_writer, None)
    }

    /// Starts the CDP multiplex tasks with an optional async `Fetch.requestPaused`
    /// network/SSRF guard.
    pub(crate) fn from_ws_with_guard<R, W>(
        mut ws_reader: WsReader<R>,
        mut ws_writer: WsWriter<W>,
        network_guard: Option<CdpNetworkGuard>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<OutgoingCommand>(64);
        let next_id = Arc::new(AtomicU64::new(1));
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let telemetry = Arc::new(Mutex::new(TelemetryState::default()));
        let blocked_navigation = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::with_capacity(3);

        let writer_closed = Arc::clone(&closed);
        let writer_handle = tokio::spawn(async move {
            while let Some(cmd) = outgoing_rx.recv().await {
                match cmd {
                    OutgoingCommand::Text(payload) => {
                        if ws_writer.send_text(&payload).await.is_err() {
                            break;
                        }
                    }
                    OutgoingCommand::Pong(payload) => {
                        if ws_writer.send_pong(&payload).await.is_err() {
                            break;
                        }
                    }
                    OutgoingCommand::Close => {
                        let _ = ws_writer.send_close().await;
                        break;
                    }
                }
            }
            writer_closed.store(true, Ordering::SeqCst);
        });
        tasks.push(writer_handle);

        let fetch_tx = if let Some(guard) = network_guard {
            let (tx, mut rx) =
                mpsc::channel::<FetchRequestPausedParams>(FETCH_PAUSE_QUEUE_CAPACITY);
            let worker_outgoing = outgoing_tx.clone();
            let worker_next_id = Arc::clone(&next_id);
            let worker_blocked = Arc::clone(&blocked_navigation);
            let worker_handle = tokio::spawn(async move {
                while let Some(paused) = rx.recv().await {
                    handle_paused_fetch_request(
                        paused,
                        &guard,
                        &worker_outgoing,
                        &worker_next_id,
                        &worker_blocked,
                    )
                    .await;
                }
            });
            tasks.push(worker_handle);
            Some(tx)
        } else {
            None
        };

        let reader_pending = Arc::clone(&pending);
        let reader_telemetry = Arc::clone(&telemetry);
        let reader_closed = Arc::clone(&closed);
        let reader_outgoing = outgoing_tx.clone();
        let reader_next_id = Arc::clone(&next_id);
        let reader_handle = tokio::spawn(async move {
            loop {
                match ws_reader.next_message().await {
                    Ok(WsMessage::Text(text)) => {
                        handle_cdp_message(
                            &text,
                            &reader_pending,
                            &reader_telemetry,
                            fetch_tx.as_ref(),
                            &reader_outgoing,
                            &reader_next_id,
                        );
                    }
                    Ok(WsMessage::Ping(payload)) => {
                        let _ = reader_outgoing.try_send(OutgoingCommand::Pong(payload));
                    }
                    Ok(WsMessage::Close) | Err(_) => break,
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            let _ = reader_outgoing.try_send(OutgoingCommand::Close);
            let mut pending_map = reader_pending
                .lock()
                .expect("CDP pending map lock poisoned");
            for (_, tx) in pending_map.drain() {
                let _ = tx.send(Err("CDP WebSocket connection closed".to_owned()));
            }
        });
        tasks.push(reader_handle);

        Self {
            next_id,
            closed,
            outgoing_tx,
            pending,
            telemetry,
            blocked_navigation,
            tasks,
        }
    }

    /// Takes the latest blocked document navigation/redirect recorded by the
    /// `Fetch.requestPaused` guard, if any.
    pub(crate) fn take_blocked_navigation(&self) -> Option<BlockedNavigation> {
        self.blocked_navigation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Clears any previously recorded blocked navigation before a new action.
    pub(crate) fn clear_blocked_navigation(&self) {
        *self
            .blocked_navigation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Sends one CDP command and awaits its JSON-RPC result or error.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err("CDP session is closed".to_owned());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| format!("failed to encode CDP request {method}: {e}"))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().expect("CDP pending lock poisoned");
            map.insert(id, tx);
        }

        if self
            .outgoing_tx
            .send(OutgoingCommand::Text(payload))
            .await
            .is_err()
        {
            let mut map = self.pending.lock().expect("CDP pending lock poisoned");
            map.remove(&id);
            return Err("CDP WebSocket writer closed before sending request".to_owned());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("CDP response channel dropped for {method}")),
            Err(_) => {
                let mut map = self.pending.lock().expect("CDP pending lock poisoned");
                map.remove(&id);
                Err(format!("CDP call {method} timed out after {timeout:?}"))
            }
        }
    }

    /// Returns buffered console entries, optionally draining them.
    pub(crate) fn console_entries(&self, clear: bool) -> Vec<ConsoleEntry> {
        let mut telemetry = self.telemetry.lock().expect("telemetry lock poisoned");
        let entries: Vec<_> = telemetry.console.iter().cloned().collect();
        if clear {
            telemetry.console.clear();
        }
        entries
    }

    /// Returns captured network requests in chronological order.
    pub(crate) fn network_entries(&self, clear: bool) -> Vec<NetworkEntry> {
        let mut telemetry = self.telemetry.lock().expect("telemetry lock poisoned");
        let entries = telemetry
            .network_order
            .iter()
            .filter_map(|id| telemetry.network_entries.get(id).cloned())
            .collect();
        if clear {
            telemetry.network_order.clear();
            telemetry.network_entries.clear();
        }
        entries
    }

    /// Looks up a single captured network entry by its lenient request ID.
    pub(crate) fn network_entry(&self, request_id: &str) -> Option<NetworkEntry> {
        let telemetry = self.telemetry.lock().expect("telemetry lock poisoned");
        telemetry.network_entries.get(request_id).cloned()
    }

    /// Closes the CDP WebSocket and shuts down background tasks.
    pub(crate) async fn close(mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.outgoing_tx.send(OutgoingCommand::Close).await;
        for handle in self.tasks.drain(..) {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.outgoing_tx.try_send(OutgoingCommand::Close);
        for handle in &self.tasks {
            handle.abort();
        }
    }
}

#[derive(Deserialize)]
struct CdpInbound {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<CdpRpcError>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Deserialize)]
struct CdpRpcError {
    code: i64,
    message: String,
}

fn handle_cdp_message(
    raw: &str,
    pending: &CdpPending,
    telemetry: &Arc<Mutex<TelemetryState>>,
    fetch_tx: Option<&mpsc::Sender<FetchRequestPausedParams>>,
    outgoing: &mpsc::Sender<OutgoingCommand>,
    next_id: &AtomicU64,
) {
    let Ok(msg) = serde_json::from_str::<CdpInbound>(raw) else {
        return;
    };

    if let Some(id) = msg.id {
        let tx = {
            let mut map = pending.lock().expect("CDP pending lock poisoned");
            map.remove(&id)
        };
        if let Some(tx) = tx {
            let outcome = if let Some(err) = msg.error {
                Err(format!("CDP error {}: {}", err.code, err.message))
            } else {
                Ok(msg.result.unwrap_or(Value::Null))
            };
            let _ = tx.send(outcome);
        }
        return;
    }

    if let (Some(method), Some(params)) = (msg.method, msg.params) {
        if method == "Fetch.requestPaused"
            && let Some(tx) = fetch_tx
        {
            match serde_json::from_value::<FetchRequestPausedParams>(params.clone()) {
                Ok(paused) => {
                    if let Err(err) = tx.try_send(paused) {
                        let dropped = match err {
                            mpsc::error::TrySendError::Full(paused)
                            | mpsc::error::TrySendError::Closed(paused) => paused,
                        };
                        let cmd = fetch_fail_request_command(next_id, &dropped.request_id);
                        let _ = outgoing.try_send(OutgoingCommand::Text(cmd));
                    }
                }
                Err(_) => {
                    // Fail closed without stalling Chromium when a paused event
                    // carries an unexpected shape.
                    if let Some(request_id) = extract_lenient_request_id(&params) {
                        let cmd = fetch_fail_request_command(next_id, &request_id);
                        let _ = outgoing.try_send(OutgoingCommand::Text(cmd));
                    }
                }
            }
            return;
        }
        record_cdp_event(&method, params, telemetry);
    }
}

fn fetch_fail_request_command(next_id: &AtomicU64, request_id: &str) -> String {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    json!({
        "id": id,
        "method": "Fetch.failRequest",
        "params": {
            "requestId": request_id,
            "errorReason": "BlockedByClient",
        },
    })
    .to_string()
}

fn extract_lenient_request_id(params: &Value) -> Option<String> {
    match params.get("requestId")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

async fn handle_paused_fetch_request(
    paused: FetchRequestPausedParams,
    guard: &CdpNetworkGuard,
    outgoing: &mpsc::Sender<OutgoingCommand>,
    next_id: &AtomicU64,
    blocked_navigation: &Arc<Mutex<Option<BlockedNavigation>>>,
) {
    let is_document = paused
        .resource_type
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("document"));
    let url_str = paused.request.url.trim();

    let block_reason = evaluate_cdp_fetch_url(url_str, is_document, guard).await;
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let command = match block_reason {
        None => json!({
            "id": id,
            "method": "Fetch.continueRequest",
            "params": { "requestId": paused.request_id },
        }),
        Some(reason) => {
            if is_document {
                let mut slot = blocked_navigation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(BlockedNavigation {
                        url: url_str.to_owned(),
                        reason,
                    });
                }
            }
            json!({
                "id": id,
                "method": "Fetch.failRequest",
                "params": {
                    "requestId": paused.request_id,
                    "errorReason": "BlockedByClient",
                },
            })
        }
    };
    let _ = outgoing
        .send(OutgoingCommand::Text(command.to_string()))
        .await;
}

async fn evaluate_cdp_fetch_url(
    raw_url: &str,
    is_document: bool,
    guard: &CdpNetworkGuard,
) -> Option<BlockedNavigationReason> {
    if raw_url.eq_ignore_ascii_case("about:blank") || raw_url.eq_ignore_ascii_case("about:srcdoc") {
        return None;
    }
    let parsed = match Url::parse(raw_url) {
        Ok(url) => url,
        Err(error) => {
            return Some(BlockedNavigationReason::Ssrf(format!(
                "invalid browser request URL {raw_url:?}: {error}"
            )));
        }
    };
    let effective_allow_local = guard.allow_local
        && guard
            .live_network_policy
            .as_ref()
            .is_none_or(LivePolicyHandle::network_allow_local);

    if parsed.scheme() == "data" {
        if let Err(reason) = validate_browser_data_url(raw_url) {
            return Some(BlockedNavigationReason::Ssrf(reason));
        }
        if !effective_allow_local {
            return Some(BlockedNavigationReason::NetworkDenied(
                "local browser data: documents are disabled by browser.allow_local".to_owned(),
            ));
        }
        return None;
    }

    if let Err(reason) = check_ssrf_url_static(&parsed, effective_allow_local) {
        return Some(BlockedNavigationReason::Ssrf(reason));
    }

    if let Some(raw_host) = parsed.host_str()
        && let Some(blocked) = evaluate_cdp_fetch_policy(raw_host, is_document, guard)
    {
        return Some(blocked);
    }

    match tokio::time::timeout(
        FETCH_SSRF_DNS_TIMEOUT,
        check_ssrf_url(&parsed, effective_allow_local),
    )
    .await
    {
        Ok(Ok(_)) => None,
        Ok(Err(reason)) => Some(BlockedNavigationReason::Ssrf(reason)),
        Err(_) => Some(BlockedNavigationReason::Ssrf(format!(
            "DNS resolution timed out during SSRF validation for {raw_url:?}"
        ))),
    }
}

fn evaluate_cdp_fetch_policy(
    raw_host: &str,
    is_document: bool,
    guard: &CdpNetworkGuard,
) -> Option<BlockedNavigationReason> {
    let policy = guard.live_network_policy.as_ref()?;
    let once_domains = guard
        .once_domains
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let active_authorized_host = guard
        .active_authorized_host
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match evaluate_network_host_with_active_tab(
        policy,
        raw_host,
        &once_domains,
        active_authorized_host.as_deref(),
    ) {
        NetworkAccessDecision::Allow => None,
        NetworkAccessDecision::Deny => Some(BlockedNavigationReason::NetworkDenied(format!(
            "outbound browser navigation to {raw_host:?} is denied by current network policy"
        ))),
        NetworkAccessDecision::RequireReview => {
            // By design, under `network = "ask"` only top-level `Document`
            // navigations/redirects require domain approval; subresources
            // on an already-authorized page proceed after passing SSRF and
            // explicit `network = "deny"` floors to avoid CDN prompt fatigue.
            if is_document {
                let host =
                    normalize_network_domain(raw_host).unwrap_or_else(|| raw_host.to_owned());
                Some(BlockedNavigationReason::RequireReview { host })
            } else {
                None
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleApiCalledParams {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    args: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExceptionThrownParams {
    exception_details: ExceptionDetails,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExceptionDetails {
    text: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    line_number: Option<u64>,
    #[serde(default)]
    exception: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestWillBeSentParams {
    #[serde(deserialize_with = "deserialize_lenient_string")]
    request_id: String,
    request: CdpRequestPayload,
    #[serde(rename = "type", default)]
    resource_type: Option<String>,
}

#[derive(Deserialize)]
struct CdpRequestPayload {
    #[serde(default)]
    method: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResponseReceivedParams {
    #[serde(deserialize_with = "deserialize_lenient_string")]
    request_id: String,
    response: CdpResponsePayload,
    #[serde(rename = "type", default)]
    resource_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpResponsePayload {
    status: u16,
    #[serde(default)]
    status_text: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    headers: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadingFinishedParams {
    #[serde(deserialize_with = "deserialize_lenient_string")]
    request_id: String,
    #[serde(default)]
    encoded_data_length: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadingFailedParams {
    #[serde(deserialize_with = "deserialize_lenient_string")]
    request_id: String,
    #[serde(default)]
    error_text: Option<String>,
}

fn record_cdp_event(method: &str, params: Value, telemetry: &Arc<Mutex<TelemetryState>>) {
    match method {
        "Runtime.consoleAPICalled" => {
            if let Ok(parsed) = serde_json::from_value::<ConsoleApiCalledParams>(params) {
                let text = parsed
                    .args
                    .iter()
                    .map(|arg| {
                        arg.get("value")
                            .or_else(|| arg.get("description"))
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_else(|| arg.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.push_console(ConsoleEntry {
                    level: parsed.kind.unwrap_or_else(|| "log".to_owned()),
                    text,
                    source_url: None,
                    line: None,
                });
            }
        }
        "Runtime.exceptionThrown" => {
            if let Ok(parsed) = serde_json::from_value::<ExceptionThrownParams>(params) {
                let detail = parsed.exception_details;
                let extra = detail
                    .exception
                    .as_ref()
                    .and_then(|v| v.get("description"))
                    .and_then(Value::as_str);
                let text = match extra {
                    Some(desc) => format!("{}: {desc}", detail.text),
                    None => detail.text,
                };
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.push_console(ConsoleEntry {
                    level: "exception".to_owned(),
                    text,
                    source_url: detail.url,
                    line: detail.line_number,
                });
            }
        }
        "Network.requestWillBeSent" => {
            if let Ok(parsed) = serde_json::from_value::<RequestWillBeSentParams>(params) {
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.upsert_network_request(
                    parsed.request_id,
                    parsed.request.method,
                    parsed.request.url,
                    parsed.resource_type,
                );
            }
        }
        "Network.responseReceived" => {
            if let Ok(parsed) = serde_json::from_value::<ResponseReceivedParams>(params) {
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.update_network_response(
                    &parsed.request_id,
                    parsed.response.status,
                    parsed.response.status_text,
                    parsed.response.mime_type,
                    parsed.response.headers,
                    parsed.resource_type,
                );
            }
        }
        "Network.loadingFinished" => {
            if let Ok(parsed) = serde_json::from_value::<LoadingFinishedParams>(params) {
                let bytes = parsed
                    .encoded_data_length
                    .filter(|n| *n >= 0.0)
                    .map(|n| n as u64);
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.finish_network_request(&parsed.request_id, bytes);
            }
        }
        "Network.loadingFailed" => {
            if let Ok(parsed) = serde_json::from_value::<LoadingFailedParams>(params) {
                let mut state = telemetry.lock().expect("telemetry lock poisoned");
                state.fail_network_request(&parsed.request_id, parsed.error_text);
            }
        }
        _ => {}
    }
}

/// Deserializes CDP IDs whether emitted as JSON strings (`"62576.34"`) or numbers (`62576.34`).
pub(crate) fn deserialize_lenient_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected string or number for CDP identifier, got {other}"
        ))),
    }
}

/// Optional variant of [`deserialize_lenient_string`].
pub(crate) fn deserialize_lenient_opt_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected string or number for CDP identifier, got {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_string_deserializes_strings_and_numbers() {
        #[derive(Deserialize)]
        struct Sample {
            #[serde(deserialize_with = "deserialize_lenient_string")]
            request_id: String,
        }

        let str_id: Sample =
            serde_json::from_str(r#"{"request_id":"62576.34"}"#).expect("string id parses");
        assert_eq!(str_id.request_id, "62576.34");

        let num_id: Sample =
            serde_json::from_str(r#"{"request_id":62576.34}"#).expect("float id parses");
        assert_eq!(num_id.request_id, "62576.34");

        let int_id: Sample = serde_json::from_str(r#"{"request_id":42}"#).expect("int id parses");
        assert_eq!(int_id.request_id, "42");
    }

    #[test]
    fn cdp_fetch_policy_respects_active_authorized_host_and_deny_floor() {
        use merry_core::CapabilityPolicy;
        use merry_runtime::{LivePolicyBaseline, NetworkAccessPolicy};

        let policy =
            LivePolicyHandle::for_network(NetworkAccessPolicy::new(CapabilityPolicy::Ask, true));
        let active_host = Arc::new(Mutex::new(Some("docs.example.com".to_owned())));
        let guard = CdpNetworkGuard {
            allow_local: true,
            live_network_policy: Some(policy.clone()),
            once_domains: Arc::new(Mutex::new(Vec::new())),
            active_authorized_host: Arc::clone(&active_host),
        };

        // Same-host Document (e.g. async same-origin iframe or in-page link) is allowed.
        assert_eq!(
            evaluate_cdp_fetch_policy("DOCS.EXAMPLE.COM", true, &guard),
            None
        );
        // Cross-host Document still requires domain review.
        assert_eq!(
            evaluate_cdp_fetch_policy("evil.example.com", true, &guard),
            Some(BlockedNavigationReason::RequireReview {
                host: "evil.example.com".to_owned(),
            })
        );
        // Hot-switching network policy to Deny overrides active_authorized_host.
        policy.replace_baseline(LivePolicyBaseline::new(
            false,
            None,
            Vec::new(),
            NetworkAccessPolicy::new(CapabilityPolicy::Deny, true),
        ));
        assert!(matches!(
            evaluate_cdp_fetch_policy("docs.example.com", true, &guard),
            Some(BlockedNavigationReason::NetworkDenied(_))
        ));
        assert!(matches!(
            evaluate_cdp_fetch_policy("docs.example.com", false, &guard),
            Some(BlockedNavigationReason::NetworkDenied(_))
        ));
        // Clearing active_authorized_host restores Ask review for docs.example.com.
        policy.replace_baseline(LivePolicyBaseline::new(
            false,
            None,
            Vec::new(),
            NetworkAccessPolicy::new(CapabilityPolicy::Ask, true),
        ));
        *active_host.lock().expect("lock") = None;
        assert_eq!(
            evaluate_cdp_fetch_policy("docs.example.com", true, &guard),
            Some(BlockedNavigationReason::RequireReview {
                host: "docs.example.com".to_owned(),
            })
        );
    }
}
