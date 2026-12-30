import assert from "node:assert/strict";
import test from "node:test";
import { decodeSnapshot } from "../dist/trajectory-contract.js";
import {
  exportTrajectoryMarkdown,
  serializeSnapshotJson,
} from "../dist/model/export-model.js";

function sampleSnapshot() {
  return {
    session_id: "sess-export",
    revision: 9007199254740993n,
    latest_sequence: 18446744073709551615n,
    closed: true,
    prompt: {
      stable_blocks: [
        { id: "prompt-1", sequence_order: 0, content: "Be concise.\n```md\nexample\n```" },
      ],
      dynamic_context_count: 3n,
      latest_dynamic_sequence: 10n,
    },
    tool_specs: [
      { name: "read_file", description: "Read file", input_schema: { type: "object" }, strict: true },
    ],
    records: [
      {
        id: "u-1",
        lane: "input",
        kind: "user_input",
        label: "User input",
        summary: "Inspect README",
        status: "completed",
        start_sequence: 1n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 1n,
        parent_id: null,
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: 1000n,
        finished_at_ms: 1020n,
        details: { type: "message", content: "Inspect README.md" },
      },
      {
        id: "t-1",
        lane: "tools",
        kind: "tool_call",
        label: "Read file",
        summary: "read_file()",
        status: "failed",
        start_sequence: 2n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 3n,
        parent_id: "u-1",
        tool_call_id: "call-1",
        diagnostic: { code: "E_PERM", message: "access denied" },
        started_at_ms: 1100n,
        finished_at_ms: 2300n,
        details: {
          type: "tool",
          tool: {
            tool_name: "read_file",
            arguments: { path: "README.md" },
            arguments_json: '{"path":"README.md"}',
            output: { kind: "text", content: "```rust\nfn main() {}\n```", truncated: true },
          },
        },
      },
    ],
  };
}

test("serializeSnapshotJson preserves 64-bit WireInteger values and round-trips through decodeSnapshot", () => {
  const snapshot = sampleSnapshot();
  const jsonText = serializeSnapshotJson(snapshot);
  const parsed = JSON.parse(jsonText);

  assert.equal(parsed.revision, "9007199254740993");
  assert.equal(parsed.latest_sequence, "18446744073709551615");

  const decoded = decodeSnapshot(parsed);
  assert.equal(decoded.revision, snapshot.revision);
  assert.equal(decoded.latest_sequence, snapshot.latest_sequence);
  assert.equal(decoded.records.length, 2);
  assert.equal(decoded.tool_specs[0].strict, true);
});

test("exportTrajectoryMarkdown renders turns, loaded tool outputs, diagnostics, and safe backtick fences", () => {
  const snapshot = sampleSnapshot();
  const loaded = new Map([
    [
      "call-1",
      {
        call_id: "call-1",
        kind: "text",
        content: "full output with ```triple``` ticks",
        truncated: false,
        byte_length: 35n,
      },
    ],
  ]);

  const markdown = exportTrajectoryMarkdown(snapshot, {
    includePrompt: true,
    toolOutputs: loaded,
  });

  assert.match(markdown, /# Merry Trajectory: `sess-export`/);
  assert.match(markdown, /## System Prompt/);
  assert.match(markdown, /````text/);
  assert.match(markdown, /## Turn 1 \(#1 -> #3\)/);
  assert.match(markdown, /### Tool: `read_file` \[failed\]/);
  assert.match(markdown, /full output with ```triple``` ticks/);
  assert.match(markdown, /> \*\*Diagnostic \(`E_PERM`\)\*\*: access denied/);
});
