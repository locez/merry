//! Interactive headless browser tab tool over Chrome DevTools Protocol.

use super::{
    admission::{
        BrowserUrlAdmissionContext, BrowserUrlAdmissionError, evaluate_browser_url_admission,
    },
    cdp::{BlockedNavigation, BlockedNavigationReason, CdpSession},
    session::BrowserSessionManager,
};
use crate::errors::{
    network_domain_permission_required, simple_tool_failed, simple_tool_failed_with_diagnostic,
};
use crate::read::image::{
    MAX_EMBEDDED_IMAGE_DIMENSION, MAX_EMBEDDED_IMAGE_PIXELS, MAX_EMBEDDED_IMAGE_PNG_BYTES,
    normalize_encoded_image,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use merry_core::PendingToolCall;
use merry_runtime::{
    RegisteredTool, ToolActionKind, ToolBuildError, ToolExecutionContext, ToolExecutionError,
    ToolExecutionOutcome, ToolExecutor, ToolExecutorFuture, UntrustedFence, UserMediaInput,
    fence_untrusted_text, normalize_network_domain,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{future::Future, sync::Arc, time::Duration};
use url::Url;

/// Registered tool name for interactive CDP browser inspection and actions.
pub const BROWSER_TAB_TOOL: &str = "browser_tab";

const SNAPSHOT_JS: &str = r##"(() => {
  const title = document.title || "";
  const url = window.location.href || "";
  const text = ((document.body && (document.body.innerText || document.body.textContent)) || "")
    .replace(/\s+\n/g, "\n")
    .trim()
    .slice(0, 6000);
  const items = Array.from(document.querySelectorAll("a[href],button,input,select,textarea,[role='button']"))
    .slice(0, 60)
    .map((el, i) => {
      const tag = el.tagName.toLowerCase();
      const id = el.id ? "#" + el.id : "";
      const name = el.getAttribute("name") ? `[name="${el.getAttribute("name")}"]` : "";
      const role = el.getAttribute("role") || "";
      const label = (el.innerText || el.value || el.getAttribute("aria-label") || el.getAttribute("placeholder") || "")
        .replace(/\s+/g, " ")
        .trim()
        .slice(0, 80);
      const selector = id || (tag + name) || tag;
      return { index: i, tag, selector, role, label, disabled: Boolean(el.disabled) };
    });
  return { url, title, text, interactive_elements: items };
})()"##;

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum BrowserTabAction {
    Open,
    Navigate,
    Click,
    Fill,
    Press,
    Evaluate,
    Snapshot,
    Console,
    Resize,
    Close,
}

#[merry_tools_macros::tool(
    crate = "crate",
    name = "browser_tab",
    description = "Control one session-scoped headless Chromium tab for live UI verification. open and navigate take an http(s) URL or a self-contained data:text/html or data:text/plain document, then click, fill, press, evaluate, snapshot (DOM plus PNG), console, resize, or close. A failed open does not start a session; click, snapshot, console, and network inspection require a successful open first. Click and fill take a CSS selector from the latest snapshot. Do not trigger alert, confirm, or prompt."
)]
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BrowserTabInput {
    #[schemars(description = "Action to perform on the session browser tab.")]
    action: BrowserTabAction,
    #[serde(default)]
    #[schemars(
        description = "http(s) URL, or a data:text/html / data:text/plain document, for open and navigate. Open only the URL the user named."
    )]
    url: Option<String>,
    #[serde(default)]
    #[schemars(description = "CSS selector for click, fill, or optional press focus.")]
    selector: Option<String>,
    #[serde(default)]
    #[schemars(description = "Text value to fill into the selected input/textarea.")]
    text: Option<String>,
    #[serde(default)]
    #[schemars(description = "Keyboard key name for press (e.g. Enter, Escape, Tab).")]
    key: Option<String>,
    #[serde(default)]
    #[schemars(description = "JavaScript expression to evaluate for evaluate.")]
    expression: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Viewport width in pixels for resize.",
        range(min = 100, max = 4096)
    )]
    width: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Viewport height in pixels for resize.",
        range(min = 100, max = 4096)
    )]
    height: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Whether to clear buffered console entries when reading console.")]
    clear: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Optional console level filter (log, warning, error, exception).")]
    level: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "For snapshot, whether to attach a visual PNG screenshot (default true)."
    )]
    include_screenshot: Option<bool>,
}

/// Interactive headless browser tab tool backed by [`BrowserSessionManager`].
#[derive(Debug, Clone)]
pub struct BrowserTabTool {
    manager: Arc<BrowserSessionManager>,
}

impl BrowserTabTool {
    /// Creates a `browser_tab` tool backed by the shared session manager.
    #[must_use]
    pub fn new(manager: Arc<BrowserSessionManager>) -> Self {
        Self { manager }
    }

    /// Converts this tool into a registered runtime tool.
    pub fn into_registered_tool(self) -> Result<RegisteredTool, ToolBuildError> {
        let spec = BrowserTabInput::tool_spec()?;
        Ok(
            RegisteredTool::new(spec, Arc::new(self), ToolActionKind::Network)
                .with_permissioned_network_lane(),
        )
    }
}

impl ToolExecutor for BrowserTabTool {
    fn execute<'a>(
        &'a self,
        call: PendingToolCall,
        context: ToolExecutionContext,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            if context.cancellation_token().is_cancelled() {
                return Err(ToolExecutionError::Cancelled);
            }
            let input: BrowserTabInput = match call.arguments().deserialize_as() {
                Ok(input) => input,
                Err(error) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_invalid_arguments",
                        format!("invalid browser_tab arguments: {error}"),
                        None,
                    ));
                }
            };
            let cancel = context.cancellation_token();
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(ToolExecutionError::Cancelled),
                result = execute_tab_action(&self.manager, input, context.approved_network_domains(), cancel) => result,
            }
        })
    }
}

async fn execute_tab_action(
    manager: &BrowserSessionManager,
    input: BrowserTabInput,
    approved_once_domains: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    let timeout = manager.config().default_timeout;
    match input.action {
        BrowserTabAction::Close => {
            let was_open = manager.close().await;
            let summary = if was_open {
                "Browser session closed.".to_owned()
            } else {
                "No browser session was active.".to_owned()
            };
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({ "ok": true, "closed": was_open }).to_string(),
            )
            .with_model_text(summary))
        }
        BrowserTabAction::Open | BrowserTabAction::Navigate => {
            let Some(raw_url) = input
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`url` is required for open/navigate",
                    None,
                ));
            };
            let parsed = match Url::parse(raw_url) {
                Ok(u) => u,
                Err(e) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_invalid_url",
                        format!("invalid URL {raw_url:?}: {e}"),
                        None,
                    ));
                }
            };
            let admission_ctx = BrowserUrlAdmissionContext {
                allow_local: manager.config().allow_local,
                live_network_policy: manager.config().live_network_policy.as_ref(),
                once_domains: approved_once_domains,
                active_authorized_host: None,
                is_document: true,
                skip_dns_on_active_host: false,
                dns_timeout: None,
                deny_subject: "outbound browser access",
            };
            if let Err(err) = evaluate_browser_url_admission(&parsed, raw_url, &admission_ctx).await
            {
                return admission_error_to_result(err, parsed.as_str(), None);
            }
            let navigation_url = if parsed.scheme() == "data" {
                raw_url.to_owned()
            } else {
                parsed.as_str().to_owned()
            };
            let _once_scope = manager.scope_once_domains(approved_once_domains);
            let cdp = match manager.session(true).await {
                Ok(cdp) => cdp,
                Err(e) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_unavailable",
                        e,
                        None,
                    ));
                }
            };
            cdp.clear_blocked_navigation();
            // Clear the previous page's active-tab host grant before starting
            // an explicit navigation so redirects cannot ride on stale state.
            manager.set_active_authorized_host(None);
            if let Err(e) = cdp
                .call("Page.navigate", json!({ "url": navigation_url }), timeout)
                .await
            {
                if let Some(blocked) = cdp.take_blocked_navigation() {
                    return handle_blocked_navigation(manager, &cdp, timeout, blocked).await;
                }
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_navigation_failed",
                    e,
                    None,
                ));
            }
            let _ = wait_for_document_ready(&cdp, timeout).await;
            if let Some(blocked) = cdp.take_blocked_navigation() {
                return handle_blocked_navigation(manager, &cdp, timeout, blocked).await;
            }
            let meta = eval_value(
                &cdp,
                "({ url: window.location.href, title: document.title || '' })",
                timeout,
            )
            .await;
            let url_now = meta
                .as_ref()
                .ok()
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
                .unwrap_or(parsed.as_str())
                .to_owned();
            // Post-navigation SSRF + domain-consistency check catches server
            // redirects and client-side location changes even when CDP Fetch
            // interception did not fire.
            if let Some(redirect_result) = verify_page_url(
                manager,
                &cdp,
                timeout,
                &url_now,
                approved_once_domains,
                Some(&parsed),
            )
            .await
            {
                return redirect_result;
            }
            let authorized_host = Url::parse(url_now.trim())
                .ok()
                .and_then(|u| u.host_str().and_then(normalize_network_domain));
            manager.set_active_authorized_host(authorized_host);
            let title_now = meta
                .as_ref()
                .ok()
                .and_then(|v| v.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let model_text = if title_now.is_empty() {
                format!("Navigated to {url_now}")
            } else {
                format!(
                    "Navigated to {url_now}\nTitle:\n{}",
                    fence_untrusted_text("browser_tab:title", &title_now)
                )
            };
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({ "ok": true, "action": "navigate", "url": url_now, "title": title_now })
                    .to_string(),
            )
            .with_model_text(model_text))
        }
        BrowserTabAction::Click => {
            let Some(selector) = input.selector.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`selector` is required for click",
                    None,
                ));
            };
            let selector_json = serde_json::to_string(selector).expect("string serializes");
            let js = format!(
                r#"(() => {{
                  const el = document.querySelector({selector_json});
                  if (!el) return {{ found: false }};
                  el.scrollIntoView({{ block: 'center', inline: 'center' }});
                  el.click();
                  return {{ found: true, tag: el.tagName.toLowerCase(), text: (el.innerText || '').trim().slice(0, 80) }};
                }})()"#
            );
            run_in_active_tab(manager, approved_once_domains, timeout, |cdp| async move {
                match eval_value(&cdp, &js, timeout).await {
                    Ok(v) if v.get("found") == Some(&Value::Bool(true)) => {
                        ToolExecutionOutcome::succeeded_json(
                            json!({ "ok": true, "action": "click", "selector": selector, "element": v })
                                .to_string(),
                        )
                        .with_model_text(format!("Clicked element matching `{selector}`."))
                    }
                    Ok(_) => simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_selector_not_found",
                        format!("No element matched selector `{selector}`"),
                        None,
                    ),
                    Err(e) => {
                        simple_tool_failed(BROWSER_TAB_TOOL, "browser_tab_click_failed", e, None)
                    }
                }
            })
            .await
        }
        BrowserTabAction::Fill => {
            let Some(selector) = input.selector.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`selector` is required for fill",
                    None,
                ));
            };
            let Some(text) = input.text.as_deref() else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`text` is required for fill",
                    None,
                ));
            };
            let sel_json = serde_json::to_string(selector).expect("string serializes");
            let val_json = serde_json::to_string(text).expect("string serializes");
            let js = format!(
                r#"(() => {{
                  const el = document.querySelector({sel_json});
                  if (!el) return {{ found: false }};
                  el.focus();
                  el.value = {val_json};
                  el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                  return {{ found: true, tag: el.tagName.toLowerCase() }};
                }})()"#
            );
            run_in_active_tab(manager, approved_once_domains, timeout, |cdp| async move {
                match eval_value(&cdp, &js, timeout).await {
                    Ok(v) if v.get("found") == Some(&Value::Bool(true)) => {
                        ToolExecutionOutcome::succeeded_json(
                            json!({ "ok": true, "action": "fill", "selector": selector })
                                .to_string(),
                        )
                        .with_model_text(format!("Filled `{selector}`."))
                    }
                    Ok(_) => simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_selector_not_found",
                        format!("No element matched selector `{selector}`"),
                        None,
                    ),
                    Err(e) => {
                        simple_tool_failed(BROWSER_TAB_TOOL, "browser_tab_fill_failed", e, None)
                    }
                }
            })
            .await
        }
        BrowserTabAction::Press => {
            let Some(key) = input.key.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`key` is required for press",
                    None,
                ));
            };
            let selector = input.selector.as_deref().filter(|s| !s.trim().is_empty());
            run_in_active_tab(manager, approved_once_domains, timeout, |cdp| async move {
                if let Some(selector) = selector {
                    let sel_json = serde_json::to_string(selector).expect("string serializes");
                    let focus_js = format!("document.querySelector({sel_json})?.focus()");
                    let _ = eval_value(&cdp, &focus_js, timeout).await;
                }
                for event_type in ["keyDown", "keyUp"] {
                    if let Err(e) = cdp
                        .call(
                            "Input.dispatchKeyEvent",
                            json!({ "type": event_type, "key": key }),
                            timeout,
                        )
                        .await
                    {
                        return simple_tool_failed(
                            BROWSER_TAB_TOOL,
                            "browser_tab_press_failed",
                            e,
                            None,
                        );
                    }
                }
                ToolExecutionOutcome::succeeded_json(
                    json!({ "ok": true, "action": "press", "key": key }).to_string(),
                )
                .with_model_text(format!("Pressed key `{key}`."))
            })
            .await
        }
        BrowserTabAction::Evaluate => {
            let Some(expr) = input.expression.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`expression` is required for evaluate",
                    None,
                ));
            };
            run_in_active_tab(manager, approved_once_domains, timeout, |cdp| async move {
                match eval_value(&cdp, expr, timeout).await {
                    Ok(value) => {
                        let pretty = serde_json::to_string_pretty(&value)
                            .unwrap_or_else(|_| value.to_string());
                        ToolExecutionOutcome::succeeded_json(
                            json!({ "ok": true, "action": "evaluate", "value": value }).to_string(),
                        )
                        .with_untrusted_model_text("browser_tab:evaluate", &pretty)
                    }
                    Err(e) => simple_tool_failed_with_diagnostic(
                        BROWSER_TAB_TOOL,
                        "browser_tab_eval_failed",
                        &e,
                        "JavaScript evaluation failed",
                        None,
                    )
                    .with_untrusted_model_text("browser_tab:evaluate_error", &e),
                }
            })
            .await
        }
        BrowserTabAction::Snapshot => {
            let _once_scope = manager.scope_once_domains(approved_once_domains);
            let cdp = match manager.session(false).await {
                Ok(cdp) => cdp,
                Err(e) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_no_session",
                        e,
                        None,
                    ));
                }
            };
            if let Some(blocked) = cdp.take_blocked_navigation() {
                return handle_blocked_navigation(manager, &cdp, timeout, blocked).await;
            }
            let dom = eval_value(&cdp, SNAPSHOT_JS, timeout)
                .await
                .unwrap_or_else(|e| json!({ "dom_error": e }));
            if let Some(blocked) = cdp.take_blocked_navigation() {
                return handle_blocked_navigation(manager, &cdp, timeout, blocked).await;
            }
            if let Some(url) = dom.get("url").and_then(Value::as_str)
                && let Some(guard_result) =
                    verify_page_url(manager, &cdp, timeout, url, approved_once_domains, None).await
            {
                return guard_result;
            }
            let console = cdp.console_entries(false);
            let error_count = console
                .iter()
                .filter(|c| c.level == "error" || c.level == "exception")
                .count();
            let network = cdp.network_entries(false);
            let failed_requests = network
                .iter()
                .filter(|n| n.error_text.is_some() || n.status.is_some_and(|s| s >= 400))
                .count();

            let mut attached_image = None;
            let mut screenshot_note = "screenshot: disabled".to_owned();
            if input.include_screenshot.unwrap_or(true) {
                match cdp
                    .call(
                        "Page.captureScreenshot",
                        json!({ "format": "png" }),
                        timeout,
                    )
                    .await
                {
                    Ok(shot) => {
                        if let Some(b64) = shot.get("data").and_then(Value::as_str) {
                            let owned_b64 = b64.to_owned();
                            let tok = cancel.clone();
                            let decoded = tokio::task::spawn_blocking(move || {
                                decode_png_screenshot("browser-snapshot.png", &owned_b64, &|| {
                                    tok.is_cancelled()
                                })
                            })
                            .await;
                            match decoded {
                                Ok(Ok(img)) => {
                                    screenshot_note = format!(
                                        "screenshot: attached {} ({}x{} PNG)",
                                        img.label(),
                                        img.width.unwrap_or_default(),
                                        img.height.unwrap_or_default()
                                    );
                                    attached_image = Some(img);
                                }
                                Ok(Err(err)) => {
                                    screenshot_note = format!("screenshot error: {err}");
                                }
                                Err(err) => {
                                    screenshot_note = format!("screenshot error: {err}");
                                }
                            }
                        } else {
                            screenshot_note = "screenshot error: missing image data".to_owned();
                        }
                    }
                    Err(err) => {
                        screenshot_note = format!("screenshot unavailable: {err}");
                    }
                }
            }

            let title = dom.get("title").and_then(Value::as_str).unwrap_or("");
            let url = dom.get("url").and_then(Value::as_str).unwrap_or("");
            let interactive = dom
                .get("interactive_elements")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let text_preview = dom.get("text").and_then(Value::as_str).unwrap_or("");
            let elements_json = dom
                .get("interactive_elements")
                .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
                .unwrap_or_default();

            let fence = UntrustedFence::new();
            let title_section = if title.is_empty() {
                "Title:".to_owned()
            } else {
                format!("Title:\n{}", fence.wrap("browser_tab:title", title))
            };
            let fenced_elements = fence.wrap("browser_tab:interactive_elements", &elements_json);
            let fenced_text = fence.wrap("browser_tab:visible_text", text_preview);
            let model_text = format!(
                "URL: {url}\n{title_section}\n{screenshot_note}\nConsole errors/exceptions: {error_count} (total console: {})\nFailed HTTP/network requests: {failed_requests} (total captured: {})\nInteractive elements ({interactive}):\n{fenced_elements}\n\nVisible text:\n{fenced_text}",
                console.len(),
                network.len(),
            );
            let artifact = json!({
                "ok": true,
                "action": "snapshot",
                "dom": dom,
                "console_error_count": error_count,
                "network_failure_count": failed_requests,
                "screenshot": screenshot_note,
            });
            let mut outcome = ToolExecutionOutcome::succeeded_json(artifact.to_string())
                .with_model_text(model_text);
            if let Some(img) = attached_image {
                outcome = outcome.with_media_item(img);
            }
            Ok(outcome)
        }
        BrowserTabAction::Console => {
            let cdp = match manager.session(false).await {
                Ok(cdp) => cdp,
                Err(e) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_no_session",
                        e,
                        None,
                    ));
                }
            };
            let clear = input.clear.unwrap_or(false);
            let entries: Vec<_> = cdp
                .console_entries(clear)
                .into_iter()
                .filter(|entry| {
                    input
                        .level
                        .as_deref()
                        .is_none_or(|lvl| entry.level.eq_ignore_ascii_case(lvl))
                })
                .collect();
            let payload = json!({
                "ok": true,
                "action": "console",
                "count": entries.len(),
                "entries": entries,
            });
            let pretty = serde_json::to_string_pretty(&payload).expect("console json serializes");
            Ok(ToolExecutionOutcome::succeeded_json(payload.to_string())
                .with_untrusted_model_text("browser_tab:console", &pretty))
        }
        BrowserTabAction::Resize => {
            let (Some(width), Some(height)) = (input.width, input.height) else {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_invalid_arguments",
                    "`width` and `height` are required for resize",
                    None,
                ));
            };
            let cdp = match manager.session(false).await {
                Ok(cdp) => cdp,
                Err(e) => {
                    return Ok(simple_tool_failed(
                        BROWSER_TAB_TOOL,
                        "browser_tab_no_session",
                        e,
                        None,
                    ));
                }
            };
            if let Err(e) = cdp
                .call(
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": width,
                        "height": height,
                        "deviceScaleFactor": 1,
                        "mobile": false,
                    }),
                    timeout,
                )
                .await
            {
                return Ok(simple_tool_failed(
                    BROWSER_TAB_TOOL,
                    "browser_tab_resize_failed",
                    e,
                    None,
                ));
            }
            Ok(ToolExecutionOutcome::succeeded_json(
                json!({ "ok": true, "action": "resize", "width": width, "height": height })
                    .to_string(),
            )
            .with_model_text(format!("Resized viewport to {width}x{height}.")))
        }
    }
}

async fn run_in_active_tab<F, Fut>(
    manager: &BrowserSessionManager,
    approved_once_domains: &[String],
    timeout: Duration,
    action: F,
) -> Result<ToolExecutionOutcome, ToolExecutionError>
where
    F: FnOnce(Arc<CdpSession>) -> Fut,
    Fut: Future<Output = ToolExecutionOutcome>,
{
    let _once_scope = manager.scope_once_domains(approved_once_domains);
    let cdp = match manager.session(false).await {
        Ok(cdp) => cdp,
        Err(e) => {
            return Ok(simple_tool_failed(
                BROWSER_TAB_TOOL,
                "browser_tab_no_session",
                e,
                None,
            ));
        }
    };
    cdp.clear_blocked_navigation();
    let result = action(Arc::clone(&cdp)).await;
    if let Some(blocked) = cdp.take_blocked_navigation() {
        return handle_blocked_navigation(manager, &cdp, timeout, blocked).await;
    }
    Ok(result)
}

fn admission_error_to_result(
    err: BrowserUrlAdmissionError,
    url: &str,
    ssrf_prefix: Option<&str>,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    match err {
        BrowserUrlAdmissionError::InvalidDataUrl(reason) => Ok(simple_tool_failed(
            BROWSER_TAB_TOOL,
            "browser_tab_invalid_url",
            reason,
            None,
        )),
        BrowserUrlAdmissionError::Ssrf(reason) => {
            let message = match ssrf_prefix {
                Some(prefix) => format!("{prefix} {url}: {reason}"),
                None => reason,
            };
            Ok(simple_tool_failed(
                BROWSER_TAB_TOOL,
                "browser_tab_ssrf_blocked",
                message,
                None,
            ))
        }
        BrowserUrlAdmissionError::NetworkDenied(reason) => Ok(simple_tool_failed(
            BROWSER_TAB_TOOL,
            "browser_tab_network_denied",
            reason,
            None,
        )),
        BrowserUrlAdmissionError::RequireReview { host } => {
            Err(network_domain_permission_required(
                BROWSER_TAB_TOOL,
                url,
                &host,
                format!("Open {url} in headless browser"),
            ))
        }
    }
}

async fn clear_page_to_blank(manager: &BrowserSessionManager, cdp: &CdpSession, timeout: Duration) {
    manager.set_active_authorized_host(None);
    let _ = cdp
        .call(
            "Page.navigate",
            json!({ "url": "about:blank" }),
            timeout.min(Duration::from_secs(2)),
        )
        .await;
}

async fn handle_blocked_navigation(
    manager: &BrowserSessionManager,
    cdp: &CdpSession,
    timeout: Duration,
    blocked: BlockedNavigation,
) -> Result<ToolExecutionOutcome, ToolExecutionError> {
    clear_page_to_blank(manager, cdp, timeout).await;
    match blocked.reason {
        BlockedNavigationReason::Ssrf(reason) => Ok(simple_tool_failed(
            BROWSER_TAB_TOOL,
            "browser_tab_ssrf_blocked",
            format!("blocked browser navigation to {}: {reason}", blocked.url),
            None,
        )),
        BlockedNavigationReason::NetworkDenied(reason) => Ok(simple_tool_failed(
            BROWSER_TAB_TOOL,
            "browser_tab_network_denied",
            reason,
            None,
        )),
        BlockedNavigationReason::RequireReview { host } => Err(network_domain_permission_required(
            BROWSER_TAB_TOOL,
            &blocked.url,
            &host,
            format!("Open {} in headless browser", blocked.url),
        )),
    }
}

/// Verifies the tab's current URL after navigation (`initial = Some(...)`) or
/// before taking a snapshot (`initial = None`), clearing the tab to `about:blank`
/// if admission fails.
async fn verify_page_url(
    manager: &BrowserSessionManager,
    cdp: &CdpSession,
    timeout: Duration,
    url_now: &str,
    approved_once_domains: &[String],
    initial: Option<&Url>,
) -> Option<Result<ToolExecutionOutcome, ToolExecutionError>> {
    let trimmed = url_now.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("about:blank")
        || trimmed.eq_ignore_ascii_case("about:srcdoc")
    {
        return None;
    }
    let landed = match Url::parse(trimmed) {
        Ok(url) => url,
        Err(error) => {
            clear_page_to_blank(manager, cdp, timeout).await;
            let verb = if initial.is_some() {
                "navigated to"
            } else {
                "tab is at"
            };
            return Some(Ok(simple_tool_failed(
                BROWSER_TAB_TOOL,
                "browser_tab_ssrf_blocked",
                format!("browser {verb} invalid URL {trimmed:?}: {error}"),
                None,
            )));
        }
    };
    if let Some(initial_url) = initial {
        let same_origin_host = initial_url.scheme() == landed.scheme()
            && initial_url.host_str().and_then(normalize_network_domain)
                == landed.host_str().and_then(normalize_network_domain);
        if same_origin_host {
            return None;
        }
    }
    let is_snapshot = initial.is_none();
    let active_host = is_snapshot
        .then(|| manager.active_authorized_host())
        .flatten();
    let ctx = BrowserUrlAdmissionContext {
        allow_local: manager.config().allow_local,
        live_network_policy: manager.config().live_network_policy.as_ref(),
        once_domains: approved_once_domains,
        active_authorized_host: active_host.as_deref(),
        is_document: true,
        skip_dns_on_active_host: is_snapshot,
        dns_timeout: None,
        deny_subject: "redirect",
    };
    if let Err(err) = evaluate_browser_url_admission(&landed, trimmed, &ctx).await {
        clear_page_to_blank(manager, cdp, timeout).await;
        return Some(admission_error_to_result(
            err,
            trimmed,
            Some("blocked redirect to"),
        ));
    }
    None
}

async fn wait_for_document_ready(
    cdp: &super::cdp::CdpSession,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(5));
    while tokio::time::Instant::now() < deadline {
        if let Ok(Value::String(state)) =
            eval_value(cdp, "document.readyState", Duration::from_secs(2)).await
            && (state == "interactive" || state == "complete")
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn eval_value(
    cdp: &super::cdp::CdpSession,
    expression: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let raw = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
            timeout,
        )
        .await?;
    if let Some(exc) = raw.get("exceptionDetails") {
        return Err(format!("JS exception: {exc}"));
    }
    Ok(raw
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

pub(super) fn decode_png_screenshot(
    label: &str,
    raw_b64: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<UserMediaInput, String> {
    if is_cancelled() {
        return Err("screenshot normalization cancelled".into());
    }
    let bytes = STANDARD
        .decode(raw_b64.trim())
        .map_err(|e| format!("invalid screenshot base64: {e}"))?;
    let normalized = normalize_encoded_image(
        bytes,
        MAX_EMBEDDED_IMAGE_PNG_BYTES,
        MAX_EMBEDDED_IMAGE_DIMENSION,
        MAX_EMBEDDED_IMAGE_PIXELS,
        is_cancelled,
    )
    .map_err(|e| match e {
        crate::errors::BlockingToolError::Cancelled => "screenshot normalization cancelled".into(),
        crate::errors::BlockingToolError::Domain(d) => d.message,
    })?;
    let mut input = UserMediaInput::from_bytes(label, normalized.mime_type, normalized.bytes)
        .map_err(|e| e.to_string())?;
    input.width = Some(normalized.width);
    input.height = Some(normalized.height);
    Ok(input)
}
