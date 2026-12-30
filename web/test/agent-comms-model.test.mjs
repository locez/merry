import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_AGENT_COMMS_FILTER,
  buildAgentCommsGraph,
  commRecordKey,
  extractAgentCommsFromSnapshot,
  isSubagentNotificationRecord,
  isSubagentNotificationText,
  parseSubagentNotifications,
} from "../dist/model/agent-comms-model.js";

function makeSnapshot(sessionId, records) {
  return {
    session_id: sessionId,
    revision: 1n,
    latest_sequence: BigInt(records.length),
    closed: false,
    prompt: {
      stable_blocks: [],
      dynamic_context_count: 0n,
      latest_dynamic_sequence: null,
    },
    tool_specs: [],
    records,
  };
}

function makeToolRecord(id, sequence, toolName, args, outputObj, extra = {}) {
  const outputContent = outputObj === null
    ? null
    : typeof outputObj === "string"
      ? outputObj
      : JSON.stringify(outputObj);
  return {
    id,
    lane: "tools",
    kind: "tool_call",
    label: toolName,
    summary: `${toolName}()`,
    status: "succeeded",
    start_sequence: BigInt(sequence),
    sequence_order: 0,
    turn_id: 1n,
    end_sequence: BigInt(sequence),
    parent_id: null,
    tool_call_id: `call-${id}`,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: {
      type: "tool",
      tool: {
        tool_name: toolName,
        arguments: args,
        arguments_json: JSON.stringify(args),
        output: outputContent === null
          ? null
          : { kind: "json", content: outputContent, truncated: false },
      },
    },
    ...extra,
  };
}

function makeUserRecord(id, sequence, content, extra = {}) {
  return {
    id,
    lane: "input",
    kind: "user_input",
    label: "User input",
    summary: null,
    status: "completed",
    start_sequence: BigInt(sequence),
    sequence_order: 0,
    turn_id: BigInt(sequence),
    end_sequence: BigInt(sequence),
    parent_id: null,
    tool_call_id: null,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: { type: "message", content },
    ...extra,
  };
}

function makeAgentNode(overrides) {
  return {
    agent_id: "agent-1",
    parent_agent_id: null,
    depth: 1,
    display_name: null,
    role: null,
    model: null,
    status: "completed",
    summary: "",
    turns_used: 1,
    tool_calls: 1,
    failed_tool_calls: 0,
    elapsed_ms: 500n,
    active_children: 0,
    changed_paths: [],
    usage: null,
    diagnostic: null,
    children: [],
    ...overrides,
  };
}

test("parseSubagentNotifications parses multi-agent XML receipts without misparsing conclusion markdown", () => {
  const notificationText = `<subagent-notification>
Runtime notification (not a user message). The following subagent(s) reached a terminal state.

<subagent id="agent-1" name="researcher" role="explore" status="completed">
changed_paths: crates/merry-web/src/lib.rs, web/src/index.ts, ... (+2 more)
commands_run:
  - [exit 0] cargo test -p merry-web
  - [exit 1] cargo clippy
    tail: warning: unused import
failed_tool_calls: 1
active_children: 0
conclusion:
Found two important issues:
error: this line is inside the conclusion, not a header
changed_paths: fake/path.rs

Everything else looks good.
structured_output:
{"issues":2,"severity":"medium"}
continue: call send_subagent_message(agent_id="agent-1", message=...) to continue with this subagent's retained context.
</subagent>

<subagent id="agent-2" name="runner" role="coder" status="blocked">
failed_tool_calls: 3
active_children: 2
model: gpt-5.4-mini
error: subagent_timeout: child exceeded 120s budget
continue: child timed out; call send_subagent_message(agent_id="agent-2", message=...) to resume with its retained transcript or adjust the plan.
</subagent>
</subagent-notification>`;

  assert.equal(isSubagentNotificationText(notificationText), true);
  assert.equal(
    isSubagentNotificationText("Please parse <subagent-notification> tags in docs"),
    false,
  );

  const parsed = parseSubagentNotifications(notificationText);
  assert.equal(parsed.length, 2);

  assert.equal(parsed[0].agentId, "agent-1");
  assert.equal(parsed[0].name, "researcher");
  assert.equal(parsed[0].role, "explore");
  assert.equal(parsed[0].status, "completed");
  assert.equal(parsed[0].model, null);
  assert.deepEqual(parsed[0].changedPaths, ["crates/merry-web/src/lib.rs", "web/src/index.ts"]);
  assert.equal(parsed[0].failedToolCalls, 1);
  assert.equal(parsed[0].activeChildren, 0);
  assert.equal(parsed[0].error, null);
  assert.match(parsed[0].conclusion ?? "", /error: this line is inside the conclusion/);
  assert.match(parsed[0].conclusion ?? "", /Everything else looks good\./);
  assert.equal(parsed[0].structuredOutput, '{"issues":2,"severity":"medium"}');
  assert.match(parsed[0].continueNote ?? "", /retained context/);
  assert.ok(parsed[0].rawBlock.startsWith('<subagent id="agent-1"'));

  assert.equal(parsed[1].agentId, "agent-2");
  assert.equal(parsed[1].status, "blocked");
  assert.equal(parsed[1].model, "gpt-5.4-mini");
  assert.equal(parsed[1].failedToolCalls, 3);
  assert.equal(parsed[1].activeChildren, 2);
  assert.equal(parsed[1].error, "subagent_timeout: child exceeded 120s budget");
  assert.equal(parsed[1].conclusion, null);
  assert.equal(parsed[1].structuredOutput, null);

  assert.equal(isSubagentNotificationRecord(makeUserRecord("u-notif", 5, notificationText)), true);
  assert.equal(isSubagentNotificationRecord(makeUserRecord("u-plain", 1, "Fix the tests")), false);
});

test("extractAgentCommsFromSnapshot extracts all 5 Merry inter-agent communication channels", () => {
  const snapshot = makeSnapshot("sess-all-5", [
    // 1. spawn_subagents with a rejected middle task + inline wait_result + background_handoff (no duplicate handoff)
    makeToolRecord(
      "rec-spawn-batch",
      2,
      "spawn_subagents",
      {
        wait: "all",
        tasks: [
          { task: "Audit HTTP routes", name: "route-auditor", role: "explore" },
          { task: "Rejected task", name: "rejected", role: "coder" },
          { task: "Build CSS styles", name: "css-dev", role: "coder" },
        ],
      },
      {
        spawned: [
          { agent_id: "agent-1", name: "route-auditor", role: "explore", status: "running" },
          { agent_id: "agent-2", name: "css-dev", role: "coder", status: "queued" },
        ],
        rejected: [{ task_index: 1, reason: "slot limit reached" }],
        wait_result: {
          terminal: false,
          timed_out: true,
          agents: [
            {
              agent_id: "agent-1",
              name: "route-auditor",
              role: "explore",
              status: "completed",
              conclusion: "All routes verified.",
              changed_paths: [],
            },
            {
              agent_id: "agent-2",
              name: "css-dev",
              role: "coder",
              status: "running",
            },
          ],
          pending_agent_ids: ["agent-2"],
          handoff_note: "agent-2 remains running in background.",
        },
        background_handoff: {
          handed_off_agent_ids: ["agent-2"],
          reason: "foreground_budget_elapsed",
          message: "Foreground wait budget elapsed; agent-2 continues in background.",
        },
      },
    ),
    // Shorthand single-task spawn_subagents
    makeToolRecord(
      "rec-spawn-short",
      3,
      "spawn_subagents",
      { task: "Verify contrast ratios", name: "contrast-check", role: "review" },
      {
        spawned: [{ agent_id: "agent-3", name: "contrast-check", role: "review", status: "running" }],
        rejected: [],
      },
    ),
    // 2. send_subagent_message with inline wait_result + saturated error case
    makeToolRecord(
      "rec-msg",
      4,
      "send_subagent_message",
      { agent_id: "agent-1", message: "Also check SSE close handling.", delivery: "steer", wait: true },
      {
        agent_id: "agent-1",
        outcome: "woken",
        status: "completed",
        message: "Woke agent-1 and waited for completion.",
        wait_result: {
          terminal: true,
          timed_out: false,
          agents: [
            {
              agent_id: "agent-1",
              name: "route-auditor",
              role: "explore",
              status: "completed",
              conclusion: "SSE close handling confirmed clean.",
            },
          ],
        },
      },
    ),
    makeToolRecord(
      "rec-msg-sat",
      5,
      "send_subagent_message",
      { agent_id: "agent-2", message: "Ping", delivery: "queue" },
      {
        agent_id: "agent-2",
        outcome: "saturated",
        message: "Follow-up queue is full",
      },
    ),
    // 3. wait_subagents with timeout handoff
    makeToolRecord(
      "rec-wait",
      6,
      "wait_subagents",
      { agent_ids: ["agent-2"], mode: "all", timeout_secs: 10 },
      {
        terminal: false,
        timed_out: true,
        agents: [{ agent_id: "agent-2", name: "css-dev", role: "coder", status: "running" }],
        pending_agent_ids: ["agent-2"],
        handoff_note: "Pending subagents were NOT cancelled and are still running in the background.",
      },
    ),
    // 4. cancel_subagents using singular alias agent_id
    makeToolRecord(
      "rec-cancel",
      7,
      "cancel_subagents",
      { agent_id: "agent-3" },
      {
        terminal: true,
        timed_out: false,
        agents: [
          {
            agent_id: "agent-3",
            name: "contrast-check",
            status: "cancelled",
            error: { code: "cancelled", message: "Cancelled by parent" },
          },
        ],
      },
    ),
    // 5. Async <subagent-notification> user_input receipt
    makeUserRecord(
      "rec-notif",
      8,
      `<subagent-notification>
<subagent id="agent-2" name="css-dev" role="coder" status="completed">
changed_paths: web/src/styles/06-agents.css
conclusion:
Finished dark and light theme styles.
continue: call send_subagent_message(agent_id="agent-2", message=...) to continue with this subagent's retained context.
</subagent>
</subagent-notification>`,
    ),
    // Truncated/non-JSON output must never throw
    makeToolRecord(
      "rec-truncated",
      9,
      "wait_subagents",
      { agent_ids: ["agent-1"] },
      "{truncated json...",
    ),
  ]);

  const edges = extractAgentCommsFromSnapshot(null, snapshot);
  const byRecord = (recordId) => edges.filter((edge) => edge.sourceRecordId === recordId);

  // Batch spawn: 2 spawns (accurately paired around rejected task 1), 2 wait_results, 1 deduplicated handoff
  const spawnBatchEdges = byRecord("rec-spawn-batch");
  assert.deepEqual(
    spawnBatchEdges.map((e) => `${e.kind}:${e.fromAgentId}->${e.toAgentId}`),
    [
      "spawn:root->agent-1",
      "spawn:root->agent-2",
      "wait_result:agent-1->root",
      "wait_result:agent-2->root",
      "handoff:root->agent-2",
    ],
  );
  assert.equal(spawnBatchEdges[0].body, "Audit HTTP routes");
  assert.equal(spawnBatchEdges[1].body, "Build CSS styles");
  assert.equal(spawnBatchEdges[4].delivery, "foreground_budget_elapsed");

  // Shorthand spawn
  const shortSpawnEdges = byRecord("rec-spawn-short");
  assert.equal(shortSpawnEdges.length, 1);
  assert.equal(shortSpawnEdges[0].toAgentId, "agent-3");
  assert.equal(shortSpawnEdges[0].body, "Verify contrast ratios");

  // send_subagent_message + inline wait_result + saturated error
  const msgEdges = byRecord("rec-msg");
  assert.deepEqual(
    msgEdges.map((e) => `${e.kind}:${e.fromAgentId}->${e.toAgentId}`),
    ["message:root->agent-1", "wait_result:agent-1->root"],
  );
  assert.equal(msgEdges[0].status, "woken");
  assert.equal(msgEdges[0].delivery, "steer");

  const satEdges = byRecord("rec-msg-sat");
  assert.equal(satEdges.length, 1);
  assert.deepEqual(satEdges[0].error, { code: "saturated", message: "Follow-up queue is full" });

  // wait_subagents + handoff
  const waitEdges = byRecord("rec-wait");
  assert.deepEqual(
    waitEdges.map((e) => `${e.kind}:${e.fromAgentId}->${e.toAgentId}`),
    ["wait_result:agent-2->root", "handoff:root->agent-2"],
  );

  // cancel_subagents
  const cancelEdges = byRecord("rec-cancel");
  assert.equal(cancelEdges.length, 1);
  assert.equal(cancelEdges[0].kind, "cancel");
  assert.equal(cancelEdges[0].toAgentId, "agent-3");
  assert.equal(cancelEdges[0].status, "cancelled");
  assert.deepEqual(cancelEdges[0].error, { code: "cancelled", message: "Cancelled by parent" });

  // notification
  const notifEdges = byRecord("rec-notif");
  assert.equal(notifEdges.length, 1);
  assert.equal(notifEdges[0].kind, "notification");
  assert.equal(notifEdges[0].fromAgentId, "agent-2");
  assert.equal(notifEdges[0].toAgentId, "root");
  assert.deepEqual(notifEdges[0].changedPaths, ["web/src/styles/06-agents.css"]);
  assert.equal(notifEdges[0].body, "Finished dark and light theme styles.");

  // truncated output handled cleanly
  assert.equal(byRecord("rec-truncated").length, 0);
});

test("buildAgentCommsGraph merges multi-level snapshots in causal order with O(1) indexes and filters", () => {
  const tree = {
    session_id: "sess-multi",
    total_agents: 3,
    active_agents: 0,
    agents: [
      makeAgentNode({
        agent_id: "agent-1",
        display_name: "lead",
        role: "coder",
        model: "gpt-5.4",
        children: [
          makeAgentNode({
            agent_id: "agent-1.1",
            parent_agent_id: "agent-1",
            depth: 2,
            display_name: "sub-reviewer",
            role: "review",
            model: "claude-sonnet-4",
          }),
        ],
      }),
      makeAgentNode({
        agent_id: "agent-2",
        display_name: "docs-writer",
        role: "explore",
        model: "gpt-5.4-mini",
      }),
    ],
  };

  // Timestamps intentionally omitted to verify structural causal ordering:
  // Root spawns agent-1 & agent-2 synchronously (wait: "all"), while agent-1 spawns & receives agent-1.1
  // at agent-1's own sequence 1..2 (smaller numeric sequence than root's seq 5!).
  const rootSnapshot = makeSnapshot("sess-multi", [
    makeToolRecord(
      "r-spawn",
      5,
      "spawn_subagents",
      {
        wait: "all",
        tasks: [
          { task: "Implement feature and review", name: "lead", role: "coder" },
          { task: "Check docs", name: "docs-writer", role: "explore" },
        ],
      },
      {
        spawned: [
          { agent_id: "agent-1", name: "lead", role: "coder", status: "running" },
          { agent_id: "agent-2", name: "docs-writer", role: "explore", status: "running" },
        ],
        rejected: [],
        wait_result: {
          terminal: true,
          timed_out: false,
          agents: [
            { agent_id: "agent-1", name: "lead", status: "completed", conclusion: "Feature ready" },
            { agent_id: "agent-2", name: "docs-writer", status: "completed", conclusion: "Docs checked" },
          ],
        },
      },
    ),
  ]);

  const agent1Snapshot = makeSnapshot("sess-multi:agent-1", [
    makeToolRecord(
      "c-spawn",
      1,
      "spawn_subagents",
      { task: "Review patch carefully", name: "sub-reviewer", role: "review" },
      {
        spawned: [{ agent_id: "agent-1.1", name: "sub-reviewer", role: "review", status: "running" }],
        rejected: [],
      },
    ),
    makeUserRecord(
      "c-notif",
      2,
      `<subagent-notification>
<subagent id="agent-1.1" name="sub-reviewer" role="review" status="completed">
conclusion:
Patch approved with zero defects.
continue: call send_subagent_message(agent_id="agent-1.1", message=...) to continue with this subagent's retained context.
</subagent>
</subagent-notification>`,
    ),
  ]);

  const snapshots = new Map([
    ["agent-1", agent1Snapshot],
    ["root", rootSnapshot],
  ]);

  const graph = buildAgentCommsGraph(tree, snapshots, DEFAULT_AGENT_COMMS_FILTER);

  // Participants follow DFS tree order: Root -> agent-1 -> agent-1.1 -> agent-2
  assert.deepEqual(
    graph.participants.map((p) => ({
      id: p.id,
      agentId: p.agentId,
      label: p.label,
      depth: p.depth,
      sent: p.sentCount,
      recv: p.receivedCount,
    })),
    [
      { id: "root", agentId: null, label: "Root", depth: 0, sent: 2, recv: 2 },
      { id: "agent-1", agentId: "agent-1", label: "lead", depth: 1, sent: 2, recv: 2 },
      { id: "agent-1.1", agentId: "agent-1.1", label: "sub-reviewer", depth: 2, sent: 1, recv: 1 },
      { id: "agent-2", agentId: "agent-2", label: "docs-writer", depth: 1, sent: 1, recv: 1 },
    ],
  );

  // Exact causal flow even without timestamps:
  // root spawns both -> agent-1 spawns agent-1.1 -> agent-1.1 notifies agent-1 -> root gets both wait_results!
  assert.deepEqual(
    graph.allEdges.map((e) => `${e.orderIndex}:${e.kind}:${e.fromAgentId}->${e.toAgentId}`),
    [
      "0:spawn:root->agent-1",
      "1:spawn:root->agent-2",
      "2:spawn:agent-1->agent-1.1",
      "3:notification:agent-1.1->agent-1",
      "4:wait_result:agent-1->root",
      "5:wait_result:agent-2->root",
    ],
  );

  // Model backfilled from tree even though wire spawn/notification omitted model
  assert.equal(graph.allEdges[0].model, "gpt-5.4");
  assert.equal(graph.allEdges[2].model, "claude-sonnet-4");

  // O(1) lookup maps
  assert.equal(graph.edgesByRecordKey.get(commRecordKey(null, "r-spawn"))?.length, 4);
  assert.equal(graph.edgesByRecordKey.get(commRecordKey("agent-1", "c-spawn"))?.length, 1);
  assert.deepEqual(graph.spawnOriginByAgentId.get("agent-1"), {
    parentAgentId: null,
    parentRecordId: "r-spawn",
    taskPrompt: "Implement feature and review",
    role: "coder",
    name: "lead",
  });
  assert.deepEqual(graph.spawnOriginByAgentId.get("agent-1.1"), {
    parentAgentId: "agent-1",
    parentRecordId: "c-spawn",
    taskPrompt: "Review patch carefully",
    role: "review",
    name: "sub-reviewer",
  });

  // Counts by kind reflect full graph
  assert.deepEqual(graph.countsByKind, {
    spawn: 3,
    message: 0,
    wait_result: 2,
    notification: 1,
    cancel: 0,
    handoff: 0,
  });

  // Filtering by agentId + kind + quoted query
  const filtered = buildAgentCommsGraph(tree, snapshots, {
    agentId: "agent-1.1",
    kinds: new Set(["notification"]),
    query: '"zero defects"',
  });
  assert.equal(filtered.allEdges.length, 6);
  assert.equal(filtered.visibleEdges.length, 1);
  assert.equal(filtered.visibleEdges[0].fromAgentId, "agent-1.1");
  assert.equal(filtered.visibleEdges[0].toAgentId, "agent-1");
});

test("buildAgentCommsGraph respects timestamps with causal floor when all records are timed", () => {
  const rootSnapshot = makeSnapshot("sess-timed", [
    makeToolRecord(
      "r-spawn",
      1,
      "spawn_subagents",
      { task: "Run work", name: "worker" },
      { spawned: [{ agent_id: "agent-1", name: "worker", status: "running" }], rejected: [] },
      { started_at_ms: 1000n, finished_at_ms: 1050n },
    ),
    makeToolRecord(
      "r-msg",
      2,
      "send_subagent_message",
      { agent_id: "agent-1", message: "Follow up" },
      { agent_id: "agent-1", outcome: "accepted", message: "ok" },
      { started_at_ms: 3000n, finished_at_ms: 3020n },
    ),
  ]);

  const childSnapshot = makeSnapshot("sess-timed:agent-1", [
    // Slightly earlier timestamp (950n) simulates minor clock jitter; causal floor clamps it after spawn (1000n)
    makeToolRecord(
      "c-spawn",
      1,
      "spawn_subagents",
      { task: "Sub task" },
      { spawned: [{ agent_id: "agent-1.1", status: "running" }], rejected: [] },
      { started_at_ms: 950n, finished_at_ms: 980n },
    ),
    makeUserRecord(
      "c-notif",
      2,
      `<subagent-notification>
<subagent id="agent-1.1" status="completed">
conclusion:
Done after follow-up.
</subagent>
</subagent-notification>`,
      { started_at_ms: 4000n, finished_at_ms: 4000n },
    ),
  ]);

  const graph = buildAgentCommsGraph(
    null,
    new Map([
      ["root", rootSnapshot],
      ["agent-1", childSnapshot],
    ]),
  );

  assert.deepEqual(
    graph.allEdges.map((e) => `${e.kind}:${e.fromAgentId}->${e.toAgentId}`),
    [
      "spawn:root->agent-1",
      "spawn:agent-1->agent-1.1",
      "message:root->agent-1",
      "notification:agent-1.1->agent-1",
    ],
  );
});
