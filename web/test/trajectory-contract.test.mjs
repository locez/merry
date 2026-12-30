import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  decodeCapabilities,
  decodeEvent,
  decodeSessionList,
  decodeSnapshot,
  decodeWebToolOutput,
} from "../dist/trajectory-contract.js";

const fixture = JSON.parse(
  readFileSync(
    new URL("../../crates/merry-core/tests/fixtures/trajectory-contract.json", import.meta.url),
    "utf8",
  ),
);

test("decodes the canonical Rust trajectory fixture", () => {
  const snapshot = decodeSnapshot(fixture.snapshot);

  assert.equal(snapshot.session_id, "trajectory-contract");
  assert.equal(snapshot.revision, 1n);
  assert.equal(snapshot.latest_sequence, 43n);
  assert.equal(snapshot.closed, false);
  assert.equal(snapshot.prompt.dynamic_context_count, 2n);
  assert.equal(snapshot.prompt.latest_dynamic_sequence, 41n);
  assert.deepEqual(snapshot.tool_specs[0], {
    name: "read_file",
    description: "Read a UTF-8 file.",
    input_schema: {
      type: "object",
      properties: { path: { type: "string" } },
      required: ["path"],
    },
  });

  const [input, tool] = snapshot.records;
  assert.equal(input.start_sequence, 42n);
  assert.equal(input.turn_id, 7n);
  assert.equal(input.details.type, "message");
  assert.equal(tool.start_sequence, 43n);
  assert.equal(tool.end_sequence, 43n);
  assert.equal(tool.parent_id, "input-1");
  assert.equal(tool.tool_call_id, "call-1");
  assert.equal(tool.details.type, "tool");
  assert.equal(tool.details.tool.tool_name, "read_file");
  assert.equal(tool.details.tool.arguments_json, '{"mode":"text","path":"README.md"}');
  assert.deepEqual(tool.details.tool.output, {
    kind: "text",
    content: "file contents",
    truncated: true,
  });

  const events = fixture.events.map((value) => decodeEvent(value));
  assert.deepEqual(
    events.map((event) => event.type),
    ["snapshot", "record_upsert", "prompt_updated", "session_closed"],
  );
  assert.equal(events[1].revision, 2n);
  assert.equal(events[2].prompt.latest_dynamic_sequence, 41n);
  assert.equal(events[3].latest_sequence, 43n);
});

test("preserves optional ToolSpec.strict when present", () => {
  const snapshot = decodeSnapshot({
    ...fixture.snapshot,
    tool_specs: [
      { ...fixture.snapshot.tool_specs[0], strict: true },
      { name: "apply_patch", description: "Apply patch", input_schema: {}, strict: false },
    ],
  });

  assert.equal(snapshot.tool_specs[0].strict, true);
  assert.equal(snapshot.tool_specs[1].strict, false);
  assert.throws(
    () => decodeSnapshot({
      ...fixture.snapshot,
      tool_specs: [{ ...fixture.snapshot.tool_specs[0], strict: "yes" }],
    }),
    /tool spec\.strict must be a boolean/,
  );
});

test("rejects legacy numeric counters", () => {
  assert.throws(
    () => decodeSnapshot({ ...fixture.snapshot, revision: 1 }),
    /revision must be a non-negative integer string/,
  );
  assert.throws(
    () => decodeSnapshot({ ...fixture.snapshot, latest_sequence: 43 }),
    /latest_sequence must be a non-negative integer string/,
  );
});

test("defaults serde-compatible optional fields and accepts boolean tool schemas", () => {
  const record = { ...fixture.snapshot.records[0] };
  for (const field of [
    "summary",
    "turn_id",
    "end_sequence",
    "parent_id",
    "tool_call_id",
    "diagnostic",
    "started_at_ms",
    "finished_at_ms",
  ]) {
    delete record[field];
  }
  const snapshot = decodeSnapshot({
    ...fixture.snapshot,
    tool_specs: [{ ...fixture.snapshot.tool_specs[0], input_schema: false }],
    records: [record],
  });

  assert.equal(snapshot.records[0].summary, null);
  assert.equal(snapshot.records[0].turn_id, null);
  assert.equal(snapshot.records[0].diagnostic, null);
  assert.equal(snapshot.tool_specs[0].input_schema, false);
});

test("rejects fields outside the Rust deny_unknown_fields contract", () => {
  assert.throws(
    () => decodeSnapshot({ ...fixture.snapshot, unexpected: true }),
    /contains unsupported field: unexpected/,
  );
  assert.throws(
    () => decodeSnapshot({
      ...fixture.snapshot,
      records: [{ ...fixture.snapshot.records[0], sequence_order: 4_294_967_296 }],
    }),
    /record\.sequence_order must be a non-negative integer/,
  );
});

test("decodes WebToolOutput with exact wire fields and lossless byte_length", () => {
  const output = decodeWebToolOutput({
    call_id: "call-1",
    kind: "json",
    content: '{"ok":true}',
    truncated: false,
    byte_length: "9007199254740993",
  });

  assert.deepEqual(output, {
    call_id: "call-1",
    kind: "json",
    content: '{"ok":true}',
    truncated: false,
    byte_length: 9007199254740993n,
  });

  assert.throws(
    () => decodeWebToolOutput({ call_id: "call-1", kind: "xml", content: "", truncated: false, byte_length: "0" }),
    /tool output\.kind has an unsupported value/,
  );
  assert.throws(
    () => decodeWebToolOutput({ call_id: "call-1", kind: "text", content: "", truncated: false, byte_length: 12 }),
    /tool output\.byte_length must be a non-negative integer string/,
  );
  assert.throws(
    () => decodeWebToolOutput({ call_id: "call-1", kind: "text", content: "", truncated: false, byte_length: "0", extra: 1 }),
    /contains unsupported field: extra/,
  );
});

test("decodes Capabilities with optional feature flags and forward compatibility", () => {
  const minimal = decodeCapabilities({
    api_version: "v1",
    routes: ["/api/v1/healthz", "/api/v1/sessions"],
  });
  assert.equal(minimal.api_version, "v1");
  assert.equal(minimal.session_list, true);
  assert.equal(minimal.tool_output_download, false);

  const extended = decodeCapabilities({
    api_version: "v1",
    routes: ["/api/v1/healthz"],
    session_list: false,
    tool_output_download: true,
    future_flag: true,
  });
  assert.equal(extended.session_list, false);
  assert.equal(extended.tool_output_download, true);

  assert.throws(
    () => decodeCapabilities({ api_version: "v1", routes: [123] }),
    /capabilities\.routes\[0\] must be a string/,
  );
});

test("decodes SessionList summaries with wire counters and nullable timing/preview", () => {
  const sessions = decodeSessionList({
    sessions: [
      {
        session_id: "sess-showcase",
        closed: false,
        revision: "14",
        latest_sequence: "42",
        record_count: 18,
        turn_count: 3,
        tool_call_count: 7,
        failed_count: 1,
        running_count: 2,
        preview: "Refactor trajectory viewer",
        started_at_ms: "1700000000000",
        finished_at_ms: "1700000012500",
      },
      {
        session_id: "sess-empty",
        closed: true,
        revision: "0",
        latest_sequence: "0",
        record_count: 0,
        turn_count: 0,
        tool_call_count: 0,
        failed_count: 0,
        running_count: 0,
        preview: null,
        started_at_ms: null,
        finished_at_ms: null,
      },
    ],
  });

  assert.equal(sessions.length, 2);
  assert.equal(sessions[0].revision, 14n);
  assert.equal(sessions[0].started_at_ms, 1700000000000n);
  assert.equal(sessions[0].failed_count, 1);
  assert.equal(sessions[1].preview, null);

  assert.throws(
    () => decodeSessionList({
      sessions: [{ session_id: "bad", closed: false, revision: "1", latest_sequence: "1", record_count: -1, turn_count: 0, tool_call_count: 0, failed_count: 0, running_count: 0, preview: null, started_at_ms: null, finished_at_ms: null }],
    }),
    /session summary\.record_count must be a non-negative integer/,
  );
});
