import type { ToolSpec, TrajectoryPromptSnapshot } from "../trajectory-contract.js";
import { escapeHtml, highlightPlainText } from "../trajectory-format.js";
import { renderJsonTree } from "./json-tree.js";
import { renderMarkdown } from "./markdown-render.js";

/** Alias for `ToolSpec` in trajectory snapshots. */
export type TrajectoryToolSpec = ToolSpec;

export interface ParsedPromptBlock {
  readonly index: number;
  readonly tag: string;
  readonly label: string;
  readonly body: string;
  readonly chars: number;
  readonly lines: number;
}

const KNOWN_TAG_LABELS: Readonly<Record<string, string>> = {
  base_instructions: "Base Instructions",
  merry_project_rules: "Project Rules",
  merry_skill_catalog: "Skill Catalog",
  merry_global_instructions: "Global Instructions",
  merry_reasoning_language: "Reasoning Language",
  merry_coding_policy: "Coding Policy",
  merry_runtime_instructions: "Runtime Instructions",
  merry_progress_commentary: "Progress Commentary",
  merry_memory: "Durable Memory",
  merry_subagent_role: "Subagent Role",
  merry_subagent_instructions: "Subagent Instructions",
  merry_subagent_workspace_scope: "Subagent Workspace Scope",
  merry_compiled_context: "Compiled Context",
  merry_checkpoint: "Checkpoint",
  merry_task_anchor: "Task Anchor",
  merry_loop_control: "Loop Control",
  merry_steering_note: "Steering Note",
};

/**
 * Splits a session's `TrajectoryPromptSnapshot` into labeled blocks, unwrapping
 * `<merry_*>` XML tags while preserving plain base instruction segments.
 */
export function parsePromptBlocks(prompt: TrajectoryPromptSnapshot): readonly ParsedPromptBlock[] {
  const ordered = [...prompt.stable_blocks].sort((a, b) => a.sequence_order - b.sequence_order);
  const parsed: ParsedPromptBlock[] = [];
  const tagPattern = /<(merry_[a-z0-9_]+)(?:\s[^>]*)?>([\s\S]*?)<\/\1>/gi;

  const pushBlock = (tag: string, rawBody: string): void => {
    const body = rawBody.replace(/\r\n?/g, "\n").trim();
    if (body.length === 0) {
      return;
    }
    parsed.push({
      index: parsed.length,
      tag,
      label: labelForPromptTag(tag),
      body,
      chars: body.length,
      lines: body.split("\n").length,
    });
  };

  for (const block of ordered) {
    const content = block.content.replace(/\r\n?/g, "\n");
    tagPattern.lastIndex = 0;
    let lastIndex = 0;
    let match: RegExpExecArray | null = tagPattern.exec(content);

    while (match !== null) {
      const before = content.slice(lastIndex, match.index);
      if (before.trim().length > 0) {
        pushBlock("base_instructions", before);
      }
      const tag = (match[1] ?? "base_instructions").toLowerCase();
      pushBlock(tag, match[2] ?? "");
      lastIndex = tagPattern.lastIndex;
      match = tagPattern.exec(content);
    }

    const tail = content.slice(lastIndex);
    if (tail.trim().length > 0) {
      pushBlock("base_instructions", tail);
    }
  }

  return parsed;
}

/**
 * Renders the searchable, collapsible System Prompt modal body with per-block
 * labels, character/line metrics, and copy buttons.
 */
export function renderPromptModalBody(
  prompt: TrajectoryPromptSnapshot | null,
  query = "",
): string {
  if (prompt === null) {
    return '<p class="empty-state">No prompt snapshot recorded for this session.</p>';
  }

  const blocks = parsePromptBlocks(prompt);
  if (blocks.length === 0) {
    return '<p class="empty-state">No stable prompt blocks recorded for this session.</p>';
  }

  const trimmedQuery = query.trim();
  const needle = trimmedQuery.toLowerCase();
  const filtered = needle.length === 0
    ? blocks
    : blocks.filter((block) =>
      block.label.toLowerCase().includes(needle) ||
      block.tag.toLowerCase().includes(needle) ||
      block.body.toLowerCase().includes(needle),
    );

  const totalChars = blocks.reduce((sum, block) => sum + block.chars, 0);
  const dynamicMeta = prompt.dynamic_context_count > 0n
    ? ` &middot; ${prompt.dynamic_context_count.toString()} dynamic context${prompt.latest_dynamic_sequence !== null ? ` (seq ${prompt.latest_dynamic_sequence.toString()})` : ""}`
    : "";
  const summaryMeta =
    `<div class="prompt-block-meta">` +
    `${filtered.length} / ${blocks.length} ${blocks.length === 1 ? "block" : "blocks"} &middot; ${totalChars.toLocaleString("en-US")} chars${dynamicMeta}` +
    `</div>`;

  if (filtered.length === 0) {
    return `${summaryMeta}<p class="empty-state">No prompt blocks match &ldquo;${escapeHtml(trimmedQuery)}&rdquo;.</p>`;
  }

  const blocksHtml = filtered.map((block, idx) => {
    const isOpen = needle.length > 0 || idx === 0;
    const openAttr = isOpen ? " open" : "";
    const lineUnit = block.lines === 1 ? "line" : "lines";
    const meta = `${escapeHtml(block.tag)} &middot; ${block.lines} ${lineUnit} &middot; ${block.chars.toLocaleString("en-US")} chars`;
    return (
      `<details class="prompt-block" data-prompt-index="${block.index}" data-prompt-tag="${escapeHtml(block.tag)}"${openAttr}>` +
      `<summary class="prompt-block-header">` +
      `<span class="prompt-block-badge">${highlightPlainText(block.label, trimmedQuery)}</span>` +
      `<span class="prompt-block-meta">${meta}</span>` +
      `<button type="button" class="copy-btn" data-action="copy-prompt-block" data-copy-text="${escapeHtml(block.body)}" aria-label="Copy ${escapeHtml(block.label)}">Copy</button>` +
      `</summary>` +
      `<div class="prompt-block-body">${renderMarkdown(block.body, trimmedQuery)}</div>` +
      `</details>`
    );
  }).join("");

  return `${summaryMeta}${blocksHtml}`;
}

/**
 * Renders the filterable Tool Catalog modal body showing tool names, `strict`
 * badges, descriptions, and collapsible JSON parameter schemas.
 */
export function renderToolCatalogModalBody(
  specs: readonly ToolSpec[],
  query = "",
): string {
  if (specs.length === 0) {
    return '<p class="empty-state">No tool specifications registered for this session.</p>';
  }

  const trimmedQuery = query.trim();
  const needle = trimmedQuery.toLowerCase();

  const matches = specs
    .map((spec) => {
      const schemaJson = JSON.stringify(spec.input_schema);
      const schemaMatched = needle.length > 0 && schemaJson.toLowerCase().includes(needle);
      const textMatched = needle.length === 0 ||
        spec.name.toLowerCase().includes(needle) ||
        spec.description.toLowerCase().includes(needle);
      return { spec, schemaJson, schemaMatched, matched: textMatched || schemaMatched };
    })
    .filter((entry) => entry.matched);

  const summaryMeta = `<div class="prompt-block-meta">${matches.length} / ${specs.length} ${specs.length === 1 ? "tool" : "tools"}</div>`;
  if (matches.length === 0) {
    return `${summaryMeta}<p class="empty-state">No tools match &ldquo;${escapeHtml(trimmedQuery)}&rdquo;.</p>`;
  }

  const cardsHtml = matches.map(({ spec, schemaJson, schemaMatched }) => {
    const strictBadge = spec.strict !== false
      ? '<span class="tool-spec-badge">Strict</span>'
      : "";
    const schemaMeta = describeSchemaParams(spec.input_schema);
    const openAttr = schemaMatched ? " open" : "";
    return (
      `<article class="tool-spec-card" data-tool-name="${escapeHtml(spec.name)}">` +
      `<header class="tool-spec-header">` +
      `<code class="tool-spec-name">${highlightPlainText(spec.name, trimmedQuery)}</code>` +
      strictBadge +
      `</header>` +
      `<p class="tool-spec-desc">${highlightPlainText(spec.description, trimmedQuery)}</p>` +
      `<details class="tool-spec-schema"${openAttr}>` +
      `<summary class="json-summary">Parameters schema${schemaMeta}</summary>` +
      renderJsonTree(schemaJson, 2) +
      `</details>` +
      `</article>`
    );
  }).join("");

  return `${summaryMeta}${cardsHtml}`;
}

function labelForPromptTag(tag: string): string {
  const known = KNOWN_TAG_LABELS[tag];
  if (known !== undefined) {
    return known;
  }
  const stripped = tag.startsWith("merry_") ? tag.slice("merry_".length) : tag;
  return stripped
    .split("_")
    .filter((part) => part.length > 0)
    .map((part) => `${(part[0] ?? "").toUpperCase()}${part.slice(1)}`)
    .join(" ");
}

function describeSchemaParams(schema: ToolSpec["input_schema"]): string {
  if (typeof schema === "boolean") {
    return ` <span class="json-meta">(${schema ? "any" : "none"})</span>`;
  }
  const properties = schema.properties;
  if (typeof properties !== "object" || properties === null || Array.isArray(properties)) {
    return "";
  }
  const propCount = Object.keys(properties).length;
  const required = Array.isArray(schema.required) ? schema.required.length : 0;
  const parts = [`${propCount} ${propCount === 1 ? "param" : "params"}`];
  if (required > 0) {
    parts.push(`${required} required`);
  }
  return ` <span class="json-meta">(${escapeHtml(parts.join(", "))})</span>`;
}
