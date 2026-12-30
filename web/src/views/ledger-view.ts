import {
  commRecordKey,
  parseSubagentNotifications,
  type AgentCommsGraph,
} from "../model/agent-comms-model.js";
import { ROOT_AGENT_KEY, agentDisplayLabel, findAgentNode } from "../model/agent-tree-model.js";
import { isFilterActive } from "../model/filter-model.js";
import type {
  AgentCommEdge,
  DensityMode,
  DerivedTrajectory,
  ViewMode,
  ViewState,
} from "../model/types.js";
import { extractToolSummary } from "../render/json-tree.js";
import {
  TRAJECTORY_LANE_VALUES,
  TRAJECTORY_RECORD_KIND_VALUES,
  type TrajectoryLane,
  type TrajectoryRecord,
  type TrajectoryRecordKind,
} from "../trajectory-contract.js";
import {
  escapeHtml,
  formatDurationMs,
  highlightPlainText,
} from "../trajectory-format.js";
import { isErrorRecord, type MessageGroup } from "../trajectory-message-model.js";

const MODE_LABELS: Readonly<Record<ViewMode, string>> = {
  turns: "Turns",
  sequence: "Sequence",
  calls: "Calls",
};

const DENSITY_LABELS: Readonly<Record<DensityMode, string>> = {
  comfortable: "Comfortable",
  compact: "Compact",
};

const LANE_LABELS: Readonly<Record<TrajectoryLane, string>> = {
  input: "Input",
  model: "Model",
  tools: "Tools",
  system: "System",
};

const KIND_LABELS: Readonly<Record<TrajectoryRecordKind, string>> = {
  user_input: "User input",
  assistant_message: "Assistant",
  tool_call: "Tool call",
  compaction: "Compaction",
  lifecycle: "Lifecycle",
};

/** Renders the dynamic filter-bar controls (sibling to the persistent search input). */
export function renderFilterControlsHtml(derived: DerivedTrajectory, state: ViewState): string {
  const { stats } = derived;
  const activeFilter = isFilterActive(state.filter);
  const selectedKind = state.filter.kinds.length === 1 ? state.filter.kinds[0] ?? "" : "";
  const allCollapsed = state.mode === "turns"
    && derived.visibleGroups.length > 0
    && derived.visibleGroups.every((group) => state.collapsedTurns.has(group.key));

  return `
    <div class="filter-bar-row">
      <div class="mode-tabs" role="tablist" aria-label="View mode">
        ${(["turns", "sequence", "calls"] as const).map((mode) => `
          <button
            type="button"
            role="tab"
            class="${state.mode === mode ? "is-active" : ""}"
            aria-selected="${state.mode === mode}"
            data-action="set-mode"
            data-mode="${mode}"
          >${MODE_LABELS[mode]}</button>`).join("")}
      </div>
      <div class="density-toggle" role="group" aria-label="Row density">
        ${(["comfortable", "compact"] as const).map((density) => `
          <button
            type="button"
            class="${state.density === density ? "is-active" : ""}"
            aria-pressed="${state.density === density}"
            data-action="set-density"
            data-density="${density}"
          >${DENSITY_LABELS[density]}</button>`).join("")}
      </div>
      ${state.mode === "turns" && derived.visibleGroups.length > 1 ? `
        <button
          type="button"
          class="btn btn-ghost"
          data-action="toggle-all-turns"
          data-collapse-all="${!allCollapsed}"
        >${allCollapsed ? "Expand all turns" : "Collapse all turns"}</button>` : ""}
      ${activeFilter ? `
        <button
          type="button"
          class="btn btn-ghost"
          data-action="reset-filters"
        >Reset filters</button>` : ""}
    </div>
    <div class="filter-bar-row">
      <div class="facet-chips" role="group" aria-label="Facet filters">
        ${TRAJECTORY_LANE_VALUES.map((lane) => {
          const active = state.filter.lanes.includes(lane);
          return `
            <button
              type="button"
              class="facet-chip ${active ? "is-active" : ""}"
              aria-pressed="${active}"
              data-action="toggle-lane"
              data-lane="${lane}"
            >${LANE_LABELS[lane]}</button>`;
        }).join("")}
        <button
          type="button"
          class="facet-chip is-error ${state.filter.errorsOnly ? "is-active" : ""}"
          aria-pressed="${state.filter.errorsOnly}"
          data-action="toggle-errors"
        >Errors (${stats.errorCount})</button>
        <button
          type="button"
          class="facet-chip ${state.filter.statuses.includes("running") ? "is-active" : ""}"
          aria-pressed="${state.filter.statuses.includes("running")}"
          data-action="toggle-status"
          data-status="running"
        >Running (${stats.runningCount})</button>
        <button
          type="button"
          class="facet-chip ${state.filter.statuses.includes("failed") ? "is-active" : ""}"
          aria-pressed="${state.filter.statuses.includes("failed")}"
          data-action="toggle-status"
          data-status="failed"
        >Failed (${stats.failedCount})</button>
      </div>
      <select class="filter-select" data-action="select-kind" aria-label="Filter by record kind">
        <option value=""${selectedKind === "" ? " selected" : ""}>All kinds</option>
        ${TRAJECTORY_RECORD_KIND_VALUES.map((kind) => `
          <option value="${kind}"${selectedKind === kind ? " selected" : ""}>${KIND_LABELS[kind]}</option>`).join("")}
      </select>
      ${derived.availableToolNames.length > 0 ? `
        <select class="filter-select" data-action="select-tool" aria-label="Filter by tool name">
          <option value=""${state.filter.toolName === null ? " selected" : ""}>All tools</option>
          ${derived.availableToolNames.map((name) => `
            <option value="${escapeHtml(name)}"${state.filter.toolName === name ? " selected" : ""}>${escapeHtml(name)}</option>`).join("")}
        </select>` : ""}
    </div>`;
}

/** Renders the ledger event list with collapsible turn groups, parallel batches, and progressive windowing. */
export function renderLedgerListHtml(
  derived: DerivedTrajectory,
  state: ViewState,
  commsGraph: AgentCommsGraph | null = null,
): string {
  const totalVisible = derived.visibleRecords.length;
  if (totalVisible === 0) {
    const filtered = isFilterActive(state.filter);
    return `
      <div class="empty-state">
        <strong>${filtered ? "No events match the active filters" : "No trajectory events yet"}</strong>
        <p>${filtered
          ? "Try clearing a lane/status filter or broadening your search query."
          : "Events will appear here automatically as the session progresses."}</p>
        ${filtered ? `<button class="btn btn-primary" type="button" data-action="reset-filters">Reset filters</button>` : ""}
      </div>`;
  }

  const limit = Math.max(state.visibleLimit, 1);
  let renderedCount = 0;
  let bodyHtml = "";

  if (state.mode === "turns") {
    const parts: string[] = [];
    for (const group of derived.visibleGroups) {
      if (renderedCount >= limit) {
        break;
      }
      const collapsed = state.collapsedTurns.has(group.key);
      const remaining = limit - renderedCount;
      const groupRecords = collapsed ? [] : group.records.slice(0, remaining);
      renderedCount += collapsed ? 0 : groupRecords.length;
      parts.push(renderTurnGroup(group, groupRecords, collapsed, derived, state, commsGraph));
    }
    bodyHtml = parts.join("");
  } else {
    const slice = derived.visibleRecords.slice(0, limit);
    renderedCount = slice.length;
    bodyHtml = renderRecordSequence(slice, derived, state, commsGraph);
  }

  const remainingTotal = countRemainingRows(derived, state, renderedCount);
  const loadMoreHtml = remainingTotal > 0
    ? `
      <div class="load-more-row">
        <span>Showing ${renderedCount} of ${totalVisible} visible events</span>
        <button class="btn" type="button" data-action="load-more">Show more</button>
      </div>`
    : "";

  return `${bodyHtml}${loadMoreHtml}`;
}

/** Renders the floating unread pill when live events arrive while follow mode is paused. */
export function renderUnreadPillHtml(state: ViewState): string {
  if (state.unreadCount <= 0) {
    return `<button class="live-unread-pill" type="button" data-action="jump-latest" hidden></button>`;
  }
  const noun = state.unreadCount === 1 ? "event" : "events";
  return `
    <button class="live-unread-pill" type="button" data-action="jump-latest">
      &#8595; ${state.unreadCount} new ${noun} &middot; Jump to latest
    </button>`;
}

function countRemainingRows(
  derived: DerivedTrajectory,
  state: ViewState,
  renderedCount: number,
): number {
  if (state.mode !== "turns") {
    return Math.max(derived.visibleRecords.length - renderedCount, 0);
  }
  let expandedTotal = 0;
  for (const group of derived.visibleGroups) {
    if (!state.collapsedTurns.has(group.key)) {
      expandedTotal += group.records.length;
    }
  }
  return Math.max(expandedTotal - renderedCount, 0);
}

function renderTurnGroup(
  group: MessageGroup,
  renderedRecords: readonly TrajectoryRecord[],
  collapsed: boolean,
  derived: DerivedTrajectory,
  state: ViewState,
  commsGraph: AgentCommsGraph | null,
): string {
  const turnCode = group.number === 0 ? "HISTORY" : `T${group.number.toString().padStart(2, "0")}`;
  const title = group.number === 0 ? "Session history" : `Turn ${group.number}`;
  const counts: string[] = [
    `${group.records.length} ${group.records.length === 1 ? "event" : "events"}`,
  ];
  if (group.tools.length > 0) {
    counts.push(`${group.tools.length} ${group.tools.length === 1 ? "tool" : "tools"}`);
  }
  if (group.errorCount > 0) {
    counts.push(`${group.errorCount} ${group.errorCount === 1 ? "error" : "errors"}`);
  }
  if (group.durationMs !== null) {
    counts.push(formatDurationMs(group.durationMs));
  }
  const seqRange = group.startSequence === group.endSequence
    ? `#${group.startSequence}`
    : `#${group.startSequence} -> #${group.endSequence}`;
  const rawPreview = group.preview !== null && group.preview.includes("<subagent-notification>")
    ? summarizeNotificationTurnPreview(group.records)
    : group.preview;
  const preview = rawPreview === null
    ? ""
    : `<span class="muted">${highlightPlainText(rawPreview, state.filter.query)}</span>`;

  return `
    <section class="turn-group ${collapsed ? "is-collapsed" : ""}" aria-label="${escapeHtml(title)}">
      <button
        class="turn-header"
        type="button"
        data-action="toggle-turn"
        data-turn-key="${escapeHtml(group.key)}"
        aria-expanded="${!collapsed}"
      >
        <span class="turn-header-left">
          <span class="turn-chevron" aria-hidden="true">&#9662;</span>
          <span class="record-badge badge-user">${turnCode}</span>
          <strong>${escapeHtml(title)}</strong>
          ${preview}
        </span>
        <span class="ledger-row-meta">
          <span>${escapeHtml(counts.join(" · "))} &middot; ${escapeHtml(seqRange)}</span>
        </span>
      </button>
      <div class="turn-body">
        ${collapsed ? "" : renderRecordSequence(renderedRecords, derived, state, commsGraph)}
      </div>
    </section>`;
}

function renderRecordSequence(
  records: readonly TrajectoryRecord[],
  derived: DerivedTrajectory,
  state: ViewState,
  commsGraph: AgentCommsGraph | null,
): string {
  const html: string[] = [];
  let index = 0;

  while (index < records.length) {
    const record = records[index];
    if (record === undefined) {
      break;
    }
    const batch = derived.batchMap.get(record.id);
    if (batch !== undefined) {
      const grouped: TrajectoryRecord[] = [record];
      let cursor = index + 1;
      while (cursor < records.length) {
        const next = records[cursor];
        if (next === undefined || derived.batchMap.get(next.id)?.batchKey !== batch.batchKey) {
          break;
        }
        grouped.push(next);
        cursor += 1;
      }
      if (grouped.length >= 2) {
        html.push(`
          <div class="parallel-batch" role="group" aria-label="Parallel tool batch of ${grouped.length} calls">
            <div class="parallel-batch-header">
              <span>Parallel batch &middot; &times;${grouped.length}</span>
              <span>#${batch.startSequence}</span>
            </div>
            ${grouped.map((member) => renderLedgerRow(member, derived, state, commsGraph)).join("")}
          </div>`);
        index = cursor;
        continue;
      }
    }
    html.push(renderLedgerRow(record, derived, state, commsGraph));
    index += 1;
  }

  return html.join("");
}

function renderLedgerRow(
  record: TrajectoryRecord,
  derived: DerivedTrajectory,
  state: ViewState,
  commsGraph: AgentCommsGraph | null,
): string {
  const selected = state.selectedRecordId === record.id;
  const isFailed = record.status === "failed" || (record.diagnostic !== null && record.status !== "cancelled");
  const isCancelled = record.status === "cancelled";
  const isRunning = record.status === "running";
  const turnNum = derived.turnNumbers.get(record.id) ?? 0;
  const turnTag = turnNum > 0 ? `T${turnNum.toString().padStart(2, "0")}` : "SYS";
  const badge = recordBadgeInfo(record);
  const query = state.filter.query;
  const title = recordDisplayTitle(record);
  const { previewHtml, chipsHtml } = renderRowEvidence(record, query);
  const linkedEdges = commsGraph?.edgesByRecordKey.get(
    commRecordKey(state.activeAgentId ?? null, record.id),
  ) ?? [];
  const subagentChipBarHtml = renderSubagentChipBarHtml(linkedEdges, state);
  const durationText = record.started_at_ms !== null && record.finished_at_ms !== null
    ? formatDurationMs(record.finished_at_ms >= record.started_at_ms ? record.finished_at_ms - record.started_at_ms : 0n)
    : record.end_sequence !== null && record.end_sequence !== record.start_sequence
      ? `#${record.start_sequence} -> #${record.end_sequence}`
      : "";

  const rowClasses = [
    "ledger-row",
    `is-${state.density}`,
    selected ? "is-selected" : "",
    isFailed ? "is-failed" : "",
    isCancelled ? "is-cancelled" : "",
    isRunning ? "is-running" : "",
  ].filter((value) => value.length > 0).join(" ");

  return `
    <div
      class="${rowClasses}"
      role="option"
      tabindex="0"
      aria-selected="${selected}"
      data-action="select-ledger"
      data-record-id="${escapeHtml(record.id)}"
    >
      <span class="ledger-row-seq">
        <strong>#${record.start_sequence}</strong>
        <small>${turnTag}</small>
      </span>
      <span class="ledger-row-main">
        <span class="ledger-row-headline">
          <span class="record-badge ${badge.className}">${badge.label}</span>
          <span class="ledger-row-title">${highlightPlainText(title, query)}</span>
        </span>
        ${previewHtml}
        ${chipsHtml}
        ${subagentChipBarHtml}
      </span>
      <span class="ledger-row-meta">
        <span class="ledger-row-status">
          <span class="status-dot status-${record.status}" aria-hidden="true"></span>
          ${escapeHtml(record.status)}
        </span>
        ${durationText.length > 0 ? `<span>${escapeHtml(durationText)}</span>` : ""}
      </span>
    </div>`;
}

function renderRowEvidence(
  record: TrajectoryRecord,
  query: string,
): { readonly previewHtml: string; readonly chipsHtml: string } {
  if (record.details.type === "tool") {
    const summary = extractToolSummary(record);
    const output = record.details.tool.output;
    const primaryLine = record.diagnostic !== null
      ? `${record.diagnostic.code}: ${record.diagnostic.message}`
      : summary.primary.length > 0
        ? summary.primary
        : output !== null
          ? compactSnippet(output.content, 180)
          : record.summary ?? "";
    const previewHtml = primaryLine.length > 0
      ? `<span class="ledger-row-preview">${highlightPlainText(primaryLine, query)}</span>`
      : "";
    const chipItems = summary.chips.slice(0, 4).map((chip) => `
      <span class="param-chip">
        <span class="param-chip-key">${escapeHtml(chip.key)}:</span>
        ${highlightPlainText(chip.value, query)}
      </span>`);
    if (output?.truncated) {
      chipItems.push(`<span class="param-chip"><span class="param-chip-key">output:</span> truncated</span>`);
    }
    const chipsHtml = chipItems.length > 0 ? `<span class="param-chips">${chipItems.join("")}</span>` : "";
    return { previewHtml, chipsHtml };
  }

  if (record.details.type === "message") {
    if (record.kind === "user_input") {
      const notifications = parseSubagentNotifications(record.details.content);
      if (notifications.length > 0) {
        const summaryText = notifications
          .map((notif) => {
            const label = notif.name ?? notif.agentId;
            const detail = notif.conclusion ?? notif.error ?? notif.status;
            return `${label}: ${compactSnippet(detail, 110)}`;
          })
          .join(" · ");
        return {
          previewHtml: `<span class="ledger-row-preview">${highlightPlainText(compactSnippet(summaryText, 240), query)}</span>`,
          chipsHtml: "",
        };
      }
    }
    const snippet = compactSnippet(record.details.content, 240);
    return {
      previewHtml: snippet.length > 0
        ? `<span class="ledger-row-preview">${highlightPlainText(snippet, query)}</span>`
        : "",
      chipsHtml: "",
    };
  }

  const line = record.diagnostic !== null
    ? `${record.diagnostic.code}: ${record.diagnostic.message}`
    : record.summary ?? "";
  const extraChip = isErrorRecord(record) && record.diagnostic !== null
    ? `<span class="param-chips"><span class="param-chip"><span class="param-chip-key">code:</span> ${escapeHtml(record.diagnostic.code)}</span></span>`
    : "";
  return {
    previewHtml: line.length > 0
      ? `<span class="ledger-row-preview">${highlightPlainText(compactSnippet(line, 220), query)}</span>`
      : "",
    chipsHtml: extraChip,
  };
}

/** Renders clickable inline `.subagent-chip-bar` pills for linked inter-agent comm edges. */
export function renderSubagentChipBarHtml(
  edges: readonly AgentCommEdge[],
  state: ViewState,
): string {
  if (edges.length === 0) {
    return "";
  }
  const ownerKey = state.activeAgentId ?? ROOT_AGENT_KEY;
  const chips: string[] = [];
  const seen = new Set<string>();

  for (const edge of edges) {
    const outgoing = edge.fromAgentId === ownerKey;
    const peerId = outgoing ? edge.toAgentId : edge.fromAgentId;
    if (peerId === ROOT_AGENT_KEY) {
      continue;
    }
    const dedupeKey = `${edge.kind}:${peerId}`;
    if (seen.has(dedupeKey)) {
      continue;
    }
    seen.add(dedupeKey);

    const node = findAgentNode(state.agentTree ?? null, peerId);
    const label = node !== null ? agentDisplayLabel(node) : peerId;
    const status = edge.status ?? node?.status ?? null;
    const isFailed = edge.error !== null || status === "failed" || status === "blocked";
    const arrow = outgoing ? "&#8594;" : "&#8592;";
    const dot = status !== null
      ? `<span class="agent-status-dot is-${escapeHtml(status)}" aria-hidden="true"></span>`
      : "";

    chips.push(`
      <button
        type="button"
        class="subagent-chip kind-${edge.kind} ${isFailed ? "is-failed" : ""}"
        data-action="navigate-agent"
        data-agent-id="${escapeHtml(peerId)}"
        title="Open ${escapeHtml(label)} (${escapeHtml(peerId)}) trajectory"
      >
        <span class="subagent-chip-arrow" aria-hidden="true">${arrow}</span>
        ${dot}
        <span>${escapeHtml(label)}</span>
      </button>`);
  }

  return chips.length > 0
    ? `<div class="subagent-chip-bar" role="group" aria-label="Linked subagents">${chips.join("")}</div>`
    : "";
}

export function recordBadgeInfo(record: TrajectoryRecord): { readonly label: string; readonly className: string } {
  switch (record.kind) {
    case "user_input":
      return { label: "USER", className: "badge-user" };
    case "assistant_message":
      return { label: "ASSISTANT", className: "badge-assistant" };
    case "tool_call":
      return { label: "TOOL", className: "badge-tool" };
    case "compaction":
      return { label: "COMPACTION", className: "badge-compaction" };
    case "lifecycle":
      return { label: "LIFECYCLE", className: "badge-lifecycle" };
  }
}

export function recordDisplayTitle(record: TrajectoryRecord): string {
  if (record.details.type === "tool" && record.details.tool.tool_name !== null) {
    return record.details.tool.tool_name;
  }
  if (record.kind === "user_input" && record.details.type === "message") {
    const notifications = parseSubagentNotifications(record.details.content);
    if (notifications.length > 0) {
      const names = notifications.map((notif) => notif.name ?? notif.agentId).join(", ");
      return `Subagent receipt · ${names}`;
    }
  }
  return record.label;
}

function summarizeNotificationTurnPreview(records: readonly TrajectoryRecord[]): string | null {
  const firstInput = records.find((record) => record.kind === "user_input" && record.details.type === "message");
  if (firstInput === undefined || firstInput.details.type !== "message") {
    return null;
  }
  const notifications = parseSubagentNotifications(firstInput.details.content);
  if (notifications.length === 0) {
    return null;
  }
  return `Subagent receipt · ${notifications.map((notif) => `${notif.name ?? notif.agentId} (${notif.status})`).join(", ")}`;
}

function compactSnippet(value: string, maxChars: number): string {
  const collapsed = value.replace(/\s+/g, " ").trim();
  return collapsed.length > maxChars ? `${collapsed.slice(0, maxChars - 1)}…` : collapsed;
}
