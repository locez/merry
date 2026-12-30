import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_FILTER,
  buildSearchCorpus,
  createDerivedTrajectoryCache,
  deriveTrajectoryView,
  isFilterActive,
  matchesFilter,
  parseQueryTerms,
} from "../dist/model/filter-model.js";

function makeSnapshot() {
  return {
    session_id: "sess-filter",
    revision: 5n,
    latest_sequence: 12n,
    closed: false,
    prompt: {
      stable_blocks: [{ id: "p-1", sequence_order: 0, content: "base prompt" }],
      dynamic_context_count: 2n,
      latest_dynamic_sequence: 10n,
    },
    tool_specs: [
      { name: "read_file", description: "Read file", input_schema: {} },
      { name: "apply_patch", description: "Apply patch", input_schema: {}, strict: true },
      { name: "run_process", description: "Run cmd", input_schema: {} },
    ],
    records: [
      {
        id: "u-1",
        lane: "input",
        kind: "user_input",
        label: "User input",
        summary: "Fix auth retry",
        status: "completed",
        start_sequence: 1n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 1n,
        parent_id: null,
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 1000n,
        finished_at_ms: 1010n,
        details: { type: "message", content: "Please fix auth retry timeout" },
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
        tool_call_id: "call-read-1",
        diagnostic: null,
        started_at_ms: 1100n,
        finished_at_ms: 1400n,
        details: {
          type: "tool",
          tool: {
            tool_name: "read_file",
            arguments: { path: "src/auth.rs" },
            arguments_json: '{"path":"src/auth.rs"}',
            output: { kind: "text", content: "fn retry_auth() {}", truncated: false },
          },
        },
      },
      {
        id: "t-2",
        lane: "tools",
        kind: "tool_call",
        label: "Run process",
        summary: "run_process()",
        status: "failed",
        start_sequence: 2n,
        sequence_order: 1,
        turn_id: 1n,
        end_sequence: 4n,
        parent_id: "u-1",
        tool_call_id: "call-proc-2",
        diagnostic: { code: "E_TIMEOUT", message: "command exceeded 30s budget" },
        started_at_ms: 1150n,
        finished_at_ms: 4150n,
        details: {
          type: "tool",
          tool: {
            tool_name: "run_process",
            arguments: { command: "cargo test" },
            arguments_json: '{"command":"cargo test"}',
            output: { kind: "text", content: "test auth::retry FAILED", truncated: true },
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
        start_sequence: 8n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 9n,
        parent_id: "u-1",
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: null,
        finished_at_ms: null,
        details: { type: "none" },
      },
      {
        id: "a-1",
        lane: "model",
        kind: "assistant_message",
        label: "Assistant message",
        summary: "Updated retry handler",
        status: "running",
        start_sequence: 12n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: null,
        parent_id: "u-1",
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 5000n,
        finished_at_ms: null,
        details: { type: "message", content: "Patched src/auth.rs retry logic." },
      },
    ],
  };
}

test("parseQueryTerms preserves quoted phrases and splits multi-word terms", () => {
  assert.deepEqual(parseQueryTerms('  read_file  "retry timeout"  E_TIMEOUT '), [
    "read_file",
    "retry timeout",
    "e_timeout",
  ]);
});

test("matchesFilter searches diagnostic codes, tool names, IDs, and facets consistently", () => {
  const snapshot = makeSnapshot();
  const failedTool = snapshot.records[2];

  assert.equal(isFilterActive(DEFAULT_FILTER), false);
  assert.equal(matchesFilter(failedTool, { ...DEFAULT_FILTER, query: "E_TIMEOUT call-proc-2" }), true);
  assert.equal(matchesFilter(failedTool, { ...DEFAULT_FILTER, query: "run_process cargo" }), true);
  assert.equal(matchesFilter(failedTool, { ...DEFAULT_FILTER, toolName: "run_process" }), true);
  assert.equal(matchesFilter(failedTool, { ...DEFAULT_FILTER, toolName: "read_file" }), false);
  assert.equal(matchesFilter(failedTool, { ...DEFAULT_FILTER, errorsOnly: true }), true);
  assert.equal(matchesFilter(snapshot.records[1], { ...DEFAULT_FILTER, errorsOnly: true }), false);
  assert.equal(matchesFilter(snapshot.records[3], { ...DEFAULT_FILTER, kinds: ["compaction"] }), true);
  assert.ok(buildSearchCorpus(failedTool).includes("e_timeout"));
});

test("deriveTrajectoryView computes stats, batches, children, errors, and unified visible sets", () => {
  const snapshot = makeSnapshot();
  const derived = deriveTrajectoryView(snapshot, {
    mode: "turns",
    filter: { ...DEFAULT_FILTER, lanes: ["tools"], errorsOnly: true },
    timelineScale: "time",
    selectedRecordId: "t-2",
  });

  assert.deepEqual(derived.visibleRecords.map((r) => r.id), ["t-2"]);
  assert.equal(derived.visibleGroups.length, 1);
  assert.deepEqual(derived.visibleGroups[0].records.map((r) => r.id), ["t-2"]);
  assert.deepEqual(derived.errorRecordIds, ["t-2"]);
  assert.deepEqual(derived.visibleErrorRecordIds, ["t-2"]);
  assert.equal(derived.batchMap.get("t-1")?.size, 2);
  assert.equal(derived.batchMap.get("t-2")?.index, 1);
  assert.deepEqual(derived.childrenMap.get("u-1"), ["t-1", "t-2", "c-1", "a-1"]);
  assert.deepEqual(derived.availableToolNames, ["apply_patch", "read_file", "run_process"]);

  assert.equal(derived.stats.totalRecords, 5);
  assert.equal(derived.stats.visibleRecords, 1);
  assert.equal(derived.stats.turnCount, 1);
  assert.equal(derived.stats.toolCallCount, 2);
  assert.equal(derived.stats.toolSucceededCount, 1);
  assert.equal(derived.stats.toolFailedCount, 1);
  assert.equal(derived.stats.runningCount, 1);
  assert.equal(derived.stats.compactionCount, 1);
  assert.equal(derived.stats.totalDurationMs, 4000n);
  assert.equal(derived.timeline.effectiveMode, "time");
});

test("createDerivedTrajectoryCache reuses revision index across filter/mode changes", () => {
  const snapshot = makeSnapshot();
  const cache = createDerivedTrajectoryCache();

  const first = cache.derive(snapshot, {
    mode: "turns",
    filter: DEFAULT_FILTER,
    timelineScale: "sequence",
    selectedRecordId: "u-1",
  });
  const second = cache.derive(snapshot, {
    mode: "calls",
    filter: { ...DEFAULT_FILTER, query: "read_file" },
    timelineScale: "sequence",
    selectedRecordId: "t-1",
  });

  assert.strictEqual(first.sortedRecords, second.sortedRecords);
  assert.strictEqual(first.batchMap, second.batchMap);
  assert.deepEqual(second.visibleRecords.map((r) => r.id), ["t-1"]);

  const bumped = { ...snapshot, revision: 6n };
  const third = cache.derive(bumped, {
    mode: "turns",
    filter: DEFAULT_FILTER,
    timelineScale: "sequence",
    selectedRecordId: "u-1",
  });
  assert.notStrictEqual(first.sortedRecords, third.sortedRecords);
});
