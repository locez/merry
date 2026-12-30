import assert from "node:assert/strict";
import test from "node:test";
import {
  detectDiffPayload,
  renderDiffDocument,
  renderPatchEnvelope,
} from "../dist/render/diff-render.js";

function makeToolRecord({ toolName = "apply_patch", args = {}, argsJson = "", output = null }) {
  return {
    id: "rec-1",
    lane: "tools",
    kind: "tool_call",
    label: toolName,
    summary: null,
    status: "succeeded",
    start_sequence: 1n,
    sequence_order: 0,
    turn_id: 1n,
    end_sequence: 1n,
    parent_id: null,
    tool_call_id: "call-1",
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: {
      type: "tool",
      tool: {
        tool_name: toolName,
        arguments: args,
        arguments_json: argsJson,
        output,
      },
    },
  };
}

function makeMessageRecord(content) {
  return {
    id: "msg-1",
    lane: "model",
    kind: "assistant_message",
    label: "Assistant",
    summary: null,
    status: "completed",
    start_sequence: 2n,
    sequence_order: 0,
    turn_id: 1n,
    end_sequence: 2n,
    parent_id: null,
    tool_call_id: null,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: { type: "message", content },
  };
}

test("detectDiffPayload parses Merry apply_patch add, update, and delete sections", () => {
  const patchText = [
    "*** Begin Patch",
    "*** Add File: src/new.rs",
    "+pub fn hello() {}",
    "+// <script>alert(1)</script>",
    "*** Update File: src/lib.rs",
    "@@",
    " fn run() {",
    "-    old_call();",
    "+    new_call();",
    " }",
    "*** Delete File: src/old.rs",
    "*** End Patch",
  ].join("\n");

  const doc = detectDiffPayload(makeToolRecord({ args: { patch: patchText } }));
  assert.ok(doc !== null);
  assert.equal(doc.source, "apply_patch");
  assert.equal(doc.files.length, 3);
  assert.equal(doc.totalAdditions, 3);
  assert.equal(doc.totalDeletions, 1);

  assert.equal(doc.files[0].op, "add");
  assert.equal(doc.files[0].path, "src/new.rs");
  assert.equal(doc.files[0].additions, 2);

  assert.equal(doc.files[1].op, "update");
  assert.equal(doc.files[1].path, "src/lib.rs");
  assert.equal(doc.files[1].additions, 1);
  assert.equal(doc.files[1].deletions, 1);

  assert.equal(doc.files[2].op, "delete");
  assert.equal(doc.files[2].path, "src/old.rs");

  const html = renderDiffDocument(doc);
  assert.ok(html.includes('class="diff-view"'));
  assert.ok(html.includes('class="diff-summary"'));
  assert.ok(html.includes('class="diff-file-badge is-add"'));
  assert.ok(html.includes('class="diff-file-badge is-update"'));
  assert.ok(html.includes('class="diff-file-badge is-delete"'));
  assert.ok(html.includes('class="diff-stat-add">+3</span>'));
  assert.ok(html.includes('class="diff-stat-del">-1</span>'));
  assert.ok(html.includes('class="diff-line diff-add"'));
  assert.ok(html.includes('class="diff-line diff-del"'));
  assert.ok(html.includes('class="diff-line diff-hunk"'));
  assert.ok(html.includes('class="diff-line diff-ctx"'));
  assert.ok(!/<script[\s>]/i.test(html), "must HTML-escape diff content");
  assert.ok(html.includes("&lt;script&gt;alert(1)&lt;/script&gt;"));
});

test("detectDiffPayload supports apply_patch via arguments_json fallback and workspace patch marker", () => {
  const patch = "*** Begin Workspace Patch\n*** Update File: a.txt\n@@\n-before\n+after\n*** End Workspace Patch";
  const doc = detectDiffPayload(makeToolRecord({ args: {}, argsJson: JSON.stringify({ patch }) }));
  assert.ok(doc !== null);
  assert.equal(doc.source, "apply_patch");
  assert.equal(doc.files[0].path, "a.txt");
  assert.equal(doc.totalAdditions, 1);
  assert.equal(doc.totalDeletions, 1);
});

test("detectDiffPayload parses standard unified diffs with exact line gutters", () => {
  const unified = [
    "diff --git a/src/app.ts b/src/app.ts",
    "index 1111111..2222222 100644",
    "--- a/src/app.ts",
    "+++ b/src/app.ts",
    "@@ -10,3 +10,4 @@ export function init() {",
    " const x = 1;",
    "-const y = 2;",
    "+const y = 3;",
    "+const z = 4;",
    " return x;",
  ].join("\n");

  const doc = detectDiffPayload(makeToolRecord({
    toolName: "run_process",
    output: { kind: "text", content: unified, truncated: false },
  }));
  assert.ok(doc !== null);
  assert.equal(doc.source, "unified_diff");
  assert.equal(doc.files.length, 1);
  assert.equal(doc.files[0].path, "src/app.ts");
  assert.equal(doc.files[0].op, "update");
  assert.equal(doc.totalAdditions, 2);
  assert.equal(doc.totalDeletions, 1);

  const lines = doc.files[0].hunks[0].lines;
  assert.deepEqual(lines[0], { kind: "ctx", oldLine: 10, newLine: 10, text: "const x = 1;" });
  assert.deepEqual(lines[1], { kind: "del", oldLine: 11, newLine: null, text: "const y = 2;" });
  assert.deepEqual(lines[2], { kind: "add", oldLine: null, newLine: 11, text: "const y = 3;" });
  assert.deepEqual(lines[3], { kind: "add", oldLine: null, newLine: 12, text: "const z = 4;" });
  assert.deepEqual(lines[4], { kind: "ctx", oldLine: 12, newLine: 13, text: "return x;" });
});

test("detectDiffPayload and renderPatchEnvelope handle Merry apply_patch JSON envelopes", () => {
  const envelope = JSON.stringify({
    ok: true,
    tool: "apply_patch",
    changes: [
      {
        path: "crates/merry-web/src/<bad>.rs",
        op: "update",
        hunks: 2,
        lines_before: 20,
        lines_after: 21,
        bytes_before: 512,
        bytes_after: 540,
        lines: [
          { kind: "context", old_line: 3, new_line: 3, text: "fn a() {" },
          { kind: "remove", old_line: 4, text: "    old();" },
          { kind: "add", new_line: 4, text: "    new_one();" },
          { kind: "add", new_line: 5, text: "    new_two();" },
          { kind: "context", old_line: 15, new_line: 16, text: "fn b() {}" },
        ],
      },
      {
        path: "legacy.txt",
        op: "delete",
        hunks: 0,
        lines_before: 4,
        lines_after: 0,
        bytes_before: 40,
        bytes_after: 0,
        lines: [],
      },
    ],
  });

  const doc = detectDiffPayload(makeToolRecord({
    output: { kind: "json", content: envelope, truncated: false },
  }));
  assert.ok(doc !== null);
  assert.equal(doc.source, "patch_envelope");
  assert.equal(doc.files.length, 2);
  // Non-contiguous lines (4 -> 15) split into 2 hunks cleanly.
  assert.equal(doc.files[0].hunks.length, 2);
  assert.equal(doc.files[0].additions, 2);
  assert.equal(doc.files[0].deletions, 1);
  assert.equal(doc.files[1].op, "delete");
  assert.equal(doc.files[1].deletions, 4);

  const html = renderPatchEnvelope(envelope);
  assert.ok(html !== null);
  assert.ok(html.includes("crates/merry-web/src/&lt;bad&gt;.rs"));
  assert.ok(html.includes("Deleted file (4 lines)"));
  assert.equal(renderPatchEnvelope('{"ok": true, "message": "not a patch"}'), null);
  assert.equal(renderPatchEnvelope("plain text"), null);
});

test("detectDiffPayload ignores regular prose and Markdown horizontal rules", () => {
  const mdMessage = makeMessageRecord("# Title\n\n---\n\nJust normal text with +++ and --- mentions.");
  assert.equal(detectDiffPayload(mdMessage), null);
});
