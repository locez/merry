import { agentDisplayLabel, findAgentNode } from "../model/agent-tree-model.js";
import type { ConnectionState, SessionSummary, ThemeMode, ViewState } from "../model/types.js";
import { escapeHtml } from "../trajectory-format.js";

const CONNECTION_LABELS: Readonly<Record<ConnectionState, string>> = {
  connecting: "Connecting",
  live: "Live",
  resyncing: "Resyncing",
  closed: "Closed",
  error: "Disconnected",
};

const THEME_LABELS: Readonly<Record<ThemeMode, { readonly icon: string; readonly label: string }>> = {
  system: { icon: "◐", label: "System" },
  light: { icon: "☀", label: "Light" },
  dark: { icon: "☾", label: "Dark" },
};

/** Renders the sticky application topbar with session controls, live status, and global actions. */
export function renderHeaderHtml(state: ViewState): string {
  const isSession = state.route === "session" && state.sessionId !== null;
  const hasSnapshot = state.snapshot !== null;
  const isClosed = state.snapshot?.closed ?? false;
  const themeMeta = THEME_LABELS[state.theme];

  return `
    <header class="topbar">
      <a class="topbar-brand" href="/app" data-action="navigate-directory" aria-label="Merry Trajectory sessions">
        <span class="brand-mark" aria-hidden="true">M</span>
        <span class="topbar-brand-title">
          <span class="eyebrow">MERRY OBSERVABILITY</span>
          <h1>Trajectory</h1>
        </span>
      </a>
      <div class="topbar-session">
        ${isSession ? renderSessionControl(state.sessionId, state.sessions, state.capabilities?.session_list ?? false) : renderDirectoryCrumb(state.sessions.length)}
        ${isSession ? renderActiveAgentPill(state) : ""}
        ${isSession ? renderConnectionPill(state.connection) : ""}
      </div>
      <div class="topbar-actions">
        ${isSession ? renderSessionActions(state.followLive, hasSnapshot, isClosed) : ""}
        <button
          class="btn btn-ghost"
          type="button"
          data-action="cycle-theme"
          title="Cycle color theme (t)"
          aria-label="Color theme: ${themeMeta.label}. Press to cycle."
        ><span aria-hidden="true">${themeMeta.icon}</span> ${themeMeta.label}</button>
        <button
          class="icon-btn"
          type="button"
          data-action="open-modal"
          data-modal="shortcuts"
          title="Keyboard shortcuts (?)"
          aria-label="Keyboard shortcuts"
        >?</button>
        <button
          class="icon-btn"
          type="button"
          data-action="refresh"
          title="Refresh"
          aria-label="Refresh"
        >&#8635;</button>
      </div>
    </header>`;
}

/** Renders a non-destructive stream warning banner when SSE drops while a snapshot is visible. */
export function renderReconnectBannerHtml(state: ViewState): string {
  if (state.route !== "session" || state.snapshot === null || state.connection !== "error") {
    return "";
  }
  const reason = state.errorMessage ?? "Live event stream disconnected. Showing the last received snapshot.";
  return `
    <div class="reconnect-banner" role="alert">
      <span>${escapeHtml(reason)}</span>
      <button class="btn btn-primary" type="button" data-action="refresh">Reconnect</button>
    </div>`;
}

function renderSessionControl(
  sessionId: string,
  sessions: readonly SessionSummary[],
  hasSessionList: boolean,
): string {
  const showSelect = hasSessionList && sessions.length > 0;
  const switcher = showSelect
    ? renderSessionSelect(sessionId, sessions)
    : `<span class="session-switcher" title="Session ID">${escapeHtml(sessionId)}</span>`;

  return `
    ${switcher}
    <button
      class="icon-btn"
      type="button"
      data-action="copy-text"
      data-copy-text="${escapeHtml(sessionId)}"
      data-copy-label="session ID"
      title="Copy session ID"
      aria-label="Copy session ID"
    >&#10697;</button>`;
}

function renderSessionSelect(currentSessionId: string, sessions: readonly SessionSummary[]): string {
  const hasCurrent = sessions.some((session) => session.session_id === currentSessionId);
  const options: string[] = [];
  if (!hasCurrent) {
    options.push(
      `<option value="${escapeHtml(currentSessionId)}" selected>${escapeHtml(currentSessionId)}</option>`,
    );
  }
  for (const session of sessions) {
    const selected = session.session_id === currentSessionId ? " selected" : "";
    const status = session.closed ? "closed" : "live";
    const meta = `${session.session_id} (${status} · ${session.record_count} events)`;
    options.push(
      `<option value="${escapeHtml(session.session_id)}"${selected}>${escapeHtml(meta)}</option>`,
    );
  }
  return `
    <select class="session-switcher" data-action="switch-session" aria-label="Switch session">
      ${options.join("")}
    </select>`;
}

function renderDirectoryCrumb(count: number): string {
  const label = count > 0 ? `${count} available ${count === 1 ? "session" : "sessions"}` : "Session directory";
  return `<span class="muted">${escapeHtml(label)}</span>`;
}

function renderActiveAgentPill(state: ViewState): string {
  const activeAgentId = state.activeAgentId ?? null;
  if (activeAgentId === null || activeAgentId.trim().length === 0) {
    return "";
  }
  const node = findAgentNode(state.agentTree ?? null, activeAgentId);
  const label = node !== null ? agentDisplayLabel(node) : activeAgentId;
  const statusDot = node !== null
    ? `<span class="agent-status-dot is-${escapeHtml(node.status)}" aria-hidden="true"></span>`
    : "";
  const roleTag = node?.role !== null && node?.role !== undefined
    ? `<span class="agent-role-badge">${escapeHtml(node.role)}</span>`
    : "";
  return `
    <button
      type="button"
      class="subagent-chip kind-spawn"
      data-action="toggle-agent-sidebar"
      title="Viewing subagent ${escapeHtml(activeAgentId)}. Click to toggle agent sidebar."
      aria-label="Active subagent ${escapeHtml(label)}"
    >
      ${statusDot}
      <span>${escapeHtml(label)}</span>
      ${roleTag}
    </button>`;
}

function renderConnectionPill(connection: ConnectionState): string {
  return `<span class="status-pill is-${connection}" aria-label="Stream status: ${CONNECTION_LABELS[connection]}">${CONNECTION_LABELS[connection]}</span>`;
}

function renderSessionActions(followLive: boolean, hasSnapshot: boolean, isClosed: boolean): string {
  const followClasses = followLive && !isClosed ? "btn btn-active" : "btn btn-ghost";
  const followLabel = followLive && !isClosed ? "Following" : "Follow";
  const disabledAttr = hasSnapshot ? "" : " disabled";
  const followDisabledAttr = !hasSnapshot || isClosed ? " disabled" : "";

  return `
    <button
      class="${followClasses}"
      type="button"
      data-action="toggle-follow"
      aria-pressed="${followLive && !isClosed}"
      title="${isClosed ? "Session is closed" : "Toggle live auto-follow (f)"}"${followDisabledAttr}
    >${followLabel}</button>
    <button
      class="btn btn-ghost"
      type="button"
      data-action="export-json"
      title="Export trajectory snapshot as JSON"${disabledAttr}
    >JSON</button>
    <button
      class="btn btn-ghost"
      type="button"
      data-action="export-markdown"
      title="Export trajectory transcript as Markdown"${disabledAttr}
    >Markdown</button>`;
}
