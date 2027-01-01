import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  decodeAgentTree,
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
  assert.equal(minimal.agent_tree, false);

  const extended = decodeCapabilities({
    api_version: "v1",
    routes: ["/api/v1/healthz"],
    session_list: false,
    tool_output_download: true,
    agent_tree: true,
    future_flag: true,
  });
  assert.equal(extended.session_list, false);
  assert.equal(extended.tool_output_download, true);
  assert.equal(extended.agent_tree, true);

  assert.throws(
    () => decodeCapabilities({ api_version: "v1", routes: [123] }),
    /capabilities\.routes\[0\] must be a string/,
  );
  assert.throws(
    () => decodeCapabilities({ api_version: "v1", routes: [], agent_tree: "yes" }),
    /capabilities\.agent_tree must be a boolean/,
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

function makeWireAgentNode(overrides = {}) {
  return {
    agent_id: "agent-1",
    parent_agent_id: null,
    depth: 1,
    display_name: "researcher",
    role: "explore",
    model: "gpt-5.4-mini",
    status: "completed",
    summary: "Mapped router files",
    turns_used: 4,
    tool_calls: 6,
    failed_tool_calls: 0,
    elapsed_ms: "1820",
    active_children: 0,
    changed_paths: ["crates/merry-web/src/lib.rs"],
    usage: {
      input_tokens: "4200",
      cached_input_tokens: "1600",
      output_tokens: "890",
      reasoning_output_tokens: "310",
      total_tokens: "5090",
    },
    diagnostic: null,
    children: [],
    ...overrides,
  };
}

test("decodes multi-level WebAgentTree with lossless WireInteger usage and nullable fields", () => {
  const tree = decodeAgentTree({
    session_id: "sess-agents",
    total_agents: 3,
    active_agents: 1,
    agents: [
      makeWireAgentNode({
        agent_id: "agent-1",
        active_children: 1,
        children: [
          makeWireAgentNode({
            agent_id: "agent-1.1",
            parent_agent_id: "agent-1",
            depth: 2,
            display_name: null,
            role: "review",
            model: null,
            status: "running",
            summary: "Checking edge cases",
            elapsed_ms: "9007199254740995",
            usage: {
              input_tokens: "1000",
              cached_input_tokens: null,
              output_tokens: "250",
              reasoning_output_tokens: null,
              total_tokens: "1250",
            },
            changed_paths: [],
          }),
        ],
      }),
      makeWireAgentNode({
        agent_id: "agent-2",
        status: "blocked",
        usage: null,
        diagnostic: { code: "subagent_timeout", message: "exceeded turn timeout" },
      }),
    ],
  });

  assert.equal(tree.session_id, "sess-agents");
  assert.equal(tree.total_agents, 3);
  assert.equal(tree.active_agents, 1);
  assert.equal(tree.agents.length, 2);
  assert.equal(tree.agents[0].elapsed_ms, 1820n);
  assert.equal(tree.agents[0].usage?.total_tokens, 5090n);
  assert.equal(tree.agents[0].usage?.cache_creation_input_tokens, null);
  assert.equal(tree.agents[0].children[0].agent_id, "agent-1.1");
  assert.equal(tree.agents[0].children[0].elapsed_ms, 9007199254740995n);
  assert.equal(tree.agents[0].children[0].usage?.cached_input_tokens, null);
  assert.deepEqual(tree.agents[1].diagnostic, {
    code: "subagent_timeout",
    message: "exceeded turn timeout",
  });

  const withCacheWrite = decodeAgentTree({
    session_id: "sess-cache-write",
    total_agents: 1,
    active_agents: 0,
    agents: [
      makeWireAgentNode({
        usage: {
          input_tokens: "4200",
          cached_input_tokens: "1600",
          cache_creation_input_tokens: "9007199254740997",
          output_tokens: "890",
          reasoning_output_tokens: null,
          total_tokens: "5090",
        },
      }),
    ],
  });
  assert.equal(
    withCacheWrite.agents[0].usage?.cache_creation_input_tokens,
    9007199254740997n,
  );
});

test("rejects malformed WebAgentTree payloads strictly", () => {
  assert.throws(
    () => decodeAgentTree({ session_id: "s", total_agents: 0, active_agents: 0, agents: [], extra: 1 }),
    /contains unsupported field: extra/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ elapsed_ms: 1820 })],
    }),
    /elapsed_ms must be a non-negative integer string/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ status: "unknown" })],
    }),
    /status has an unsupported value/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ agent_id: "agent..1" })],
    }),
    /invalid agent id/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ agent_id: ".agent-1" })],
    }),
    /invalid agent id/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ usage: { input_tokens: 10, cached_input_tokens: null, output_tokens: "1", reasoning_output_tokens: null, total_tokens: "11" } })],
    }),
    /usage\.input_tokens must be a non-negative integer string/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ usage: { input_tokens: "10", cached_input_tokens: null, cache_creation_input_tokens: 5, output_tokens: "1", reasoning_output_tokens: null, total_tokens: "11" } })],
    }),
    /usage\.cache_creation_input_tokens must be a non-negative integer string/,
  );
  assert.throws(
    () => decodeAgentTree({
      session_id: "s",
      total_agents: 1,
      active_agents: 0,
      agents: [makeWireAgentNode({ turns_used: -1 })],
    }),
    /turns_used must be a non-negative integer/,
  );
});
