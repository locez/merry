import assert from "node:assert/strict";
import test from "node:test";
import { buildAgentCommsGraph } from "../dist/model/agent-comms-model.js";
import {
  buildAgentTreeApiUrl,
  buildEventsApiUrl,
  buildToolOutputApiUrl,
  buildTrajectoryApiUrl,
  buildTrajectoryRoutePath,
  parseAppRoute,
} from "../dist/model/api-client.js";
import { DEFAULT_FILTER, deriveTrajectoryView } from "../dist/model/filter-model.js";
import { renderAgentCommsHtml } from "../dist/views/agent-comms-view.js";
import {
  renderAgentContextBarHtml,
  renderAgentSidebarHtml,
  renderChildOriginBannerHtml,
} from "../dist/views/agent-tree-view.js";
import { renderHeaderHtml } from "../dist/views/header-view.js";
import { renderInspectorHtml } from "../dist/views/inspector-view.js";
import { renderLedgerListHtml } from "../dist/views/ledger-view.js";

function makeAgentNode(overrides = {}) {
  return {
    agent_id: "agent-1",
    parent_agent_id: null,
    depth: 1,
    display_name: "lead-coder",
    role: "coder",
    model: "gpt-5.4",
    status: "completed",
    summary: "Implemented multi-agent views",
    turns_used: 4,
    tool_calls: 6,
    failed_tool_calls: 0,
    elapsed_ms: 2400n,
    active_children: 0,
    changed_paths: ["web/src/views/agent-tree-view.ts"],
    usage: {
      input_tokens: 4000n,
      cached_input_tokens: 1500n,
      output_tokens: 1100n,
      reasoning_output_tokens: 200n,
      total_tokens: 5100n,
    },
    diagnostic: null,
    children: [],
    ...overrides,
  };
}

function makeFixture() {
  const tree = {
    session_id: "sess-4b",
    total_agents: 3,
    active_agents: 1,
    agents: [
      makeAgentNode({
        agent_id: "agent-1",
        display_name: "lead-coder",
        role: "coder",
        model: "gpt-5.4",
        status: "running",
        active_children: 1,
        children: [
          makeAgentNode({
            agent_id: "agent-1.1",
            parent_agent_id: "agent-1",
            depth: 2,
            display_name: "auditor",
            role: "review",
            model: "claude-sonnet-4",
            status: "failed",
            summary: "Found XSS <script>alert(1)</script> bug",
            failed_tool_calls: 1,
            changed_paths: ["crates/merry-web/src/routes.rs"],
            diagnostic: { code: "subagent_error", message: "Audit assertion <img src=x> failed" },
          }),
        ],
      }),
      makeAgentNode({
        agent_id: "agent-2",
        display_name: "docs-check",
        role: "explore",
        model: "gpt-5.4-mini",
        status: "completed",
        summary: "Verified docs",
      }),
    ],
  };

  const notifXml = `<subagent-notification>
<subagent id="agent-1.1" name="auditor" role="review" status="failed">
changed_paths: crates/merry-web/src/routes.rs
failed_tool_calls: 1
model: claude-sonnet-4
error: audit_failed: Found unsafe HTML <script>x</script>
conclusion:
Checked **CSP headers** and found one escaping gap.
structured_output:
{"ok":false,"issues":1}
continue: call send_subagent_message(agent_id="agent-1.1", message=...) to resume.
</subagent>
</subagent-notification>`;

  const rootSnapshot = {
    session_id: "sess-4b",
    revision: 5n,
    latest_sequence: 10n,
    closed: false,
    prompt: { stable_blocks: [], dynamic_context_count: 0n, latest_dynamic_sequence: null },
    tool_specs: [],
    records: [
      {
        id: "r-spawn",
        lane: "tools",
        kind: "tool_call",
        label: "spawn_subagents",
        summary: "spawn_subagents()",
        status: "succeeded",
        start_sequence: 2n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 2n,
        parent_id: null,
        tool_call_id: "call-spawn-1",
        diagnostic: null,
        started_at_ms: 1000n,
        finished_at_ms: 1050n,
        details: {
          type: "tool",
          tool: {
            tool_name: "spawn_subagents",
            arguments: {
              tasks: [
                { task: "Implement agent tree views <script>bad</script>", name: "lead-coder", role: "coder" },
                { task: "Check docs", name: "docs-check", role: "explore" },
              ],
            },
            arguments_json: "{}",
            output: {
              kind: "json",
              content: JSON.stringify({
                spawned: [
                  { agent_id: "agent-1", name: "lead-coder", role: "coder", status: "running" },
                  { agent_id: "agent-2", name: "docs-check", role: "explore", status: "running" },
                ],
                rejected: [],
              }),
              truncated: false,
            },
          },
        },
      },
      {
        id: "r-msg",
        lane: "tools",
        kind: "tool_call",
        label: "send_subagent_message",
        summary: "send_subagent_message()",
        status: "succeeded",
        start_sequence: 4n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 4n,
        parent_id: null,
        tool_call_id: "call-msg-1",
        diagnostic: null,
        started_at_ms: 2000n,
        finished_at_ms: 2020n,
        details: {
          type: "tool",
          tool: {
            tool_name: "send_subagent_message",
            arguments: { agent_id: "agent-1", message: "Double check iPad breakpoint", delivery: "steer" },
            arguments_json: "{}",
            output: {
              kind: "json",
              content: JSON.stringify({ agent_id: "agent-1", outcome: "accepted", message: "queued" }),
              truncated: false,
            },
          },
        },
      },
    ],
  };

  const agent1Snapshot = {
    session_id: "sess-4b:agent-1",
    revision: 3n,
    latest_sequence: 6n,
    closed: false,
    prompt: { stable_blocks: [], dynamic_context_count: 0n, latest_dynamic_sequence: null },
    tool_specs: [],
    records: [
      {
        id: "c-spawn",
        lane: "tools",
        kind: "tool_call",
        label: "spawn_subagents",
        summary: "spawn_subagents()",
        status: "succeeded",
        start_sequence: 1n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 1n,
        parent_id: null,
        tool_call_id: "call-c-spawn",
        diagnostic: null,
        started_at_ms: 1200n,
        finished_at_ms: 1240n,
        details: {
          type: "tool",
          tool: {
            tool_name: "spawn_subagents",
            arguments: { task: "Audit CSP and escaping", name: "auditor", role: "review" },
            arguments_json: "{}",
            output: {
              kind: "json",
              content: JSON.stringify({
                spawned: [{ agent_id: "agent-1.1", name: "auditor", role: "review", status: "running" }],
                rejected: [],
              }),
              truncated: true,
            },
          },
        },
      },
      {
        id: "c-notif",
        lane: "input",
        kind: "user_input",
        label: "User input",
        summary: null,
        status: "completed",
        start_sequence: 2n,
        sequence_order: 0,
        turn_id: 2n,
        end_sequence: 2n,
        parent_id: null,
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 2500n,
        finished_at_ms: 2500n,
        details: { type: "message", content: notifXml },
      },
    ],
  };

  const commsSnapshots = new Map([
    ["root", rootSnapshot],
    ["agent-1", agent1Snapshot],
  ]);

  const baseState = {
    route: "session",
    sessionId: "sess-4b",
    snapshot: rootSnapshot,
    sessions: [],
    capabilities: { api_version: "v1", routes: [], session_list: false, tool_output_download: true, agent_tree: true },
    selectedRecordId: "r-spawn",
    connection: "live",
    errorMessage: null,
    mode: "turns",
    density: "comfortable",
    theme: "dark",
    timelineScale: "sequence",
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
    activeAgentId: null,
    agentTree: tree,
    agentTreeLoading: false,
    agentTreeError: null,
    agentSidebarCollapsed: false,
    agentDrawerOpen: false,
    agentTreeQuery: "",
    collapsedAgentIds: new Set(),
    workspaceTab: "trajectory",
    commsSnapshots,
    commsLoading: false,
    commsFilter: { agentId: null, kinds: new Set(), query: "" },
    selectedCommEdgeId: null,
    commsViewMode: "split",
  };

  const graph = buildAgentCommsGraph(tree, commsSnapshots, baseState.commsFilter);
  return { tree, rootSnapshot, agent1Snapshot, baseState, graph };
}

test("api-client parses root/subagent routes and builds exact API URLs", () => {
  assert.deepEqual(parseAppRoute("/app"), { route: "directory", sessionId: null, agentId: null });
  assert.deepEqual(parseAppRoute("/app/sessions/sess-1/trajectory"), {
    route: "session",
    sessionId: "sess-1",
    agentId: null,
  });
  assert.deepEqual(parseAppRoute("/app/sessions/sess-1/agents/agent-1.1.2/trajectory/"), {
    route: "session",
    sessionId: "sess-1",
    agentId: "agent-1.1.2",
  });

  assert.equal(buildTrajectoryRoutePath("sess-1", null), "/app/sessions/sess-1/trajectory");
  assert.equal(buildTrajectoryRoutePath("sess-1", "agent-1.1"), "/app/sessions/sess-1/agents/agent-1.1/trajectory");
  assert.equal(buildTrajectoryApiUrl("sess-1", null), "/api/v1/sessions/sess-1/trajectory");
  assert.equal(buildTrajectoryApiUrl("sess-1", "agent-1.1"), "/api/v1/sessions/sess-1/agents/agent-1.1/trajectory");
  assert.equal(buildEventsApiUrl("sess-1", "agent-1.1"), "/api/v1/sessions/sess-1/agents/agent-1.1/events");
  assert.equal(
    buildToolOutputApiUrl("sess-1", "agent-1.1", "call-9", true),
    "/api/v1/sessions/sess-1/agents/agent-1.1/tool-calls/call-9/output?download=1",
  );
  assert.equal(buildAgentTreeApiUrl("sess-1"), "/api/v1/sessions/sess-1/agents");
});

test("agent-tree-view renders multi-level sidebar, context bar, and child origin banner safely", () => {
  const { tree, baseState, graph } = makeFixture();

  // Single-agent sessions (0 subagents) render empty sidebar and context bar
  const emptyTree = { session_id: "sess-empty", total_agents: 0, active_agents: 0, agents: [] };
  assert.equal(renderAgentSidebarHtml(baseState, emptyTree, null), "");
  assert.equal(renderAgentContextBarHtml(baseState, emptyTree, null), "");
  assert.equal(renderChildOriginBannerHtml(null, tree, graph), "");

  // Populated sidebar with search filter keeping ancestors and escaping XSS
  const filteredSidebar = renderAgentSidebarHtml(
    { ...baseState, agentTreeQuery: "auditor", activeAgentId: "agent-1.1" },
    tree,
    graph,
  );
  assert.match(filteredSidebar, /class="agent-sidebar"/);
  assert.match(filteredSidebar, /Agents \(3\)/);
  assert.match(filteredSidebar, /1 active/);
  assert.match(filteredSidebar, /1 failed/);
  assert.match(filteredSidebar, /15\.3k tok/);
  assert.match(filteredSidebar, /Root Session/);
  assert.match(filteredSidebar, /lead-coder/);
  assert.match(filteredSidebar, /auditor/);
  assert.doesNotMatch(filteredSidebar, /docs-check/);
  assert.doesNotMatch(filteredSidebar, /<script>alert/);
  assert.doesNotMatch(filteredSidebar, /\son[a-z]+=/i);

  // Context bar with 3-level breadcrumb & comms count badge
  const contextBar = renderAgentContextBarHtml(
    { ...baseState, activeAgentId: "agent-1.1", workspaceTab: "comms" },
    tree,
    graph,
  );
  assert.match(contextBar, /agent-sidebar-trigger/);
  assert.match(contextBar, /Root/);
  assert.match(contextBar, /lead-coder/);
  assert.match(contextBar, /auditor/);
  assert.match(contextBar, /agent-1\.1/);
  assert.match(contextBar, /comms-count-badge">5</);
  assert.match(contextBar, /data-workspace-tab="comms"/);

  // Child origin banner links back to parent spawn record (agent-1 -> c-spawn for agent-1.1)
  const banner = renderChildOriginBannerHtml("agent-1.1", tree, graph);
  assert.match(banner, /child-origin-banner is-failed/);
  assert.match(banner, /Back to Parent Spawn/);
  assert.match(banner, /data-agent-id="agent-1"/);
  assert.match(banner, /data-record-id="c-spawn"/);
  assert.match(banner, /Audit CSP and escaping/);
  assert.match(banner, /crates\/merry-web\/src\/routes\.rs/);
  assert.doesNotMatch(banner, /<img src=x>/);
});

test("agent-comms-view renders SVG swimlane diagram, feed, and inspector with peer navigation", () => {
  const { tree, baseState, graph } = makeFixture();
  const notifEdge = graph.allEdges.find((edge) => edge.kind === "notification");
  assert.ok(notifEdge !== undefined);

  const html = renderAgentCommsHtml(
    { ...baseState, workspaceTab: "comms", selectedCommEdgeId: notifEdge.id },
    tree,
    graph,
  );

  assert.match(html, /comms-summary-strip/);
  assert.match(html, /comms-toolbar/);
  assert.match(html, /comms-chip-spawn/);
  assert.match(html, /comms-chip-notification/);
  assert.match(html, /comms-diagram-card/);
  assert.match(html, /comms-lane-headers/);
  assert.match(html, /class="comms-svg"/);
  assert.match(html, /id="comms-arrow-spawn"/);
  assert.match(html, /id="comms-arrow-failed"/);
  assert.match(html, /comms-lifeline/);
  assert.match(html, /comms-edge-group kind-notification is-selected is-failed/);
  assert.match(html, /comms-feed-list/);
  assert.match(html, /comms-inspector/);
  assert.match(html, /data-action="jump-to-comm-source"/);
  // For grandchild notification (agent-1.1 -> agent-1), peer target must be agent-1.1 (not agent-1)
  assert.match(html, /data-action="jump-to-comm-agent"[\s\S]*data-agent-id="agent-1\.1"/);
  assert.match(html, /Raw Wire JSON/);
  assert.doesNotMatch(html, /<script>bad/);
  assert.doesNotMatch(html, /<script>x/);
  assert.doesNotMatch(html, /\son[a-z]+=/i);

  const diagramOnly = renderAgentCommsHtml({ ...baseState, commsViewMode: "diagram" }, tree, graph);
  assert.match(diagramOnly, /comms-workspace is-diagram-only/);

  // SVG edge pill labels must not duplicate kind prefixes and must stay well clear of #seq
  assert.doesNotMatch(html, /class="comms-edge-label"[^>]*>(?:Spawn · Spawn|Result · Result|Message · Message|Cancel · Cancel|Handoff · Background|Receipt · Notification)/);
  assert.match(html, /class="comms-edge-label"[^>]*>Spawn lead-coder</);
  assert.match(html, /class="comms-edge-label"[^>]*>Receipt · auditor</);

  const longTree = {
    ...tree,
    agents: [
      makeAgentNode({
        agent_id: "agent-1",
        display_name: "very-long-researcher-name-here",
        role: "explore",
      }),
    ],
  };
  const longGraph = buildAgentCommsGraph(longTree, baseState.commsSnapshots, baseState.commsFilter);
  const longHtml = renderAgentCommsHtml(baseState, longTree, longGraph);
  const pillMatches = [...longHtml.matchAll(
    /<rect class="comms-edge-label-bg" x="([^"]+)" y="[^"]+" width="([^"]+)"[^>]*><\/rect>\s*<text class="comms-edge-label" x="([^"]+)"[^>]*>([^<]+)<\/text>\s*<text class="comms-edge-seq" x="([^"]+)"[^>]*>([^<]+)<\/text>/g,
  )];
  assert.ok(pillMatches.length > 0);
  for (const [, , rawWidth, rawLabelX, labelText, rawSeqX, seqText] of pillMatches) {
    const pillWidth = Number(rawWidth);
    const labelX = Number(rawLabelX);
    const seqX = Number(rawSeqX);
    const estLabelRight = labelX + labelText.length * 7.2;
    const estSeqLeft = seqX - seqText.length * 6.8;
    assert.ok(
      pillWidth <= 180 || seqX > labelX,
      `expected valid pill geometry for "${labelText}"`,
    );
    assert.ok(
      estSeqLeft - estLabelRight >= 8,
      `expected >= 8px clearance between "${labelText}" (right ~${estLabelRight.toFixed(1)}) and "${seqText}" (left ~${estSeqLeft.toFixed(1)})`,
    );
  }
});

test("header, ledger, and inspector render active subagent pill, inline chips, and parsed notification cards", () => {
  const { agent1Snapshot, baseState, graph } = makeFixture();
  const childState = {
    ...baseState,
    activeAgentId: "agent-1",
    snapshot: agent1Snapshot,
    selectedRecordId: "c-notif",
  };
  const derived = deriveTrajectoryView(agent1Snapshot, {
    mode: "turns",
    filter: DEFAULT_FILTER,
    timelineScale: "sequence",
    selectedRecordId: "c-notif",
  });

  // Header shows active subagent indicator pill when viewing a child
  const headerHtml = renderHeaderHtml(childState);
  assert.match(headerHtml, /lead-coder/);
  assert.match(headerHtml, /agent-role-badge">coder</);
  assert.doesNotMatch(renderHeaderHtml(baseState), /Active subagent/);

  // Ledger renders inline .subagent-chip-bar, human-readable receipt title, and no nested <button>
  const ledgerHtml = renderLedgerListHtml(derived, childState, graph);
  assert.match(ledgerHtml, /Subagent receipt · auditor/);
  assert.match(ledgerHtml, /subagent-chip-bar/);
  assert.match(ledgerHtml, /data-action="navigate-agent"/);
  assert.match(ledgerHtml, /data-agent-id="agent-1\.1"/);
  assert.doesNotMatch(ledgerHtml, /<button[^>]*class="ledger-row/);
  assert.doesNotMatch(ledgerHtml, /<script>x/);

  // Inspector Summary shows linked comm chips + View in Agent Comms + parsed notification cards
  const summaryInspector = renderInspectorHtml(derived, childState, graph);
  assert.match(summaryInspector, /View in Agent Comms/);
  assert.match(summaryInspector, /subagent-notification-card/);
  assert.match(summaryInspector, /Open Agent Trajectory/);

  // Inspector Payload renders cards in Rendered mode and raw XML in Raw mode
  const renderedPayload = renderInspectorHtml(derived, { ...childState, inspectorTab: "payload" }, graph);
  assert.match(renderedPayload, /subagent-notification-list/);
  assert.match(renderedPayload, /<strong>CSP headers<\/strong>/);
  assert.match(renderedPayload, /Structured Output/);

  const rawPayload = renderInspectorHtml(
    derived,
    { ...childState, inspectorTab: "payload", renderModeByRecord: new Map([["c-notif", "raw"]]) },
    graph,
  );
  assert.match(rawPayload, /&lt;subagent-notification&gt;/);
  assert.doesNotMatch(rawPayload, /subagent-notification-list/);

  // Inspector Result uses subagent-scoped download URL when activeAgentId is set
  const resultInspector = renderInspectorHtml(
    derived,
    { ...childState, selectedRecordId: "c-spawn", inspectorTab: "result" },
    graph,
  );
  assert.match(
    resultInspector,
    /\/api\/v1\/sessions\/sess-4b\/agents\/agent-1\/tool-calls\/call-c-spawn\/output\?download=1/,
  );
});
