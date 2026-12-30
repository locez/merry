import assert from "node:assert/strict";
import test from "node:test";
import { extractToolSummary, renderJsonTree } from "../dist/render/json-tree.js";

function makeToolCall(toolName, args, extra = {}) {
  return {
    id: "tool-1",
    lane: "tools",
    kind: "tool_call",
    label: toolName,
    summary: extra.summary ?? null,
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
        arguments_json: extra.argsJson ?? "",
        output: extra.output ?? null,
      },
    },
  };
}

test("renderJsonTree renders collapsible branches, depth limits, and escaped tokens", () => {
  const payload = JSON.stringify({
    name: "merry",
    count: 42,
    active: true,
    emptyObj: {},
    emptyArr: [],
    none: null,
    nested: {
      deep: {
        secret: '<script>alert("x")</script>',
      },
    },
    items: ["a", "b"],
  });

  const html = renderJsonTree(payload, 2);
  assert.ok(html.startsWith('<div class="json-tree">'));
  assert.ok(html.includes('<details class="json-branch json-node" open><summary class="json-summary"><span class="json-meta">{ 8 keys }</span></summary>'));
  assert.ok(html.includes('<span class="json-key">"name"</span>: <span class="json-string">&quot;merry&quot;</span>'));
  assert.ok(html.includes('<span class="json-key">"count"</span>: <span class="json-number">42</span>'));
  assert.ok(html.includes('<span class="json-key">"active"</span>: <span class="json-boolean">true</span>'));
  assert.ok(html.includes('<span class="json-key">"none"</span>: <span class="json-null">null</span>'));
  assert.ok(html.includes('<span class="json-meta">{}</span>'));
  assert.ok(html.includes('<span class="json-meta">[]</span>'));
  assert.ok(html.includes('<span class="json-meta">[ 2 items ]</span>'));
  // Depth 2 ("deep") must be collapsed when maxDepthOpen = 2.
  assert.ok(html.includes('<details class="json-branch json-node"><summary class="json-summary"><span class="json-key">"deep"</span>'));
  assert.ok(!/<script[\s>]/i.test(html), "must HTML-escape JSON strings");

  // Explicit maxDepthOpen = 0 collapses even the root object.
  const collapsed = renderJsonTree('{"a":1}', 0);
  assert.ok(collapsed.includes('<details class="json-branch json-node"><summary'));
});

test("renderJsonTree falls back cleanly on invalid, deeply nested, or >3000-node payloads", () => {
  const invalidHtml = renderJsonTree("{not valid json");
  assert.ok(!invalidHtml.includes('class="json-tree"'));
  assert.ok(invalidHtml.includes("{not valid json"));

  // >3000 nodes triggers safe fallback to syntax-highlighted code content.
  const hugeArray = JSON.stringify(Array.from({ length: 3200 }, (_, i) => i));
  const hugeHtml = renderJsonTree(hugeArray);
  assert.ok(!hugeHtml.includes('class="json-tree"'));
  assert.ok(hugeHtml.includes('class="json-number"'));

  // Excessive depth (>32) triggers safe fallback.
  let deep = 1;
  for (let i = 0; i < 40; i += 1) {
    deep = { next: deep };
  }
  const deepHtml = renderJsonTree(JSON.stringify(deep));
  assert.ok(!deepHtml.includes('class="json-tree"'));
  assert.ok(deepHtml.includes('class="json-key"'));
});

test("extractToolSummary produces high-signal summaries for coding tools and fallbacks", () => {
  const readSummary = extractToolSummary(
    makeToolCall("read_file", { path: "crates/merry-web/src/server.rs", start_line: 10, max_lines: 80, mode: "text" }),
  );
  assert.equal(readSummary.primary, "crates/merry-web/src/server.rs");
  assert.deepEqual(readSummary.chips, [
    { key: "lines", value: "10+80" },
    { key: "mode", value: "text" },
  ]);

  const writeSummary = extractToolSummary(
    makeToolCall("write_file", { path: "notes.md", content: "line1\nline2", overwrite: true }),
  );
  assert.equal(writeSummary.primary, "notes.md");
  assert.deepEqual(writeSummary.chips, [
    { key: "size", value: "11 B" },
    { key: "lines", value: "2" },
    { key: "mode", value: "overwrite" },
  ]);

  const patchSummary = extractToolSummary(
    makeToolCall("apply_patch", {
      patch: "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-1\n+2\n*** Add File: src/b.rs\n+hi\n*** End Patch",
    }),
  );
  assert.equal(patchSummary.primary, "src/a.rs (+1 more)");
  assert.deepEqual(patchSummary.chips, [
    { key: "files", value: "2" },
    { key: "add", value: "1" },
    { key: "update", value: "1" },
  ]);

  const procSummary = extractToolSummary(
    makeToolCall("run_process", {
      program: "cargo",
      args: ["test", "-p", "merry-web"],
      working_dir: "crates/merry-web",
      timeout_ms: 30000,
    }),
  );
  assert.equal(procSummary.primary, "cargo test -p merry-web");
  assert.deepEqual(procSummary.chips, [
    { key: "cwd", value: "crates/merry-web" },
    { key: "timeout", value: "30000ms" },
  ]);

  const searchSummary = extractToolSummary(
    makeToolCall("search_files", { pattern: "TrajectoryEvent", path: "web/src", limit: 25 }),
  );
  assert.equal(searchSummary.primary, "TrajectoryEvent");
  assert.deepEqual(searchSummary.chips, [
    { key: "path", value: "web/src" },
    { key: "limit", value: "25" },
  ]);

  const fetchSummary = extractToolSummary(
    makeToolCall("web_fetch", { url: "https://example.com/docs", max_chars: 4000 }),
  );
  assert.equal(fetchSummary.primary, "https://example.com/docs");
  assert.deepEqual(fetchSummary.chips, [{ key: "max", value: "4000" }]);

  const subagentSummary = extractToolSummary(
    makeToolCall("spawn_subagents", {
      tasks: [
        { role: "explore", prompt: "inspect parser" },
        { role: "review", prompt: "audit diff" },
      ],
      wait: "all",
    }),
  );
  assert.equal(subagentSummary.primary, "2 subagents");
  assert.deepEqual(subagentSummary.chips, [
    { key: "tasks", value: "2" },
    { key: "roles", value: "explore, review" },
    { key: "wait", value: "all" },
  ]);

  // Generic fallback reads arguments_json when arguments object is empty.
  const genericSummary = extractToolSummary(
    makeToolCall("custom_mcp_tool", {}, {
      argsJson: JSON.stringify({ target: "cluster-a", dry_run: true, retries: 2 }),
    }),
  );
  assert.equal(genericSummary.primary, "cluster-a");
  assert.deepEqual(genericSummary.chips, [
    { key: "dry_run", value: "true" },
    { key: "retries", value: "2" },
  ]);
});
