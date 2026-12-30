import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_FILTER, deriveTrajectoryView } from "../dist/model/filter-model.js";
import { renderHeaderHtml, renderReconnectBannerHtml } from "../dist/views/header-view.js";
import { renderInspectorHtml } from "../dist/views/inspector-view.js";
import {
  renderFilterControlsHtml,
  renderLedgerListHtml,
  renderUnreadPillHtml,
} from "../dist/views/ledger-view.js";
import {
  renderModalBodyHtml,
  renderModalFrameHtml,
  renderSessionDirectoryHtml,
} from "../dist/views/overlays-view.js";
import { renderSummaryHtml } from "../dist/views/summary-view.js";
import { renderTimelineHtml } from "../dist/views/timeline-view.js";

function sampleSnapshot() {
  return {
    session_id: "sess-ui",
    revision: 8n,
    latest_sequence: 15n,
    closed: false,
    prompt: {
      stable_blocks: [
        { id: "p-1", sequence_order: 0, content: "<merry_project_rules>\nFollow AGENTS.md\n</merry_project_rules>" },
      ],
      dynamic_context_count: 2n,
      latest_dynamic_sequence: 14n,
    },
    tool_specs: [
      { name: "read_file", description: "Read a file", input_schema: { type: "object" } },
      { name: "apply_patch", description: "Apply patch", input_schema: { type: "object" }, strict: false },
    ],
    records: [
      {
        id: "u-1",
        lane: "input",
        kind: "user_input",
        label: "User input",
        summary: "Update README",
        status: "completed",
        start_sequence: 1n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 1n,
        parent_id: null,
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 1000n,
        finished_at_ms: 1050n,
        details: { type: "message", content: "# Please update `README.md`\n\n- Keep it **concise**." },
      },
      {
        id: "t-1",
        lane: "tools",
        kind: "tool_call",
        label: "Read file",
        summary: "read_file()",
        status: "succeeded",
        start_sequence: 2n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 3n,
        parent_id: "u-1",
        tool_call_id: "call-read",
        diagnostic: null,
        started_at_ms: 1100n,
        finished_at_ms: 1400n,
        details: {
          type: "tool",
          tool: {
            tool_name: "read_file",
            arguments: { path: "README.md" },
            arguments_json: '{"path":"README.md"}',
            output: { kind: "text", content: "preview content...", truncated: true },
          },
        },
      },
      {
        id: "t-2",
        lane: "tools",
        kind: "tool_call",
        label: "Apply patch",
        summary: "apply_patch()",
        status: "failed",
        start_sequence: 2n,
        sequence_order: 1,
        turn_id: 1n,
        end_sequence: 4n,
        parent_id: "u-1",
        tool_call_id: "call-patch",
        diagnostic: { code: "E_PATCH", message: "hunk mismatch <script>alert(1)</script>" },
        started_at_ms: 1150n,
        finished_at_ms: 2150n,
        details: {
          type: "tool",
          tool: {
            tool_name: "apply_patch",
            arguments: { patch: "*** Begin Patch\n*** Update File: README.md\n@@\n-old\n+new\n*** End Patch" },
            arguments_json: JSON.stringify({ patch: "*** Begin Patch\n*** Update File: README.md\n@@\n-old\n+new\n*** End Patch" }),
            output: {
              kind: "json",
              content: '{"ok":true,"tool":"apply_patch","changes":[{"path":"README.md","op":"update","hunks":1,"lines_before":1,"lines_after":1,"bytes_before":4,"bytes_after":4}]}',
              truncated: false,
            },
          },
        },
      },
      {
        id: "c-1",
        lane: "system",
        kind: "compaction",
        label: "Compaction",
        summary: "Context checkpoint installed: ckpt-1",
        status: "completed",
        start_sequence: 10n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 11n,
        parent_id: "u-1",
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 2500n,
        finished_at_ms: 3000n,
        details: { type: "none" },
      },
    ],
  };
}

function sampleState(overrides = {}) {
  const snapshot = sampleSnapshot();
  return {
    route: "session",
    sessionId: snapshot.session_id,
    snapshot,
    sessions: [
      {
        session_id: "sess-ui",
        closed: false,
        revision: 8n,
        latest_sequence: 15n,
        record_count: 4,
        turn_count: 1,
        tool_call_count: 2,
        failed_count: 1,
        running_count: 0,
        preview: "Update README",
        started_at_ms: 1000n,
        finished_at_ms: 3000n,
      },
    ],
    capabilities: {
      api_version: "v1",
      routes: ["/api/v1/sessions"],
      session_list: true,
      tool_output_download: true,
    },
    selectedRecordId: "t-2",
    connection: "live",
    errorMessage: null,
    mode: "turns",
    density: "comfortable",
    theme: "dark",
    timelineScale: "time",
    timelineCollapsed: false,
    inspectorTab: "summary",
    filter: DEFAULT_FILTER,
    followLive: true,
    unreadCount: 0,
    collapsedTurns: new Set(),
    inspectorWide: false,
    inspectorSplitPercent: 44,
    inspectorDrawerOpen: false,
    activeModal: null,
    promptQuery: "",
    toolCatalogQuery: "",
    renderModeByRecord: new Map(),
    jsonModeByRecord: new Map(),
    toolOutputs: new Map(),
    visibleLimit: 120,
    toastMessage: null,
    ...overrides,
  };
}

test("header, summary, and timeline render live status, duration, error filter, and zero inline handlers", () => {
  const state = sampleState({ connection: "error", errorMessage: "SSE interrupted" });
  const derived = deriveTrajectoryView(state.snapshot, {
    mode: state.mode,
    filter: state.filter,
    timelineScale: state.timelineScale,
    selectedRecordId: state.selectedRecordId,
  });

  const headerHtml = renderHeaderHtml(state);
  const bannerHtml = renderReconnectBannerHtml(state);
  const summaryHtml = renderSummaryHtml(state.snapshot, derived, state);
  const timelineHtml = renderTimelineHtml(derived, state);

  assert.match(headerHtml, /<select class="session-switcher"/);
  assert.match(headerHtml, /data-action="cycle-theme"/);
  assert.match(headerHtml, /data-action="export-json"/);
  assert.match(bannerHtml, /SSE interrupted/);
  assert.match(summaryHtml, /2\.00 s|2\.0 s|2000 ms|2s/);
  assert.match(summaryHtml, /Errors 1/);
  assert.match(summaryHtml, /System Prompt \(1\)/);
  assert.match(summaryHtml, /Tool Specs \(2\)/);
  assert.match(timelineHtml, /timeline-turn-band/);
  assert.match(timelineHtml, /is-failed/);
  assert.doesNotMatch(headerHtml + summaryHtml + timelineHtml, /\bonclick=/i);
});

test("ledger groups parallel tool batches, distinguishes compaction badges, and highlights search matches", () => {
  const state = sampleState({
    filter: { ...DEFAULT_FILTER, query: "README" },
    unreadCount: 3,
  });
  const derived = deriveTrajectoryView(state.snapshot, {
    mode: state.mode,
    filter: state.filter,
    timelineScale: state.timelineScale,
    selectedRecordId: state.selectedRecordId,
  });

  const controlsHtml = renderFilterControlsHtml(derived, state);
  const listHtml = renderLedgerListHtml(derived, state);
  const pillHtml = renderUnreadPillHtml(state);

  assert.match(controlsHtml, /data-action="reset-filters"/);
  assert.match(listHtml, /class="parallel-batch"/);
  assert.match(listHtml, /Parallel batch/);
  assert.match(listHtml, /<mark class="search-hit">README<\/mark>/);
  assert.match(pillHtml, /3 new events/);
});

test("inspector renders concise summary, diff payload, inline truncated output controls, schema, and escapes diagnostics", () => {
  const state = sampleState();
  const derived = deriveTrajectoryView(state.snapshot, {
    mode: state.mode,
    filter: state.filter,
    timelineScale: state.timelineScale,
    selectedRecordId: state.selectedRecordId,
  });

  const summaryHtml = renderInspectorHtml(derived, state);
  assert.match(summaryHtml, /E_PATCH/);
  assert.doesNotMatch(summaryHtml, /<script>alert\(1\)<\/script>/);
  assert.match(summaryHtml, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
  assert.match(summaryHtml, /class="parent-link"/);

  const diffPayloadHtml = renderInspectorHtml(derived, { ...state, inspectorTab: "payload" });
  assert.match(diffPayloadHtml, /class="diff-view"/);

  const envelopeResultHtml = renderInspectorHtml(derived, { ...state, inspectorTab: "result" });
  assert.match(envelopeResultHtml, /Patch Summary/);

  const readState = {
    ...state,
    selectedRecordId: "t-1",
    inspectorTab: "result",
  };
  const truncatedResultHtml = renderInspectorHtml(derived, readState);
  assert.match(truncatedResultHtml, /data-action="load-tool-output"/);
  assert.match(truncatedResultHtml, /output\?download=1/);

  const loadedState = {
    ...readState,
    toolOutputs: new Map([
      ["call-read", { status: "loaded", output: { call_id: "call-read", kind: "text", content: "FULL BODY", truncated: false, byte_length: 16384n } }],
    ]),
  };
  const loadedResultHtml = renderInspectorHtml(derived, loadedState);
  assert.match(loadedResultHtml, /FULL BODY/);
  assert.match(loadedResultHtml, /16\.0 KiB|16 KiB/);

  const schemaHtml = renderInspectorHtml(derived, { ...readState, inspectorTab: "schema" });
  assert.match(schemaHtml, /tool-spec-badge">Strict<\/span>/);

  const nonStrictSchemaHtml = renderInspectorHtml(derived, { ...state, selectedRecordId: "t-2", inspectorTab: "schema" });
  assert.doesNotMatch(nonStrictSchemaHtml, /tool-spec-badge">Strict<\/span>/);

  const singleEventDerived = deriveTrajectoryView(state.snapshot, {
    mode: "turns",
    filter: { ...DEFAULT_FILTER, kinds: ["compaction"] },
    timelineScale: "sequence",
    selectedRecordId: "c-1",
  });
  const singleEventLedger = renderLedgerListHtml(singleEventDerived, {
    ...state,
    filter: { ...DEFAULT_FILTER, kinds: ["compaction"] },
  });
  assert.match(singleEventLedger, /1 event/);
  assert.doesNotMatch(singleEventLedger, /1 events/);

  const userMarkdownHtml = renderInspectorHtml(derived, {
    ...state,
    selectedRecordId: "u-1",
    inspectorTab: "payload",
  });
  assert.match(userMarkdownHtml, /class="md-prose"/);
  assert.match(userMarkdownHtml, /<strong>concise<\/strong>/);
});

test("overlays render prompt/tools/shortcuts modals and graceful /app session directory", () => {
  const state = sampleState({ route: "directory", sessionId: null });
  const dirHtml = renderSessionDirectoryHtml(state);
  assert.match(dirHtml, /class="session-card"/);
  assert.match(dirHtml, /sess-ui/);
  assert.match(dirHtml, /data-action="open-session-form"/);

  const promptModal = renderModalFrameHtml("prompt", state);
  assert.match(promptModal, /data-action="prompt-search"/);
  assert.match(promptModal, /Project Rules/);

  const toolsBody = renderModalBodyHtml("tools", state);
  assert.match(toolsBody, /read_file/);
  assert.match(toolsBody, /apply_patch/);

  const shortcutsBody = renderModalBodyHtml("shortcuts", state);
  assert.match(shortcutsBody, /shortcut-grid/);
  assert.match(shortcutsBody, /Toggle live auto-follow/);
});
