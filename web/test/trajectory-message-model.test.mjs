import assert from "node:assert/strict";
import test from "node:test";
import { decodeEvent } from "../dist/trajectory-contract.js";
import { formatJsonContent } from "../dist/trajectory-format.js";
import {
  buildBatchMap,
  buildChildrenMap,
  buildMessageGroups,
  buildTurnNumbersByTurnId,
  compareRecords,
  matchesMessageGroup,
} from "../dist/trajectory-message-model.js";

function message(id, kind, sequence, turnId, text, extra = {}) {
  return {
    id,
    lane: kind === "user_input" ? "input" : "model",
    kind,
    label: kind === "user_input" ? "User input" : "Assistant message",
    summary: text,
    status: "succeeded",
    start_sequence: BigInt(sequence),
    sequence_order: 0,
    turn_id: turnId === null ? null : BigInt(turnId),
    end_sequence: null,
    parent_id: null,
    tool_call_id: null,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: { type: "message", content: text },
    ...extra,
  };
}

function toolCall(id, sequence, order, turnId, name, parentId = null) {
  return {
    id,
    lane: "tools",
    kind: "tool_call",
    label: name,
    summary: `${name}()`,
    status: "succeeded",
    start_sequence: BigInt(sequence),
    sequence_order: order,
    turn_id: turnId === null ? null : BigInt(turnId),
    end_sequence: BigInt(sequence),
    parent_id: parentId,
    tool_call_id: `call-${id}`,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: {
      type: "tool",
      tool: {
        tool_name: name,
        arguments: {},
        arguments_json: "{}",
        output: { kind: "text", content: "ok", truncated: false },
      },
    },
  };
}

test("message groups use runtime turn ids instead of event kinds", () => {
  const records = [
    message("assistant-1", "assistant_message", 3, 1, "answer"),
    message("user-2", "user_input", 4, 2, "follow-up"),
    message("user-1", "user_input", 1, 1, "question"),
  ];
  const groups = buildMessageGroups(records);

  assert.deepEqual(groups.map((group) => group.number), [1, 2]);
  assert.deepEqual(groups[0].messages.map((record) => record.id), ["user-1", "assistant-1"]);
  assert.equal(groups[1].messages[0].id, "user-2");
});

test("record ordering uses explicit same-sequence order", () => {
  const first = message("first", "assistant_message", 8, 1, "first");
  const second = { ...message("second", "assistant_message", 8, 1, "second"), sequence_order: 1 };
  assert.ok(compareRecords(first, second) < 0);
});

test("lifecycle records stay visible inside their turn group", () => {
  const lifecycle = {
    ...message("lifecycle-1", "lifecycle", 2, 1, "Plan execution started"),
    lane: "system",
    label: "Plan execution",
    details: { type: "none" },
  };
  const groups = buildMessageGroups([
    message("user-1", "user_input", 1, 1, "inspect"),
    lifecycle,
  ]);

  assert.equal(groups[0].records.length, 2);
  assert.equal(groups[0].lifecycle[0].id, "lifecycle-1");
  assert.equal(matchesMessageGroup(groups[0], "plan execution"), true);
});

test("turn groups render by logical turn number when records arrive out of order", () => {
  const groups = buildMessageGroups([
    message("user-1", "user_input", 1, 1, "turn one"),
    message("user-2", "user_input", 39, 2, "turn two"),
    message("user-3", "user_input", 102, 3, "turn three"),
    message("user-4", "user_input", 380, 4, "turn four"),
    message("user-6", "user_input", 130, 6, "later input"),
    message("user-5", "user_input", 395, 5, "earlier logical turn"),
  ]);

  assert.deepEqual(groups.map((group) => group.number), [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(groups.slice(-2).map((group) => group.messages[0].id), ["user-5", "user-6"]);
});

test("buildTurnNumbersByTurnId aligns with logical turns even for out-of-order and prelude records", () => {
  const records = [
    { ...message("sys-0", "lifecycle", 1, null, "boot"), lane: "system", details: { type: "none" } },
    message("user-10", "user_input", 5, 10, "turn ten"),
    message("user-2", "user_input", 20, 2, "turn two"),
    toolCall("tool-in-2", 21, 0, 2, "read_file", "user-2"),
    toolCall("orphan-in-15", 25, 0, 15, "apply_patch", null),
  ];

  const turnMap = buildTurnNumbersByTurnId(records);
  assert.equal(turnMap.get("sys-0"), 0);
  assert.equal(turnMap.get("user-2"), 1);
  assert.equal(turnMap.get("tool-in-2"), 1);
  assert.equal(turnMap.get("user-10"), 2);
  assert.equal(turnMap.get("orphan-in-15"), 3);

  const groups = buildMessageGroups(records);
  assert.deepEqual(groups.map((g) => g.number), [0, 1, 2, 3]);
});

test("buildBatchMap detects parallel tool batches sharing start_sequence and turn_id", () => {
  const records = [
    toolCall("solo", 4, 0, 1, "read_file"),
    toolCall("par-b", 7, 1, 1, "run_process"),
    toolCall("par-a", 7, 0, 1, "read_file"),
    toolCall("par-c", 7, 2, 1, "apply_patch"),
    toolCall("other-turn", 7, 0, 2, "read_file"),
  ];

  const batches = buildBatchMap(records);
  assert.equal(batches.has("solo"), false);
  assert.equal(batches.has("other-turn"), false);

  const a = batches.get("par-a");
  const b = batches.get("par-b");
  const c = batches.get("par-c");
  assert.ok(a && b && c);
  assert.equal(a.size, 3);
  assert.equal(a.index, 0);
  assert.equal(b.index, 1);
  assert.equal(c.index, 2);
  assert.deepEqual(a.recordIds, ["par-a", "par-b", "par-c"]);
});

test("buildChildrenMap links parent_id to ordered child record IDs", () => {
  const records = [
    message("root", "user_input", 1, 1, "start"),
    toolCall("child-2", 3, 1, 1, "apply_patch", "root"),
    toolCall("child-1", 3, 0, 1, "read_file", "root"),
    message("child-3", "assistant_message", 5, 1, "done", { parent_id: "root" }),
  ];

  const children = buildChildrenMap(records);
  assert.deepEqual(children.get("root"), ["child-1", "child-2", "child-3"]);
  assert.equal(children.get("child-1"), undefined);
});

test("prompt updates decode as a session-level event", () => {
  const event = decodeEvent({
    type: "prompt_updated",
    revision: "4",
    latest_sequence: "9",
    prompt: {
      stable_blocks: [{ id: "prompt-1", sequence_order: 0, content: "stable" }],
      dynamic_context_count: "2",
      latest_dynamic_sequence: "9",
    },
  });

  assert.equal(event.type, "prompt_updated");
  assert.equal(event.prompt.dynamic_context_count, 2n);
});

test("trajectory counters decode losslessly from decimal strings", async () => {
  const { decodeSnapshot } = await import("../dist/trajectory-contract.js");
  const snapshot = decodeSnapshot({
    session_id: "session-1",
    revision: "9007199254740993",
    latest_sequence: "18446744073709551615",
    closed: true,
    prompt: {
      stable_blocks: [],
      dynamic_context_count: "2",
      latest_dynamic_sequence: "18446744073709551615",
    },
    tool_specs: [],
    records: [],
  });

  assert.equal(snapshot.revision, 9007199254740993n);
  assert.equal(snapshot.latest_sequence, 18446744073709551615n);
  assert.equal(snapshot.closed, true);
});

test("JSON formatting preserves large numeric lexemes", () => {
  const formatted = formatJsonContent('{"value":9007199254740993,"items":[true,null]}');
  assert.match(formatted, /9007199254740993/);
  assert.match(formatted, /\n  "items": \[/);
});

test("JSON formatting expands arrays of strings without losing source text", () => {
  assert.equal(
    formatJsonContent('{"items":["a","b"]}'),
    '{\n  "items": [\n    "a",\n    "b"\n  ]\n}',
  );
});
