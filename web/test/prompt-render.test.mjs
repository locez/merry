import assert from "node:assert/strict";
import test from "node:test";
import {
  parsePromptBlocks,
  renderPromptModalBody,
  renderToolCatalogModalBody,
} from "../dist/render/prompt-render.js";

const samplePrompt = {
  dynamic_context_count: 3n,
  latest_dynamic_sequence: 41n,
  stable_blocks: [
    {
      id: "pb-2",
      sequence_order: 2,
      content: "<merry_project_rules>\nAlways run `cargo test`.\nNever commit secrets.\n</merry_project_rules>",
    },
    {
      id: "pb-0",
      sequence_order: 0,
      content: "You are Merry.\n\n<merry_skill_catalog>\n- code-review: audit diffs\n</merry_skill_catalog>",
    },
    {
      id: "pb-3",
      sequence_order: 3,
      content: "<merry_global_instructions>Keep responses concise.</merry_global_instructions>\n<merry_reasoning_language>Reply in user language.</merry_reasoning_language>\n<merry_custom_guard>Check <script>x</script>.</merry_custom_guard>",
    },
  ],
};

test("parsePromptBlocks orders, unwraps merry XML blocks, and computes metrics", () => {
  const blocks = parsePromptBlocks(samplePrompt);
  assert.equal(blocks.length, 6);

  assert.deepEqual(
    blocks.map((b) => ({ index: b.index, tag: b.tag, label: b.label })),
    [
      { index: 0, tag: "base_instructions", label: "Base Instructions" },
      { index: 1, tag: "merry_skill_catalog", label: "Skill Catalog" },
      { index: 2, tag: "merry_project_rules", label: "Project Rules" },
      { index: 3, tag: "merry_global_instructions", label: "Global Instructions" },
      { index: 4, tag: "merry_reasoning_language", label: "Reasoning Language" },
      { index: 5, tag: "merry_custom_guard", label: "Custom Guard" },
    ],
  );

  assert.equal(blocks[2].lines, 2);
  assert.equal(blocks[2].chars, "Always run `cargo test`.\nNever commit secrets.".length);
});

test("renderPromptModalBody renders collapsible blocks, search hits, copy buttons, and escapes XSS", () => {
  assert.match(renderPromptModalBody(null, ""), /No prompt snapshot/);

  const fullHtml = renderPromptModalBody(samplePrompt, "");
  assert.ok(fullHtml.includes("6 / 6 blocks"));
  assert.ok(fullHtml.includes("3 dynamic context (seq 41)"));
  assert.ok(fullHtml.includes('class="prompt-block"'));
  assert.ok(fullHtml.includes('class="prompt-block-header"'));
  assert.ok(fullHtml.includes('class="prompt-block-badge"'));
  assert.ok(fullHtml.includes('class="prompt-block-meta"'));
  assert.ok(fullHtml.includes('class="prompt-block-body"'));
  assert.ok(fullHtml.includes('class="copy-btn" data-action="copy-prompt-block"'));
  assert.ok(!/<script[\s>]/i.test(fullHtml), "must HTML-escape prompt contents");
  assert.ok(!/onclick\s*=/i.test(fullHtml));

  // Query filters blocks, opens matching details, and wraps matches in <mark class="search-hit">.
  const filteredHtml = renderPromptModalBody(samplePrompt, "cargo test");
  assert.ok(filteredHtml.includes("1 / 6 blocks"));
  assert.ok(filteredHtml.includes("Project Rules"));
  assert.ok(!filteredHtml.includes("Skill Catalog"));
  assert.ok(filteredHtml.includes('<details class="prompt-block" data-prompt-index="2" data-prompt-tag="merry_project_rules" open>'));
  assert.ok(filteredHtml.includes('<mark class="search-hit">cargo test</mark>'));

  const noMatchHtml = renderPromptModalBody(samplePrompt, "nonexistent-needle");
  assert.ok(noMatchHtml.includes("0 / 6 blocks"));
  assert.ok(noMatchHtml.includes("No prompt blocks match"));
});

test("renderToolCatalogModalBody renders tool cards, strict badges, schemas, and query filtering", () => {
  const specs = [
    {
      name: "read_file",
      description: "Read a UTF-8 file <safe>.",
      strict: true,
      input_schema: {
        type: "object",
        properties: {
          path: { type: "string" },
          start_line: { type: "integer" },
        },
        required: ["path"],
      },
    },
    {
      name: "run_process",
      description: "Run a workspace command.",
      strict: false,
      input_schema: {
        type: "object",
        properties: {
          program: { type: "string" },
        },
        required: ["program"],
      },
    },
    {
      name: "noop_tool",
      description: "Accepts any payload.",
      input_schema: true,
    },
  ];

  assert.match(renderToolCatalogModalBody([], ""), /No tool specifications/);

  const html = renderToolCatalogModalBody(specs, "");
  assert.ok(html.includes("3 / 3 tools"));
  assert.ok(html.includes('class="tool-spec-card"'));
  assert.ok(html.includes('class="tool-spec-header"'));
  assert.ok(html.includes('class="tool-spec-name"'));
  assert.ok(html.includes('<span class="tool-spec-badge">Strict</span>'));
  assert.ok(html.includes('class="tool-spec-desc"'));
  assert.ok(html.includes('class="tool-spec-schema"'));
  assert.ok(html.includes("2 params, 1 required"));
  assert.ok(html.includes("&lt;safe&gt;"));
  // Both read_file (strict: true) and noop_tool (strict omitted => default true in merry-core)
  // render the Strict badge; run_process (strict: false) does not.
  assert.equal(html.match(/tool-spec-badge/g)?.length, 2);
  const runProcessCard = html.match(/<article class="tool-spec-card" data-tool-name="run_process">.*?<\/article>/s)?.[0] ?? "";
  assert.ok(runProcessCard.length > 0 && !runProcessCard.includes("tool-spec-badge"));
  const noopCard = html.match(/<article class="tool-spec-card" data-tool-name="noop_tool">.*?<\/article>/s)?.[0] ?? "";
  assert.ok(noopCard.includes('<span class="tool-spec-badge">Strict</span>'));

  // Query matching inside schema auto-expands the schema <details>.
  const schemaSearch = renderToolCatalogModalBody(specs, "start_line");
  assert.ok(schemaSearch.includes("1 / 3 tools"));
  assert.ok(schemaSearch.includes('<details class="tool-spec-schema" open>'));
  assert.ok(!schemaSearch.includes("run_process"));

  // Query matching tool name highlights match.
  const nameSearch = renderToolCatalogModalBody(specs, "run_process");
  assert.ok(nameSearch.includes('<mark class="search-hit">run_process</mark>'));
});
