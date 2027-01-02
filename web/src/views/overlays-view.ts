import type { ModalKind, SessionSummary, ViewState } from "../model/types.js";
import { renderPromptModalBody, renderToolCatalogModalBody } from "../render/prompt-render.js";
import { escapeHtml, formatDurationMs } from "../trajectory-format.js";

const MODAL_TITLES: Readonly<Record<ModalKind, { readonly eyebrow: string; readonly title: string }>> = {
  prompt: { eyebrow: "SESSION CONTEXT", title: "System Prompt" },
  tools: { eyebrow: "SESSION CONTRACT", title: "Tool Catalog" },
  shortcuts: { eyebrow: "NAVIGATION", title: "Keyboard Shortcuts" },
};

const SHORTCUTS: readonly { readonly keys: readonly string[]; readonly description: string }[] = [
  { keys: ["j", "↓"], description: "Next visible event" },
  { keys: ["k", "↑"], description: "Previous visible event" },
  { keys: ["Home", "End"], description: "First / last visible event" },
  { keys: ["[", "]"], description: "Previous / next turn" },
  { keys: ["e", "E"], description: "Next / previous error" },
  { keys: ["/", "⌘K"], description: "Focus search input" },
  { keys: ["1", "5"], description: "Switch inspector tab (Summary..Timing)" },
  { keys: ["f"], description: "Toggle live auto-follow" },
  { keys: ["t"], description: "Cycle color theme (System/Light/Dark)" },
  { keys: ["c"], description: "Copy active record payload/message" },
  { keys: ["?"], description: "Open keyboard shortcuts" },
  { keys: ["Esc"], description: "Close modal / drawer / clear search / deselect" },
];

/** Renders the modal dialog frame (with persistent search input for prompt/tools modals). */
export function renderModalFrameHtml(modal: ModalKind, state: ViewState): string {
  const header = MODAL_TITLES[modal];
  const filterSlot = modal === "prompt"
    ? renderModalSearch("prompt-search", state.promptQuery, "Filter system prompt blocks...")
    : modal === "tools"
      ? renderModalSearch("tools-search", state.toolCatalogQuery, "Filter tool specifications by name or description...")
      : "";

  return `
    <div class="modal-backdrop" data-action="close-modal-backdrop" role="presentation">
      <div class="modal-dialog" role="dialog" aria-modal="true" aria-labelledby="merry-modal-title">
        <div class="modal-header">
          <div>
            <p class="eyebrow">${header.eyebrow}</p>
            <h2 id="merry-modal-title">${header.title}</h2>
          </div>
          <button
            class="icon-btn"
            type="button"
            data-action="close-modal"
            aria-label="Close dialog"
            title="Close (Esc)"
          >&times;</button>
        </div>
        <div class="modal-body">
          ${filterSlot}
          <div data-slot="modal-results">
            ${renderModalBodyHtml(modal, state)}
          </div>
        </div>
      </div>
    </div>`;
}

/** Renders the inner dynamic results body of the active modal without replacing its filter input. */
export function renderModalBodyHtml(modal: ModalKind, state: ViewState): string {
  if (modal === "prompt") {
    return renderPromptModalBody(state.snapshot?.prompt ?? null, state.promptQuery);
  }
  if (modal === "tools") {
    return renderToolCatalogModalBody(state.snapshot?.tool_specs ?? [], state.toolCatalogQuery);
  }
  return renderShortcutsBodyHtml();
}

function renderModalSearch(action: string, query: string, placeholder: string): string {
  return `
    <div class="search-box">
      <input
        type="search"
        class="search-input"
        data-action="${action}"
        value="${escapeHtml(query)}"
        placeholder="${escapeHtml(placeholder)}"
        aria-label="${escapeHtml(placeholder)}"
      />
    </div>`;
}

function renderShortcutsBodyHtml(): string {
  return `
    <div class="shortcut-grid">
      ${SHORTCUTS.map((entry) => `
        <div class="shortcut-row">
          <span>${escapeHtml(entry.description)}</span>
          <span>${entry.keys.map((key) => `<kbd class="shortcut-key">${escapeHtml(key)}</kbd>`).join(" ")}</span>
        </div>`).join("")}
    </div>`;
}

/** Renders the dynamic status/cards region inside the `/app` session directory without replacing its manual launcher form. */
export function renderSessionDirectoryBodyHtml(state: ViewState): string {
  const sessions = state.sessions;
  const listSupported = state.capabilities?.session_list ?? false;
  const sessionsError = state.sessionsError ?? null;
  const hasError = sessionsError !== null && sessionsError.length > 0;
  const sessionsLoading = state.sessionsLoading ?? false;

  return `
    ${hasError
      ? `<div class="reconnect-banner session-directory-error" role="alert">
          <span>${escapeHtml(sessionsError)}</span>
          <button class="btn btn-primary" type="button" data-action="refresh"${sessionsLoading ? " disabled" : ""}>${sessionsLoading ? "Retrying..." : "Retry"}</button>
        </div>`
      : ""}
    ${sessions.length > 0
      ? `<div class="session-directory-grid">${sessions.map(renderSessionCard).join("")}</div>`
      : hasError
        ? ""
        : sessionsLoading
          ? `<div class="empty-state" aria-busy="true">
              <strong>Loading sessions...</strong>
              <p>Checking the local Merry Web service for available sessions.</p>
            </div>`
          : `<div class="empty-state">
              <strong>${listSupported ? "No active sessions reported yet" : "Open a trajectory session"}</strong>
              <p>${listSupported
                ? "Start a Merry session or enter a session ID below to inspect its trajectory."
                : "This backend instance does not expose a session directory. Enter a session ID below or open the link printed by Merry."}</p>
            </div>`}`;
}

/** Renders the `/app` session directory landing view with live/closed session cards and a manual launcher. */
export function renderSessionDirectoryHtml(state: ViewState): string {
  const sessionsLoading = state.sessionsLoading ?? false;

  return `
    <section class="session-directory" id="ledger-main" aria-label="Session directory">
      <div class="overview-header">
        <div>
          <p class="eyebrow">LOCAL OBSERVABILITY</p>
          <h2>Sessions</h2>
        </div>
        <button class="btn" type="button" data-action="refresh"${sessionsLoading ? " disabled" : ""}>Refresh list</button>
      </div>
      <div class="session-directory-body" data-region="directory-body">
        ${renderSessionDirectoryBodyHtml(state)}
      </div>
      <form class="summary-strip" data-action="open-session-form">
        <label class="eyebrow" for="merry-open-session-input">Open session by ID</label>
        <div class="search-box">
          <input
            id="merry-open-session-input"
            name="sessionId"
            type="text"
            class="search-input"
            placeholder="e.g. sess-showcase"
            autocomplete="off"
          />
        </div>
        <button class="btn btn-primary" type="submit">Open trajectory</button>
      </form>
    </section>`;
}

function renderSessionCard(session: SessionSummary): string {
  const statusClass = session.closed ? "is-closed" : "is-live";
  const statusText = session.closed ? "Closed" : "Live";
  const duration = session.started_at_ms !== null && session.finished_at_ms !== null && session.finished_at_ms >= session.started_at_ms
    ? formatDurationMs(session.finished_at_ms - session.started_at_ms)
    : null;
  const metaItems = [
    `${session.turn_count} ${session.turn_count === 1 ? "turn" : "turns"}`,
    `${session.tool_call_count} ${session.tool_call_count === 1 ? "tool" : "tools"}`,
    `${session.record_count} events`,
    ...(session.failed_count > 0 ? [`${session.failed_count} failed`] : []),
    ...(session.running_count > 0 ? [`${session.running_count} running`] : []),
    ...(duration !== null ? [duration] : []),
  ];

  return `
    <button
      class="session-card"
      type="button"
      data-action="navigate-session"
      data-session-id="${escapeHtml(session.session_id)}"
    >
      <div class="session-card-header">
        <span class="session-card-id">${escapeHtml(session.session_id)}</span>
        <span class="status-pill ${statusClass}">${statusText}</span>
      </div>
      <p class="session-card-preview">${escapeHtml(session.preview ?? "No user prompt recorded yet.")}</p>
      <div class="session-card-meta">
        <span>${escapeHtml(metaItems.join(" · "))}</span>
      </div>
    </button>`;
}

/** Renders the centered loading view before initial session data arrives. */
export function renderLoadingHtml(sessionId: string | null): string {
  return `
    <section class="loading-shell" id="ledger-main" aria-label="Loading trajectory">
      <div class="brand-mark" aria-hidden="true">M</div>
      <p class="eyebrow">MERRY / OBSERVABILITY</p>
      <h1>Trajectory</h1>
      ${sessionId === null ? "" : `<code class="loading-session">${escapeHtml(sessionId)}</code>`}
      <p class="muted">Connecting to the local session stream...</p>
    </section>`;
}

/** Renders a full-page recoverable error state when initial trajectory loading fails. */
export function renderFatalErrorHtml(sessionId: string | null, message: string): string {
  return `
    <section class="loading-shell" id="ledger-main" aria-label="Trajectory error">
      <div class="brand-mark brand-mark-error" aria-hidden="true">!</div>
      <p class="eyebrow">MERRY / OBSERVABILITY</p>
      <h1>Could not load trajectory</h1>
      ${sessionId === null ? "" : `<code class="loading-session">${escapeHtml(sessionId)}</code>`}
      <p class="error-copy">${escapeHtml(message)}</p>
      <div class="topbar-actions">
        <button class="btn btn-primary" type="button" data-action="refresh">Retry</button>
        <button class="btn" type="button" data-action="navigate-directory">All sessions</button>
      </div>
    </section>`;
}

/** Renders the transient toast notification message when active. */
export function renderToastHtml(message: string | null): string {
  if (message === null || message.length === 0) {
    return "";
  }
  return `<div class="toast" role="status">${escapeHtml(message)}</div>`;
}
