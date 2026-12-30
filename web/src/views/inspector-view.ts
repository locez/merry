import {
  commRecordKey,
  parseSubagentNotifications,
  type AgentCommsGraph,
} from "../model/agent-comms-model.js";
import { buildToolOutputApiUrl } from "../model/api-client.js";
import {
  INSPECTOR_TABS,
  type AgentCommEdge,
  type DerivedTrajectory,
  type InspectorTab,
  type ParsedSubagentNotification,
  type ToolOutputFetchState,
  type ViewState,
} from "../model/types.js";
import {
  detectDiffPayload,
  renderDiffDocument,
  renderPatchEnvelope,
} from "../render/diff-render.js";
import { extractToolSummary, renderJsonTree } from "../render/json-tree.js";
import { renderMarkdown } from "../render/markdown-render.js";
import type { ToolSpec, TrajectoryRecord } from "../trajectory-contract.js";
import {
  escapeHtml,
  formatBytes,
  formatDurationMs,
  formatJsonContent,
  formatTimestamp,
  renderCodeContent,
} from "../trajectory-format.js";
import {
  recordBadgeInfo,
  recordDisplayTitle,
  renderSubagentChipBarHtml,
} from "./ledger-view.js";

const TAB_LABELS: Readonly<Record<InspectorTab, string>> = {
  summary: "Summary",
  payload: "Payload",
  result: "Result",
  schema: "Schema",
  timing: "Timing",
};

/** Renders the inspector panel (empty state or active record across its 5 tabs). */
export function renderInspectorHtml(
  derived: DerivedTrajectory | null,
  state: ViewState,
  commsGraph: AgentCommsGraph | null = null,
): string {
  if (derived === null || state.selectedRecordId === null) {
    return `
      <div class="inspector-body">
        <div class="empty-state">
          <p class="eyebrow">RECORD INSPECTOR</p>
          <strong>No event selected</strong>
          <p>Select any timeline span or ledger row, or press <kbd>j</kbd> / <kbd>k</kbd> to step through events.</p>
        </div>
      </div>`;
  }

  const record = derived.recordById.get(state.selectedRecordId);
  if (record === undefined) {
    return `
      <div class="inspector-body">
        <div class="empty-state">
          <p class="eyebrow">RECORD INSPECTOR</p>
          <strong>Selected event unavailable</strong>
          <p>The selected record is no longer present in this snapshot.</p>
        </div>
      </div>`;
  }

  const badge = recordBadgeInfo(record);
  const title = recordDisplayTitle(record);
  const turnNum = derived.turnNumbers.get(record.id) ?? 0;
  const turnCaption = turnNum > 0 ? ` · T${turnNum.toString().padStart(2, "0")}` : "";
  const spec = resolveSpec(record, derived.toolSpecByName);

  return `
    <div class="inspector-header">
      <div class="inspector-header-title">
        <p class="eyebrow">${badge.label} &middot; #${record.start_sequence}${turnCaption}</p>
        <h2>${escapeHtml(title)}</h2>
      </div>
      <div class="inspector-header-actions">
        <button
          class="icon-btn"
          type="button"
          data-action="copy-permalink"
          data-record-id="${escapeHtml(record.id)}"
          title="Copy deep link to this record"
          aria-label="Copy deep link to this record"
        >#</button>
        <button
          class="icon-btn ${state.inspectorWide ? "btn-active" : ""}"
          type="button"
          data-action="toggle-inspector-wide"
          aria-pressed="${state.inspectorWide}"
          title="${state.inspectorWide ? "Standard inspector width" : "Expand inspector width"}"
          aria-label="Toggle wide inspector"
        >${state.inspectorWide ? "&#8690;" : "&#8689;"}</button>
        <button
          class="icon-btn"
          type="button"
          data-action="clear-selection"
          title="Close inspector (Esc)"
          aria-label="Close inspector"
        >&times;</button>
      </div>
    </div>
    <div class="inspector-tabs" role="tablist" aria-label="Inspector sections">
      ${INSPECTOR_TABS.map((tab, index) => {
        const active = tab === state.inspectorTab;
        const muted = isTabMuted(tab, record, spec);
        return `
          <button
            class="inspector-tab ${active ? "is-active" : ""} ${muted ? "is-muted" : ""}"
            type="button"
            role="tab"
            aria-selected="${active}"
            data-action="set-tab"
            data-tab="${tab}"
            title="${TAB_LABELS[tab]} (${index + 1})"
          >${TAB_LABELS[tab]}</button>`;
      }).join("")}
    </div>
    <div class="inspector-body">
      ${renderActiveTab(record, state.inspectorTab, derived, state, spec, commsGraph)}
    </div>`;
}

function isTabMuted(tab: InspectorTab, record: TrajectoryRecord, spec: ToolSpec | null): boolean {
  if (tab === "result") {
    return record.details.type !== "tool" || record.details.tool.output === null;
  }
  if (tab === "schema") {
    return spec === null;
  }
  if (tab === "payload") {
    return record.details.type === "none" && record.summary === null;
  }
  return false;
}

function renderActiveTab(
  record: TrajectoryRecord,
  tab: InspectorTab,
  derived: DerivedTrajectory,
  state: ViewState,
  spec: ToolSpec | null,
  commsGraph: AgentCommsGraph | null,
): string {
  switch (tab) {
    case "summary":
      return renderSummaryTab(record, derived, state, spec, commsGraph);
    case "payload":
      return renderPayloadTab(record, state);
    case "result":
      return renderResultTab(record, state);
    case "schema":
      return renderSchemaTab(spec);
    case "timing":
      return renderTimingTab(record, derived);
  }
}

function renderSummaryTab(
  record: TrajectoryRecord,
  derived: DerivedTrajectory,
  state: ViewState,
  spec: ToolSpec | null,
  commsGraph: AgentCommsGraph | null,
): string {
  const badge = recordBadgeInfo(record);
  const turnNum = derived.turnNumbers.get(record.id) ?? 0;
  const duration = record.started_at_ms !== null && record.finished_at_ms !== null
    ? formatDurationMs(record.finished_at_ms >= record.started_at_ms ? record.finished_at_ms - record.started_at_ms : 0n)
    : "Not recorded";
  const parentRecord = record.parent_id === null ? undefined : derived.recordById.get(record.parent_id);
  const children = derived.childrenMap.get(record.id) ?? [];
  const batch = derived.batchMap.get(record.id);
  const linkedEdges = commsGraph?.edgesByRecordKey.get(
    commRecordKey(state.activeAgentId ?? null, record.id),
  ) ?? [];

  const quickJumps: string[] = [];
  if (record.details.type !== "none") {
    quickJumps.push(`<button class="btn" type="button" data-action="set-tab" data-tab="payload">Open Payload</button>`);
  }
  if (record.details.type === "tool" && record.details.tool.output !== null) {
    quickJumps.push(`<button class="btn" type="button" data-action="set-tab" data-tab="result">Open Result</button>`);
  }
  if (spec !== null) {
    quickJumps.push(`<button class="btn" type="button" data-action="set-tab" data-tab="schema">Schema</button>`);
  }

  return `
    <div class="filter-bar-row">
      <span class="status-pill status-${record.status}">${escapeHtml(record.status)}</span>
      <span class="record-badge ${badge.className}">${badge.label}</span>
      <span class="summary-triggers">${quickJumps.join("")}</span>
    </div>
    ${renderDiagnosticBanner(record)}
    ${renderLinkedCommsCard(linkedEdges, state)}
    <dl class="detail-grid">
      <dt>Record ID</dt>
      <dd>
        <code>${escapeHtml(record.id)}</code>
        <button class="copy-btn" type="button" data-action="copy-text" data-copy-text="${escapeHtml(record.id)}" data-copy-label="record ID">Copy</button>
      </dd>
      <dt>Sequence</dt>
      <dd>${escapeHtml(formatSequenceSpan(record))} (order ${record.sequence_order})</dd>
      <dt>Turn</dt>
      <dd>${turnNum > 0 ? `Turn ${turnNum}` : "Session prelude"}</dd>
      <dt>Duration</dt>
      <dd>${escapeHtml(duration)}</dd>
      <dt>Parent</dt>
      <dd>${renderParentLink(record.parent_id, parentRecord)}</dd>
      ${children.length > 0 ? `
        <dt>Children</dt>
        <dd class="facet-chips">${renderChildLinks(children, derived)}</dd>` : ""}
      ${record.tool_call_id !== null ? `
        <dt>Tool call ID</dt>
        <dd>
          <code>${escapeHtml(record.tool_call_id)}</code>
          <button class="copy-btn" type="button" data-action="copy-text" data-copy-text="${escapeHtml(record.tool_call_id)}" data-copy-label="tool call ID">Copy</button>
        </dd>` : ""}
      ${batch !== undefined ? `
        <dt>Parallel batch</dt>
        <dd>Call ${batch.index + 1} of ${batch.size} at #${batch.startSequence}</dd>` : ""}
    </dl>
    ${renderSummaryPreview(record, state)}`;
}

function renderSummaryPreview(record: TrajectoryRecord, state: ViewState): string {
  if (record.details.type === "message") {
    const content = record.details.content;
    if (record.kind === "user_input") {
      const notifications = parseSubagentNotifications(content);
      if (notifications.length > 0) {
        return `
          <div>
            <div class="overview-header">
              <span class="eyebrow">SUBAGENT COMPLETION RECEIPTS (${notifications.length})</span>
              <button class="btn" type="button" data-action="set-tab" data-tab="payload">Open Full Receipt</button>
            </div>
            ${renderNotificationCardsHtml(notifications, state.filter.query, true)}
          </div>`;
      }
    }
    const isLong = content.length > 650;
    const snippet = isLong ? `${content.slice(0, 650)}\n\n…` : content;
    return `
      <div>
        <div class="overview-header">
          <span class="eyebrow">MESSAGE PREVIEW</span>
          ${isLong ? `<button class="btn" type="button" data-action="set-tab" data-tab="payload">Read full message</button>` : ""}
        </div>
        ${renderMarkdown(snippet, state.filter.query)}
      </div>`;
  }

  if (record.details.type === "tool") {
    const summary = extractToolSummary(record);
    const diff = detectDiffPayload(record);
    const output = record.details.tool.output;
    return `
      <div class="tool-spec-card">
        <div class="tool-spec-header">
          <span class="eyebrow">TOOL EVIDENCE SUMMARY</span>
          ${diff !== null ? `<button class="btn" type="button" data-action="set-tab" data-tab="payload">Inspect Diff</button>` : ""}
        </div>
        ${summary.primary.length > 0 ? `<p class="tool-spec-desc">${escapeHtml(summary.primary)}</p>` : ""}
        ${summary.chips.length > 0 ? `
          <div class="param-chips">
            ${summary.chips.map((chip) => `<span class="param-chip"><span class="param-chip-key">${escapeHtml(chip.key)}:</span> ${escapeHtml(chip.value)}</span>`).join("")}
          </div>` : ""}
        ${diff !== null ? `
          <div class="diff-summary">
            <span>${diff.files.length} ${diff.files.length === 1 ? "file" : "files"} in patch</span>
            <span class="diff-stats">
              <span class="diff-stat-add">+${diff.totalAdditions}</span>
              <span class="diff-stat-del">-${diff.totalDeletions}</span>
            </span>
          </div>` : ""}
        ${output !== null ? `
          <div class="filter-bar-row">
            <span class="muted">Result (${output.kind}${output.truncated ? ", truncated preview" : ""}): ${escapeHtml(output.content.replace(/\s+/g, " ").trim().slice(0, 140))}</span>
            <button class="btn" type="button" data-action="set-tab" data-tab="result">Open Result</button>
          </div>` : `<p class="muted">No tool output recorded yet.</p>`}
      </div>`;
  }

  if (record.summary !== null) {
    return `
      <div class="tool-spec-card">
        <span class="eyebrow">EVENT SUMMARY</span>
        <p class="tool-spec-desc">${escapeHtml(record.summary)}</p>
      </div>`;
  }
  return "";
}

function renderPayloadTab(record: TrajectoryRecord, state: ViewState): string {
  if (record.details.type === "message") {
    const mode = state.renderModeByRecord.get(record.id) ?? "rendered";
    const content = record.details.content;
    const notifications = record.kind === "user_input" ? parseSubagentNotifications(content) : [];
    const renderedContent = notifications.length > 0
      ? renderNotificationCardsHtml(notifications, state.filter.query, false)
      : renderMarkdown(content, state.filter.query);
    return `
      <div class="filter-bar-row">
        <div class="view-mode-toggle" role="group" aria-label="Message view mode">
          <button
            type="button"
            class="${mode === "rendered" ? "is-active" : ""}"
            aria-pressed="${mode === "rendered"}"
            data-action="set-render-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-render-mode="rendered"
          >Rendered</button>
          <button
            type="button"
            class="${mode === "raw" ? "is-active" : ""}"
            aria-pressed="${mode === "raw"}"
            data-action="set-render-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-render-mode="raw"
          >Raw</button>
        </div>
        <button
          class="copy-btn"
          type="button"
          data-action="copy-text"
          data-copy-text="${escapeHtml(content)}"
          data-copy-label="message"
        >Copy message</button>
      </div>
      ${mode === "rendered"
        ? renderedContent
        : `<pre class="code-block"><code>${renderCodeContent(content, "text")}</code></pre>`}`;
  }

  if (record.details.type === "tool") {
    const rawArgs = record.details.tool.arguments_json.length > 0
      ? formatJsonContent(record.details.tool.arguments_json)
      : JSON.stringify(record.details.tool.arguments, null, 2);
    const diff = detectDiffPayload(record);
    const renderMode = state.renderModeByRecord.get(record.id) ?? "rendered";
    const jsonMode = state.jsonModeByRecord.get(record.id) ?? "tree";
    const showDiff = diff !== null && renderMode === "rendered";

    return `
      <div class="filter-bar-row">
        <div class="view-mode-toggle" role="group" aria-label="Payload format">
          ${diff !== null ? `
            <button
              type="button"
              class="${showDiff ? "is-active" : ""}"
              aria-pressed="${showDiff}"
              data-action="set-render-mode"
              data-record-id="${escapeHtml(record.id)}"
              data-render-mode="rendered"
            >Diff</button>` : ""}
          <button
            type="button"
            class="${!showDiff && jsonMode === "tree" ? "is-active" : ""}"
            aria-pressed="${!showDiff && jsonMode === "tree"}"
            data-action="set-json-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-json-mode="tree"
          >JSON Tree</button>
          <button
            type="button"
            class="${!showDiff && jsonMode === "raw" ? "is-active" : ""}"
            aria-pressed="${!showDiff && jsonMode === "raw"}"
            data-action="set-json-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-json-mode="raw"
          >Raw JSON</button>
        </div>
        <button
          class="copy-btn"
          type="button"
          data-action="copy-text"
          data-copy-text="${escapeHtml(rawArgs)}"
          data-copy-label="tool arguments"
        >Copy JSON</button>
      </div>
      ${showDiff && diff !== null
        ? renderDiffDocument(diff)
        : jsonMode === "tree"
          ? renderJsonTree(rawArgs)
          : `<pre class="code-block"><code>${renderCodeContent(rawArgs, "json")}</code></pre>`}`;
  }

  if (record.summary !== null) {
    return `
      <div class="filter-bar-row">
        <span class="eyebrow">EVENT PAYLOAD</span>
        <button
          class="copy-btn"
          type="button"
          data-action="copy-text"
          data-copy-text="${escapeHtml(record.summary)}"
          data-copy-label="event summary"
        >Copy</button>
      </div>
      <pre class="code-block"><code>${renderCodeContent(record.summary, "text")}</code></pre>`;
  }

  return `
    <div class="empty-state">
      <strong>No payload attached</strong>
      <p>This lifecycle record carries metadata only.</p>
    </div>`;
}

function renderResultTab(record: TrajectoryRecord, state: ViewState): string {
  if (record.details.type !== "tool" || record.details.tool.output === null) {
    return `
      <div class="empty-state">
        <strong>No tool result attached</strong>
        <p>${record.details.type === "tool"
          ? "The tool call has not recorded an output payload yet."
          : "Only tool call records carry tool outputs."}</p>
      </div>`;
  }

  const previewOutput = record.details.tool.output;
  const callId = record.tool_call_id;
  const fetchState: ToolOutputFetchState | undefined = callId === null
    ? undefined
    : state.toolOutputs.get(callId);
  const activeContent = fetchState?.status === "loaded" ? fetchState.output.content : previewOutput.content;
  const activeKind = fetchState?.status === "loaded" ? fetchState.output.kind : previewOutput.kind;
  const jsonMode = state.jsonModeByRecord.get(record.id) ?? "tree";
  const renderMode = state.renderModeByRecord.get(record.id) ?? "rendered";
  const envelopeHtml = activeKind === "json" ? renderPatchEnvelope(activeContent) : null;
  const showEnvelope = envelopeHtml !== null && renderMode === "rendered";

  const truncationBar = renderTruncationBar(state, callId, previewOutput.truncated, fetchState, activeKind);

  return `
    ${renderDiagnosticBanner(record)}
    ${truncationBar}
    <div class="filter-bar-row">
      <div class="view-mode-toggle" role="group" aria-label="Result format">
        ${envelopeHtml !== null ? `
          <button
            type="button"
            class="${showEnvelope ? "is-active" : ""}"
            aria-pressed="${showEnvelope}"
            data-action="set-render-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-render-mode="rendered"
          >Patch Summary</button>` : ""}
        ${activeKind === "json" ? `
          <button
            type="button"
            class="${!showEnvelope && jsonMode === "tree" ? "is-active" : ""}"
            aria-pressed="${!showEnvelope && jsonMode === "tree"}"
            data-action="set-json-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-json-mode="tree"
          >JSON Tree</button>
          <button
            type="button"
            class="${!showEnvelope && jsonMode === "raw" ? "is-active" : ""}"
            aria-pressed="${!showEnvelope && jsonMode === "raw"}"
            data-action="set-json-mode"
            data-record-id="${escapeHtml(record.id)}"
            data-json-mode="raw"
          >Raw JSON</button>` : `<span class="eyebrow">TEXT OUTPUT</span>`}
      </div>
      <button
        class="copy-btn"
        type="button"
        data-action="copy-text"
        data-copy-text="${escapeHtml(activeContent)}"
        data-copy-label="tool output"
      >Copy output</button>
    </div>
    ${showEnvelope && envelopeHtml !== null
      ? envelopeHtml
      : activeKind === "json"
        ? jsonMode === "tree"
          ? renderJsonTree(activeContent)
          : `<pre class="code-block"><code>${renderCodeContent(activeContent, "json")}</code></pre>`
        : `<pre class="code-block"><code>${renderCodeContent(activeContent, "text")}</code></pre>`}`;
}

function renderTruncationBar(
  state: ViewState,
  callId: string | null,
  isPreviewTruncated: boolean,
  fetchState: ToolOutputFetchState | undefined,
  kind: "text" | "json",
): string {
  if (callId === null || (!isPreviewTruncated && fetchState === undefined)) {
    return "";
  }
  const sessionId = state.sessionId;
  const serverDownload = (state.capabilities?.tool_output_download ?? false) && sessionId !== null;
  const downloadControl = serverDownload
    ? `<a class="btn" href="${escapeHtml(buildToolOutputApiUrl(sessionId, state.activeAgentId ?? null, callId, true))}" download>Download raw</a>`
    : `<button class="btn" type="button" data-action="download-tool-output" data-tool-call-id="${escapeHtml(callId)}" data-output-kind="${kind}">Download</button>`;

  if (fetchState?.status === "loading") {
    return `
      <div class="truncated-output-bar">
        <span>Loading full tool output from local service...</span>
      </div>`;
  }
  if (fetchState?.status === "loaded") {
    const sizeText = formatBytes(fetchState.output.byte_length);
    const bounded = fetchState.output.truncated ? " (bounded at server limit)" : "";
    return `
      <div class="truncated-output-bar">
        <span>Loaded full output &middot; ${escapeHtml(sizeText)}${bounded}</span>
        ${downloadControl}
      </div>`;
  }
  if (fetchState?.status === "error") {
    return `
      <div class="diagnostic-banner">
        <code>OUTPUT_LOAD_FAILED</code>
        <p>${escapeHtml(fetchState.message)}</p>
        <button class="btn" type="button" data-action="load-tool-output" data-tool-call-id="${escapeHtml(callId)}">Retry</button>
      </div>`;
  }
  return `
    <div class="truncated-output-bar">
      <span>Snapshot preview is truncated at 4 KiB.</span>
      <div class="topbar-actions">
        <button class="btn btn-primary" type="button" data-action="load-tool-output" data-tool-call-id="${escapeHtml(callId)}">Load full output</button>
        ${downloadControl}
      </div>
    </div>`;
}

function renderSchemaTab(spec: ToolSpec | null): string {
  if (spec === null) {
    return `
      <div class="empty-state">
        <strong>No tool schema for this event</strong>
        <p>Select a tool call record, or browse all registered session tools.</p>
        <button class="btn" type="button" data-action="open-modal" data-modal="tools">Open Tool Catalog</button>
      </div>`;
  }
  const schemaJson = JSON.stringify(spec.input_schema, null, 2) ?? "null";
  return `
    <div class="tool-spec-card">
      <div class="tool-spec-header">
        <span class="tool-spec-name">${escapeHtml(spec.name)}</span>
        <div class="topbar-actions">
          ${spec.strict !== false ? `<span class="tool-spec-badge">Strict</span>` : ""}
          <button
            class="copy-btn"
            type="button"
            data-action="copy-text"
            data-copy-text="${escapeHtml(schemaJson)}"
            data-copy-label="tool schema"
          >Copy schema</button>
        </div>
      </div>
      <p class="tool-spec-desc">${escapeHtml(spec.description)}</p>
      <div class="tool-spec-schema">
        ${renderJsonTree(schemaJson, 3)}
      </div>
    </div>`;
}

function renderTimingTab(record: TrajectoryRecord, derived: DerivedTrajectory): string {
  const hasStart = record.started_at_ms !== null;
  const hasEnd = record.finished_at_ms !== null;
  const durationLabel = hasStart && hasEnd && record.started_at_ms !== null && record.finished_at_ms !== null
    ? formatDurationMs(record.finished_at_ms >= record.started_at_ms ? record.finished_at_ms - record.started_at_ms : 0n)
    : hasStart
      ? "In progress"
      : "Timing not recorded";
  const turnNum = derived.turnNumbers.get(record.id) ?? 0;
  const batch = derived.batchMap.get(record.id);

  return `
    <div class="tool-spec-card">
      <span class="eyebrow">WALL-CLOCK DURATION</span>
      <h2>${escapeHtml(durationLabel)}</h2>
    </div>
    <dl class="detail-grid">
      <dt>Started</dt>
      <dd>${record.started_at_ms === null ? "Not recorded" : escapeHtml(formatTimestamp(record.started_at_ms))}</dd>
      <dt>Finished</dt>
      <dd>${record.finished_at_ms === null ? "Not recorded" : escapeHtml(formatTimestamp(record.finished_at_ms))}</dd>
      <dt>Sequence span</dt>
      <dd>${escapeHtml(formatSequenceSpan(record))}</dd>
      <dt>Sequence order</dt>
      <dd>${record.sequence_order}</dd>
      <dt>Logical turn</dt>
      <dd>${turnNum > 0 ? `Turn ${turnNum}` : "Prelude"}</dd>
    </dl>
    ${batch !== undefined ? `
      <div class="tool-spec-card">
        <span class="eyebrow">PARALLEL BATCH SIBLINGS (&times;${batch.size})</span>
        <div class="facet-chips">
          ${batch.recordIds.map((siblingId) => {
            const sibling = derived.recordById.get(siblingId);
            const label = sibling === undefined ? siblingId : `${recordDisplayTitle(sibling)} (${sibling.status})`;
            return `
              <button
                class="parent-link"
                type="button"
                data-action="select-record"
                data-record-id="${escapeHtml(siblingId)}"
              >${escapeHtml(label)}</button>`;
          }).join("")}
        </div>
      </div>` : ""}`;
}

function renderLinkedCommsCard(edges: readonly AgentCommEdge[], state: ViewState): string {
  if (edges.length === 0) {
    return "";
  }
  const firstEdge = edges[0];
  const chipBar = renderSubagentChipBarHtml(edges, state);
  return `
    <div class="tool-spec-card">
      <div class="tool-spec-header">
        <span class="eyebrow">INTER-AGENT COMMUNICATION (${edges.length})</span>
        ${firstEdge !== undefined ? `
          <button
            class="btn"
            type="button"
            data-action="open-comm-for-record"
            data-edge-id="${escapeHtml(firstEdge.id)}"
          >View in Agent Comms</button>` : ""}
      </div>
      ${chipBar}
    </div>`;
}

function renderNotificationCardsHtml(
  notifications: readonly ParsedSubagentNotification[],
  query: string,
  compact: boolean,
): string {
  const cards = notifications.map((notif) => {
    const label = notif.name ?? notif.agentId;
    const statusClass = `is-${escapeHtml(notif.status)}`;
    const conclusionText = notif.conclusion !== null && compact && notif.conclusion.length > 500
      ? `${notif.conclusion.slice(0, 500)}\n\n…`
      : notif.conclusion;

    return `
      <article class="subagent-notification-card ${statusClass}">
        <div class="subagent-notification-header">
          <div class="subagent-notification-identity">
            <span class="agent-status-dot ${statusClass}" aria-hidden="true"></span>
            <strong>${escapeHtml(label)}</strong>
            ${label !== notif.agentId ? `<code>${escapeHtml(notif.agentId)}</code>` : ""}
            ${notif.role !== null ? `<span class="agent-role-badge">${escapeHtml(notif.role)}</span>` : ""}
            ${notif.model !== null ? `<span class="agent-model-tag">${escapeHtml(notif.model)}</span>` : ""}
            <span class="status-pill status-${escapeHtml(notif.status)}">${escapeHtml(notif.status)}</span>
          </div>
          <button
            type="button"
            class="btn"
            data-action="navigate-agent"
            data-agent-id="${escapeHtml(notif.agentId)}"
          >Open Agent Trajectory &#8594;</button>
        </div>
        <div class="subagent-notification-body">
          ${notif.error !== null ? `
            <div class="diagnostic-banner" role="alert">
              <code>SUBAGENT_ERROR</code>
              <p>${escapeHtml(notif.error)}</p>
            </div>` : ""}
          ${conclusionText !== null ? renderMarkdown(conclusionText, query) : ""}
          ${notif.changedPaths.length > 0 ? `
            <div class="subagent-notification-paths" aria-label="Changed paths">
              ${notif.changedPaths.map((path) => `<code>${escapeHtml(path)}</code>`).join("")}
            </div>` : ""}
          ${!compact && notif.structuredOutput !== null ? `
            <details class="prompt-block">
              <summary class="prompt-block-header"><span>Structured Output</span></summary>
              <div class="prompt-block-body">${renderJsonTree(notif.structuredOutput, 2)}</div>
            </details>` : ""}
          ${notif.failedToolCalls !== null && notif.failedToolCalls > 0 ? `
            <span class="muted">${notif.failedToolCalls} failed tool ${notif.failedToolCalls === 1 ? "call" : "calls"}</span>` : ""}
          ${!compact && notif.continueNote !== null ? `<p class="muted">${escapeHtml(notif.continueNote)}</p>` : ""}
        </div>
      </article>`;
  }).join("");

  return `<div class="subagent-notification-list">${cards}</div>`;
}

function renderDiagnosticBanner(record: TrajectoryRecord): string {
  if (record.diagnostic === null) {
    return "";
  }
  return `
    <div class="diagnostic-banner" role="alert">
      <code>${escapeHtml(record.diagnostic.code)}</code>
      <p>${escapeHtml(record.diagnostic.message)}</p>
    </div>`;
}

function renderParentLink(parentId: string | null, parent: TrajectoryRecord | undefined): string {
  if (parentId === null) {
    return "Session root";
  }
  const label = parent === undefined ? parentId : `${recordDisplayTitle(parent)} (#${parent.start_sequence})`;
  return `
    <button
      class="parent-link"
      type="button"
      data-action="select-record"
      data-record-id="${escapeHtml(parentId)}"
      title="Jump to parent record ${escapeHtml(parentId)}"
    >&#8593; ${escapeHtml(label)}</button>`;
}

function renderChildLinks(childIds: readonly string[], derived: DerivedTrajectory): string {
  const shown = childIds.slice(0, 6);
  const buttons = shown.map((childId) => {
    const child = derived.recordById.get(childId);
    const label = child === undefined ? childId : `${recordDisplayTitle(child)} (#${child.start_sequence})`;
    return `
      <button
        class="parent-link"
        type="button"
        data-action="select-record"
        data-record-id="${escapeHtml(childId)}"
      >${escapeHtml(label)}</button>`;
  });
  if (childIds.length > shown.length) {
    buttons.push(`<span class="muted">+${childIds.length - shown.length} more</span>`);
  }
  return buttons.join("");
}

function resolveSpec(
  record: TrajectoryRecord,
  toolSpecByName: ReadonlyMap<string, ToolSpec>,
): ToolSpec | null {
  if (record.details.type !== "tool" || record.details.tool.tool_name === null) {
    return null;
  }
  return toolSpecByName.get(record.details.tool.tool_name) ?? null;
}

function formatSequenceSpan(record: TrajectoryRecord): string {
  return record.end_sequence === null || record.end_sequence === record.start_sequence
    ? `#${record.start_sequence}`
    : `#${record.start_sequence} -> #${record.end_sequence}`;
}
