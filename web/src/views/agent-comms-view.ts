import {
  DEFAULT_AGENT_COMMS_FILTER,
  type AgentCommsGraph,
  type AgentCommsParticipant,
} from "../model/agent-comms-model.js";
import { ROOT_AGENT_KEY } from "../model/agent-tree-model.js";
import {
  AGENT_COMM_KINDS,
  COMMS_VIEW_MODES,
  type AgentCommEdge,
  type AgentCommKind,
  type CommsViewMode,
  type ViewState,
  type WebAgentTree,
} from "../model/types.js";
import { renderJsonTree } from "../render/json-tree.js";
import { renderMarkdown } from "../render/markdown-render.js";
import { escapeHtml, highlightPlainText } from "../trajectory-format.js";

const LANE_WIDTH = 212;
const SIDE_PAD = 12;
const TOP_PAD = 20;
const ROW_PITCH = 56;
const BOTTOM_PAD = 26;

const KIND_LABELS: Readonly<Record<AgentCommKind, string>> = {
  spawn: "Spawn",
  message: "Message",
  wait_result: "Result",
  notification: "Receipt",
  cancel: "Cancel",
  handoff: "Handoff",
};

const VIEW_MODE_LABELS: Readonly<Record<CommsViewMode, string>> = {
  split: "Split",
  diagram: "Flow Diagram",
  feed: "Message Feed",
};

/** Renders the top summary metrics strip for the Inter-Agent Comms dashboard. */
export function renderCommsSummaryStripHtml(graph: AgentCommsGraph, state: ViewState): string {
  const resultsAndReceipts = graph.countsByKind.wait_result + graph.countsByKind.notification;
  const cancelsAndHandoffs = graph.countsByKind.cancel + graph.countsByKind.handoff;
  const failedCount = graph.allEdges.filter(isFailedEdge).length;

  return `
    <div class="comms-summary-strip" aria-label="Inter-agent communication summary">
      <div class="stat-metric">
        <span class="stat-metric-label">Total Comms</span>
        <strong class="stat-metric-value">${graph.allEdges.length}</strong>
      </div>
      <div class="stat-metric">
        <span class="stat-metric-label">Spawns</span>
        <strong class="stat-metric-value">${graph.countsByKind.spawn}</strong>
      </div>
      <div class="stat-metric">
        <span class="stat-metric-label">Messages</span>
        <strong class="stat-metric-value">${graph.countsByKind.message}</strong>
      </div>
      <div class="stat-metric">
        <span class="stat-metric-label">Results &amp; Receipts</span>
        <strong class="stat-metric-value">${resultsAndReceipts}</strong>
      </div>
      <div class="stat-metric">
        <span class="stat-metric-label">Cancels &amp; Handoffs</span>
        <strong class="stat-metric-value">${cancelsAndHandoffs}</strong>
      </div>
      <div class="stat-metric">
        <span class="stat-metric-label">Participants</span>
        <strong class="stat-metric-value">${graph.participants.length}</strong>
      </div>
      ${failedCount > 0 ? `
        <div class="stat-metric">
          <span class="stat-metric-label">Errors</span>
          <strong class="stat-metric-value is-error">${failedCount}</strong>
        </div>` : ""}
      ${state.commsLoading ? `<span class="status-pill is-connecting">Loading child snapshots…</span>` : ""}
    </div>`;
}

/** Renders the dynamic filter/view controls inside `.comms-toolbar` (sibling to persistent search input). */
export function renderCommsToolbarControlsHtml(graph: AgentCommsGraph, state: ViewState): string {
  const filter = state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER;
  const viewMode: CommsViewMode = state.commsViewMode ?? "split";
  const hasFilter = filter.agentId !== null || filter.kinds.size > 0 || filter.query.trim().length > 0;

  return `
    <div class="comms-toolbar-row">
      <select
        class="filter-select"
        data-action="comms-agent-filter"
        aria-label="Filter communications by agent"
      >
        <option value=""${filter.agentId === null ? " selected" : ""}>All agents (${graph.participants.length})</option>
        ${graph.participants.map((participant) => {
          const indent = participant.depth > 1 ? `${"\u00a0".repeat((participant.depth - 1) * 2)}↳ ` : "";
          const suffix = participant.agentId !== null && participant.label !== participant.agentId
            ? ` (${participant.agentId})`
            : "";
          return `<option value="${escapeHtml(participant.id)}"${filter.agentId === participant.id ? " selected" : ""}>${indent}${escapeHtml(participant.label)}${escapeHtml(suffix)}</option>`;
        }).join("")}
      </select>
      <div class="comms-view-toggle" role="tablist" aria-label="Communications layout">
        ${COMMS_VIEW_MODES.map((mode) => `
          <button
            type="button"
            role="tab"
            class="${viewMode === mode ? "is-active" : ""}"
            aria-selected="${viewMode === mode}"
            data-action="set-comms-view-mode"
            data-comms-view-mode="${mode}"
          >${VIEW_MODE_LABELS[mode]}</button>`).join("")}
      </div>
      ${hasFilter ? `
        <button
          type="button"
          class="btn btn-ghost"
          data-action="reset-comms-filter"
        >Reset filters</button>` : ""}
      <span class="comms-toolbar-stats">${graph.visibleEdges.length} / ${graph.allEdges.length} comms</span>
    </div>
    <div class="comms-toolbar-row" role="group" aria-label="Filter by communication kind">
      ${AGENT_COMM_KINDS.map((kind) => {
        const count = graph.countsByKind[kind];
        const active = filter.kinds.has(kind);
        const dim = count === 0 && !active;
        return `
          <button
            type="button"
            class="comms-chip-${kind} ${active ? "is-active" : ""} ${dim ? "is-dim" : ""}"
            aria-pressed="${active}"
            data-action="toggle-comms-kind"
            data-comm-kind="${kind}"
          >${KIND_LABELS[kind]} (${count})</button>`;
      }).join("")}
    </div>`;
}

/** Renders the master-detail `.comms-workspace` (SVG sequence diagram + feed + detail inspector). */
export function renderCommsWorkspaceBodyHtml(
  state: ViewState,
  _tree: WebAgentTree | null,
  graph: AgentCommsGraph,
): string {
  const viewMode: CommsViewMode = state.commsViewMode ?? "split";
  const filter = state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER;
  const selectedEdge = resolveSelectedEdge(graph, state.selectedCommEdgeId ?? null);
  const labelById = new Map<string, string>(graph.participants.map((p) => [p.id, p.label]));
  const modeClass = viewMode === "diagram"
    ? " is-diagram-only"
    : viewMode === "feed"
      ? " is-feed-only"
      : "";

  if (graph.visibleEdges.length === 0) {
    const filtered = filter.agentId !== null || filter.kinds.size > 0 || filter.query.trim().length > 0;
    return `
      <div class="empty-state">
        <strong>${filtered ? "No communications match the active filters" : "No inter-agent communications recorded yet"}</strong>
        <p>${filtered
          ? "Try clearing an agent, kind, or search filter."
          : state.commsLoading
            ? "Loading child agent trajectories to extract cross-level communications..."
            : "Spawns, follow-up messages, wait results, cancellations, and completion receipts appear here automatically."}</p>
        ${filtered ? `<button type="button" class="btn btn-primary" data-action="reset-comms-filter">Reset filters</button>` : ""}
      </div>`;
  }

  return `
    <div class="comms-workspace${modeClass}">
      <div class="comms-main">
        ${renderSwimlaneDiagramHtml(graph, state, selectedEdge?.id ?? null, labelById)}
        ${renderCommsFeedHtml(graph.visibleEdges, selectedEdge?.id ?? null, labelById, filter.query)}
      </div>
      ${renderCommsInspectorHtml(selectedEdge, labelById, filter.query)}
    </div>`;
}

/** Renders the full standalone Inter-Agent Communications dashboard (summary + toolbar + workspace). */
export function renderAgentCommsHtml(
  state: ViewState,
  tree: WebAgentTree | null,
  graph: AgentCommsGraph,
): string {
  const filter = state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER;
  return `
    ${renderCommsSummaryStripHtml(graph, state)}
    <div class="comms-toolbar">
      <div class="comms-toolbar-row">
        <div class="search-box">
          <input
            type="search"
            class="search-input comms-search-input"
            data-action="comms-search"
            value="${escapeHtml(filter.query)}"
            placeholder="Search spawns, messages, conclusions, paths..."
            aria-label="Search inter-agent communications"
          />
          <button
            type="button"
            class="search-clear"
            data-action="clear-comms-search"
            aria-label="Clear communications search"
            ${filter.query.length === 0 ? "hidden" : ""}
          >&times;</button>
        </div>
      </div>
      ${renderCommsToolbarControlsHtml(graph, state)}
    </div>
    ${renderCommsWorkspaceBodyHtml(state, tree, graph)}`;
}

function renderSwimlaneDiagramHtml(
  graph: AgentCommsGraph,
  state: ViewState,
  selectedEdgeId: string | null,
  labelById: ReadonlyMap<string, string>,
): string {
  const participants = graph.participants;
  const edges = graph.visibleEdges;
  const laneIndexById = new Map<string, number>();
  participants.forEach((participant, index) => laneIndexById.set(participant.id, index));

  const svgWidth = Math.max(LANE_WIDTH * Math.max(participants.length, 2) + SIDE_PAD * 2, 420);
  const svgHeight = TOP_PAD + edges.length * ROW_PITCH + BOTTOM_PAD;
  const activeKey = state.commsFilter?.agentId ?? state.activeAgentId ?? null;

  const laneHeadersHtml = participants.map((participant) => {
    const isActive = activeKey !== null
      ? participant.id === activeKey
      : participant.id === ROOT_AGENT_KEY && state.activeAgentId == null;
    const isFailed = participant.status === "failed";
    const statusDot = participant.status !== null
      ? `<span class="agent-status-dot is-${escapeHtml(participant.status)}" aria-hidden="true"></span>`
      : `<span class="agent-status-dot is-completed" aria-hidden="true"></span>`;
    return `
      <div style="flex:0 0 ${LANE_WIDTH}px;width:${LANE_WIDTH}px;padding:0 8px;box-sizing:border-box;">
        <button
          type="button"
          class="comms-lane-header ${isActive ? "is-active" : ""} ${isFailed ? "is-failed" : ""}"
          style="width:100%;"
          data-action="jump-to-comm-agent"
          data-agent-id="${escapeHtml(participant.agentId ?? "")}"
          title="Open ${escapeHtml(participant.label)} trajectory (${participant.sentCount} sent, ${participant.receivedCount} received)"
        >
          <span class="agent-tree-headline">
            ${statusDot}
            <span class="agent-tree-name">${escapeHtml(participant.label)}</span>
          </span>
          <span class="agent-tree-meta">
            ${participant.role !== null ? `<span class="agent-role-badge">${escapeHtml(participant.role)}</span>` : ""}
            <span>${participant.sentCount}&#8593; ${participant.receivedCount}&#8595;</span>
          </span>
        </button>
      </div>`;
  }).join("");

  const markerKinds: readonly string[] = [...AGENT_COMM_KINDS, "failed"];
  const defsHtml = `
    <defs>
      ${markerKinds.map((kind) => `
        <marker
          id="comms-arrow-${kind}"
          class="comms-arrow-${kind}"
          viewBox="0 0 10 10"
          refX="8.5"
          refY="5"
          markerWidth="7"
          markerHeight="7"
          orient="auto-start-reverse"
        >
          <path d="M 0 1 L 9 5 L 0 9 z"></path>
        </marker>`).join("")}
    </defs>`;

  const lifelinesHtml = participants.map((participant, index) => {
    const x = laneCenterX(index);
    const isActive = activeKey !== null && participant.id === activeKey;
    return `<line class="comms-lifeline ${isActive ? "is-active" : ""}" x1="${x}" y1="0" x2="${x}" y2="${svgHeight}"></line>`;
  }).join("");

  const edgesHtml = edges.map((edge, rowIndex) =>
    renderSvgEdgeGroup(edge, rowIndex, laneIndexById, selectedEdgeId, labelById, svgWidth),
  ).join("");

  return `
    <div class="comms-diagram-card" aria-label="Inter-agent communication flow diagram">
      <div class="comms-diagram-scroll">
        <div class="comms-lane-headers" style="min-width:${svgWidth}px;">
          ${laneHeadersHtml}
        </div>
        <svg
          class="comms-svg"
          width="${svgWidth}"
          height="${svgHeight}"
          viewBox="0 0 ${svgWidth} ${svgHeight}"
          role="img"
          aria-label="Sequence diagram of ${edges.length} inter-agent communications across ${participants.length} agents"
        >
          ${defsHtml}
          <g class="comms-lifelines">${lifelinesHtml}</g>
          <g class="comms-edges">${edgesHtml}</g>
        </svg>
      </div>
    </div>`;
}

function renderSvgEdgeGroup(
  edge: AgentCommEdge,
  rowIndex: number,
  laneIndexById: ReadonlyMap<string, number>,
  selectedEdgeId: string | null,
  labelById: ReadonlyMap<string, string>,
  svgWidth: number,
): string {
  const fromIdx = laneIndexById.get(edge.fromAgentId) ?? 0;
  const toIdx = laneIndexById.get(edge.toAgentId) ?? fromIdx;
  const fromX = laneCenterX(fromIdx);
  const toX = laneCenterX(toIdx);
  const y = TOP_PAD + rowIndex * ROW_PITCH + 30;
  const failed = isFailedEdge(edge);
  const selected = edge.id === selectedEdgeId;
  const markerId = failed ? "comms-arrow-failed" : `comms-arrow-${edge.kind}`;

  const fromLabel = labelById.get(edge.fromAgentId) ?? edge.fromAgentId;
  const toLabel = labelById.get(edge.toAgentId) ?? edge.toAgentId;
  const groupClasses = [
    "comms-edge-group",
    `kind-${edge.kind}`,
    selected ? "is-selected" : "",
    failed ? "is-failed" : "",
  ].filter((value) => value.length > 0).join(" ");

  const lineClasses = [
    "comms-edge-line",
    `kind-${edge.kind}`,
    failed ? "is-failed" : "",
  ].filter((value) => value.length > 0).join(" ");

  let pathSvg: string;
  let midX: number;
  if (fromX !== toX) {
    const dir = toX > fromX ? 1 : -1;
    const x1 = fromX + dir * 4;
    const x2 = toX - dir * 7;
    pathSvg = `<line class="${lineClasses}" x1="${x1}" y1="${y}" x2="${x2}" y2="${y}" marker-end="url(#${markerId})"></line>`;
    midX = (fromX + toX) / 2;
  } else {
    const loopW = 52;
    pathSvg = `<path class="${lineClasses}" d="M ${fromX + 3} ${y - 7} C ${fromX + loopW} ${y - 7}, ${fromX + loopW} ${y + 9}, ${fromX + 7} ${y + 9}" marker-end="url(#${markerId})"></path>`;
    midX = fromX + loopW / 2 + 12;
  }

  const rawLabel = formatSvgEdgeLabel(edge, fromLabel, toLabel);
  const seqText = `#${edge.sequence}`;
  const spanWidth = Math.abs(toX - fromX);
  const pillPadLeft = 10;
  const pillPadRight = 9;
  const minSeqGap = 16;
  const seqWidth = Math.ceil(seqText.length * 7.5);
  const pillMaxWidth = spanWidth > 0 ? Math.max(136, Math.min(spanWidth - 16, 260)) : 172;
  const availLabelPx = Math.max(40, pillMaxWidth - pillPadLeft - pillPadRight - seqWidth - minSeqGap);
  const shortText = truncateLabelToWidth(rawLabel, availLabelPx);
  const labelWidth = estimateSansLabelPx(shortText);
  const pillWidth = Math.min(
    pillMaxWidth,
    Math.max(96, Math.ceil(pillPadLeft + labelWidth + minSeqGap + seqWidth + pillPadRight)),
  );
  const pillX = Math.min(svgWidth - pillWidth - 6, Math.max(6, midX - pillWidth / 2));
  const pillY = y - 24;
  const tooltipMeta = `${fromLabel} → ${toLabel} · #${edge.sequence}${edge.status !== null ? ` · ${edge.status}` : ""}`;

  return `
    <g
      class="${groupClasses}"
      tabindex="0"
      role="button"
      aria-pressed="${selected}"
      aria-label="${escapeHtml(`${KIND_LABELS[edge.kind]}: ${fromLabel} to ${toLabel} (${rawLabel})`)}"
      data-action="select-comm-edge"
      data-edge-id="${escapeHtml(edge.id)}"
      data-tooltip-title="${escapeHtml(rawLabel)}"
      data-tooltip-meta="${escapeHtml(tooltipMeta)}"
      data-tooltip-body="${escapeHtml(edge.preview)}"
    >
      <line x1="${Math.min(fromX, toX)}" y1="${y - 12}" x2="${Math.max(fromX, toX) + (fromX === toX ? 64 : 0)}" y2="${y - 12}" stroke="transparent" stroke-width="34"></line>
      ${pathSvg}
      <circle cx="${fromX}" cy="${y}" r="3.5" fill="currentColor"></circle>
      <rect class="comms-edge-label-bg" x="${pillX}" y="${pillY}" width="${pillWidth}" height="20" rx="10" ry="10"></rect>
      <text class="comms-edge-label" x="${pillX + pillPadLeft}" y="${pillY + 13.5}">${escapeHtml(shortText)}</text>
      <text class="comms-edge-seq" x="${pillX + pillWidth - pillPadRight}" y="${pillY + 13.5}" text-anchor="end">${escapeHtml(seqText)}</text>
    </g>`;
}

function renderCommsFeedHtml(
  edges: readonly AgentCommEdge[],
  selectedEdgeId: string | null,
  labelById: ReadonlyMap<string, string>,
  query: string,
): string {
  const rows = edges.map((edge) => {
    const selected = edge.id === selectedEdgeId;
    const failed = isFailedEdge(edge);
    const fromLabel = labelById.get(edge.fromAgentId) ?? edge.fromAgentId;
    const toLabel = labelById.get(edge.toAgentId) ?? edge.toAgentId;
    const rowClasses = [
      "comms-feed-row",
      selected ? "is-selected" : "",
      failed ? "is-failed" : "",
    ].filter((value) => value.length > 0).join(" ");

    return `
      <button
        type="button"
        class="${rowClasses}"
        aria-pressed="${selected}"
        data-action="select-comm-edge"
        data-edge-id="${escapeHtml(edge.id)}"
      >
        <span class="comms-feed-row-top">
          <span class="comms-kind-badge kind-${edge.kind} ${failed ? "is-failed" : ""}">${KIND_LABELS[edge.kind]}</span>
          <span class="comms-route">
            <span>${escapeHtml(fromLabel)}</span>
            <span class="comms-route-arrow" aria-hidden="true">&#8594;</span>
            <span>${escapeHtml(toLabel)}</span>
          </span>
          <span class="comms-edge-seq">#${edge.sequence}</span>
          ${edge.status !== null ? `<span class="muted">${escapeHtml(edge.status)}</span>` : ""}
          ${edge.delivery !== null ? `<span class="muted">(${escapeHtml(edge.delivery)})</span>` : ""}
        </span>
        <span class="comms-preview">${highlightPlainText(edge.preview, query)}</span>
      </button>`;
  }).join("");

  return `<div class="comms-feed-list" role="list" aria-label="Inter-agent communication feed">${rows}</div>`;
}

function renderCommsInspectorHtml(
  edge: AgentCommEdge | null,
  labelById: ReadonlyMap<string, string>,
  query: string,
): string {
  if (edge === null) {
    return `
      <aside class="comms-inspector" aria-label="Communication inspector">
        <div class="comms-inspector-body">
          <div class="empty-state">
            <p class="eyebrow">COMMUNICATION INSPECTOR</p>
            <strong>Select any arrow or event</strong>
            <p>Click an arrow in the sequence diagram or a row in the message feed to inspect full payloads and jump to source events.</p>
          </div>
        </div>
      </aside>`;
  }

  const failed = isFailedEdge(edge);
  const fromLabel = labelById.get(edge.fromAgentId) ?? edge.fromAgentId;
  const toLabel = labelById.get(edge.toAgentId) ?? edge.toAgentId;
  const ownerKey = edge.ownerAgentId ?? ROOT_AGENT_KEY;
  const peerParticipantId = edge.fromAgentId === ownerKey ? edge.toAgentId : edge.fromAgentId;
  const targetAgentId = peerParticipantId === ROOT_AGENT_KEY ? "" : peerParticipantId;
  const targetLabel = labelById.get(peerParticipantId) ?? peerParticipantId;

  return `
    <aside class="comms-inspector" aria-label="Communication inspector">
      <div class="comms-inspector-header">
        <div class="comms-inspector-top">
          <span class="comms-kind-badge kind-${edge.kind} ${failed ? "is-failed" : ""}">${KIND_LABELS[edge.kind]}</span>
          <span class="comms-edge-seq">#${edge.sequence}</span>
          ${edge.status !== null ? `<span class="status-pill status-${escapeHtml(edge.status)}">${escapeHtml(edge.status)}</span>` : ""}
        </div>
        <div class="comms-route">
          <span>${escapeHtml(fromLabel)}</span>
          <span class="comms-route-arrow" aria-hidden="true">&#8594;</span>
          <span>${escapeHtml(toLabel)}</span>
        </div>
        <div class="comms-inspector-actions">
          <button
            type="button"
            class="btn btn-primary"
            data-action="jump-to-comm-source"
            data-edge-id="${escapeHtml(edge.id)}"
          >Open Sender Event</button>
          <button
            type="button"
            class="btn"
            data-action="jump-to-comm-agent"
            data-agent-id="${escapeHtml(targetAgentId)}"
          >Open ${escapeHtml(targetLabel)} &#8594;</button>
        </div>
      </div>
      <div class="comms-inspector-body">
        ${edge.error !== null ? `
          <div class="diagnostic-banner" role="alert">
            <code>${escapeHtml(edge.error.code)}</code>
            <p>${escapeHtml(edge.error.message)}</p>
          </div>` : ""}
        <dl class="detail-grid">
          <dt>From</dt>
          <dd><code>${escapeHtml(edge.fromAgentId)}</code> (${escapeHtml(fromLabel)})</dd>
          <dt>To</dt>
          <dd><code>${escapeHtml(edge.toAgentId)}</code> (${escapeHtml(toLabel)})</dd>
          <dt>Source record</dt>
          <dd><code>${escapeHtml(edge.sourceRecordId)}</code></dd>
          ${edge.delivery !== null ? `<dt>Delivery</dt><dd><code>${escapeHtml(edge.delivery)}</code></dd>` : ""}
          ${edge.role !== null ? `<dt>Role</dt><dd><span class="agent-role-badge">${escapeHtml(edge.role)}</span></dd>` : ""}
          ${edge.model !== null ? `<dt>Model</dt><dd><span class="agent-model-tag">${escapeHtml(edge.model)}</span></dd>` : ""}
        </dl>
        <div>
          <span class="eyebrow">MESSAGE BODY</span>
          ${renderMarkdown(edge.body, query)}
        </div>
        ${edge.changedPaths.length > 0 ? `
          <div>
            <span class="eyebrow">CHANGED FILES (${edge.changedPaths.length})</span>
            <ul class="comms-changed-paths">
              ${edge.changedPaths.map((path) => `<li><code>${escapeHtml(path)}</code></li>`).join("")}
            </ul>
          </div>` : ""}
        ${edge.rawJson !== null ? `
          <details class="prompt-block">
            <summary class="prompt-block-header">
              <span>Raw Wire JSON</span>
            </summary>
            <div class="prompt-block-body">${renderJsonTree(edge.rawJson, 2)}</div>
          </details>` : ""}
      </div>
    </aside>`;
}

function resolveSelectedEdge(
  graph: AgentCommsGraph,
  selectedId: string | null,
): AgentCommEdge | null {
  if (selectedId !== null) {
    const match = graph.visibleEdges.find((edge) => edge.id === selectedId);
    if (match !== undefined) {
      return match;
    }
  }
  return graph.visibleEdges[0] ?? null;
}

function laneCenterX(laneIndex: number): number {
  return SIDE_PAD + laneIndex * LANE_WIDTH + LANE_WIDTH / 2;
}

function isFailedEdge(edge: AgentCommEdge): boolean {
  return edge.error !== null
    || edge.status === "failed"
    || edge.status === "blocked"
    || edge.status === "saturated"
    || edge.status === "not_found_or_not_owned"
    || edge.status === "session_closing";
}

function formatSvgEdgeLabel(
  edge: AgentCommEdge,
  fromLabel: string,
  toLabel: string,
): string {
  switch (edge.kind) {
    case "spawn":
      return `Spawn ${toLabel}`;
    case "message":
      return edge.status === "woken" || edge.title.startsWith("Wake ")
        ? `Wake ${toLabel}`
        : `Message ${toLabel}`;
    case "wait_result":
      return edge.status === "queued" || edge.status === "running"
        ? `Status · ${fromLabel}`
        : `Result · ${fromLabel}`;
    case "notification":
      return `Receipt · ${fromLabel}`;
    case "cancel":
      return `Cancel ${toLabel}`;
    case "handoff":
      return `Handoff · ${toLabel}`;
  }
}

/** Conservative width estimate (px) for 11px weight-600 sans-serif SVG pill text (incl. Linux DejaVu Sans). */
function estimateSansLabelPx(text: string): number {
  let width = 0;
  for (const ch of text) {
    if (ch === " ") {
      width += 4.0;
    } else if ("iIl1.,·|:;!".includes(ch)) {
      width += 4.8;
    } else if ("mwMW@#%&".includes(ch)) {
      width += 10.2;
    } else if (ch >= "A" && ch <= "Z") {
      width += 8.6;
    } else if (ch === "…") {
      width += 11.0;
    } else {
      width += 7.4;
    }
  }
  return width * 1.12;
}

function truncateLabelToWidth(value: string, maxPx: number): string {
  if (estimateSansLabelPx(value) <= maxPx) {
    return value;
  }
  const ellipsis = "…";
  const ellipsisPx = estimateSansLabelPx(ellipsis);
  let out = "";
  for (const ch of value) {
    const candidate = `${out}${ch}`;
    if (estimateSansLabelPx(candidate) + ellipsisPx > maxPx) {
      break;
    }
    out = candidate;
  }
  const trimmed = out.trimEnd();
  return trimmed.length > 0 ? `${trimmed}${ellipsis}` : ellipsis;
}

export type { AgentCommsParticipant };
