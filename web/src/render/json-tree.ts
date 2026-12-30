import type { JsonObject, JsonValue, TrajectoryRecord, TrajectoryToolDetails } from "../trajectory-contract.js";
import { escapeHtml, formatBytes, renderCodeContent } from "../trajectory-format.js";

const MAX_JSON_TREE_BYTES = 512_000;
const MAX_JSON_TREE_NODES = 3000;
const MAX_JSON_TREE_DEPTH = 32;
const MAX_PRIMARY_LENGTH = 120;
const MAX_CHIP_VALUE_LENGTH = 48;

export interface ToolSummaryChip {
  readonly key: string;
  readonly value: string;
}

export interface ToolSummaryView {
  readonly primary: string;
  readonly chips: readonly ToolSummaryChip[];
}

/**
 * Renders valid JSON into a collapsible `<details class="json-branch">` tree
 * with colorized primitive tokens. Falls back cleanly to `renderCodeContent`
 * when input is invalid JSON or exceeds safe size/node/depth bounds.
 */
export function renderJsonTree(rawJson: string, maxDepthOpen = 2): string {
  const trimmed = rawJson.trim();
  if (trimmed.length === 0 || trimmed.length > MAX_JSON_TREE_BYTES) {
    return renderCodeContent(rawJson, "json");
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return renderCodeContent(rawJson, "json");
  }

  const budget = { count: 0, exceeded: false };
  const body = renderNode(parsed, null, 0, maxDepthOpen, budget);
  if (budget.exceeded) {
    return renderCodeContent(rawJson, "json");
  }
  return `<div class="json-tree">${body}</div>`;
}

function renderNode(
  value: unknown,
  labelHtml: string | null,
  depth: number,
  maxDepthOpen: number,
  budget: { count: number; exceeded: boolean },
): string {
  budget.count += 1;
  if (budget.count > MAX_JSON_TREE_NODES || depth > MAX_JSON_TREE_DEPTH) {
    budget.exceeded = true;
    return "";
  }

  const prefix = labelHtml === null ? "" : labelHtml;

  if (value === null) {
    return `<div class="json-node">${prefix}<span class="json-null">null</span></div>`;
  }
  if (typeof value === "boolean") {
    return `<div class="json-node">${prefix}<span class="json-boolean">${value ? "true" : "false"}</span></div>`;
  }
  if (typeof value === "number") {
    return `<div class="json-node">${prefix}<span class="json-number">${escapeHtml(String(value))}</span></div>`;
  }
  if (typeof value === "string") {
    return `<div class="json-node">${prefix}<span class="json-string">${escapeHtml(JSON.stringify(value))}</span></div>`;
  }

  if (Array.isArray(value)) {
    if (value.length === 0) {
      return `<div class="json-node">${prefix}<span class="json-meta">[]</span></div>`;
    }
    const children: string[] = [];
    for (let i = 0; i < value.length; i += 1) {
      const child = renderNode(
        value[i],
        `<span class="json-meta">${i}:</span> `,
        depth + 1,
        maxDepthOpen,
        budget,
      );
      if (budget.exceeded) {
        return "";
      }
      children.push(child);
    }
    const openAttr = depth < maxDepthOpen ? " open" : "";
    const countLabel = `${value.length} ${value.length === 1 ? "item" : "items"}`;
    return (
      `<details class="json-branch json-node"${openAttr}>` +
      `<summary class="json-summary">${prefix}<span class="json-meta">[ ${countLabel} ]</span></summary>` +
      children.join("") +
      `</details>`
    );
  }

  if (typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>);
    if (entries.length === 0) {
      return `<div class="json-node">${prefix}<span class="json-meta">{}</span></div>`;
    }
    const children: string[] = [];
    for (const [key, childValue] of entries) {
      const keyLabel = `<span class="json-key">"${escapeHtml(key)}"</span>: `;
      const child = renderNode(childValue, keyLabel, depth + 1, maxDepthOpen, budget);
      if (budget.exceeded) {
        return "";
      }
      children.push(child);
    }
    const openAttr = depth < maxDepthOpen ? " open" : "";
    const countLabel = `${entries.length} ${entries.length === 1 ? "key" : "keys"}`;
    return (
      `<details class="json-branch json-node"${openAttr}>` +
      `<summary class="json-summary">${prefix}<span class="json-meta">{ ${countLabel} }</span></summary>` +
      children.join("") +
      `</details>`
    );
  }

  return `<div class="json-node">${prefix}<span class="json-null">null</span></div>`;
}

/**
 * Extracts a concise, high-signal raw-text summary and parameter chips for a
 * tool call record. Returned strings are unescaped text; callers must escape
 * before inserting into HTML.
 */
export function extractToolSummary(record: TrajectoryRecord): ToolSummaryView {
  if (record.details.type !== "tool") {
    return {
      primary: truncateSingleLine(record.summary ?? record.label, MAX_PRIMARY_LENGTH),
      chips: [],
    };
  }

  const tool = record.details.tool;
  const toolName = (tool.tool_name ?? record.label).toLowerCase();
  const args = resolveToolArguments(tool);

  if (toolName === "read_file" || toolName === "view_file") {
    return summarizeReadFile(args, record);
  }
  if (toolName === "write_file" || toolName === "create_file") {
    return summarizeWriteFile(args, record);
  }
  if (toolName === "edit_file" || toolName === "replace_in_file") {
    return summarizeEditFile(args, record);
  }
  if (toolName === "apply_patch") {
    return summarizeApplyPatch(args, tool, record);
  }
  if (
    toolName === "run_process" ||
    toolName === "shell" ||
    toolName === "bash" ||
    toolName === "exec_command" ||
    toolName === "run_command"
  ) {
    return summarizeProcess(args, record);
  }
  if (
    toolName === "search_files" ||
    toolName === "grep" ||
    toolName === "grep_search" ||
    toolName === "glob" ||
    toolName === "find_files" ||
    toolName === "list_dir" ||
    toolName === "list_files"
  ) {
    return summarizeSearch(args, record);
  }
  if (toolName === "web_fetch" || toolName === "fetch_url" || toolName === "http_get") {
    return summarizeWebFetch(args, record);
  }
  if (toolName === "search_web" || toolName === "web_search") {
    return summarizeWebSearch(args, record);
  }
  if (
    toolName === "spawn_subagents" ||
    toolName === "invoke_subagent" ||
    toolName === "subagent"
  ) {
    return summarizeSubagents(args, record);
  }

  return summarizeGeneric(args, record);
}

function summarizeReadFile(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const path = firstString(args, ["path", "file_path", "file"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  const startLine = firstNumber(args, ["start_line", "offset", "StartLine"]);
  const endLine = firstNumber(args, ["end_line", "EndLine"]);
  const maxLines = firstNumber(args, ["max_lines", "limit"]);
  if (startLine !== null && endLine !== null) {
    chips.push({ key: "lines", value: `${startLine}-${endLine}` });
  } else if (startLine !== null && maxLines !== null) {
    chips.push({ key: "lines", value: `${startLine}+${maxLines}` });
  } else if (startLine !== null) {
    chips.push({ key: "from", value: `L${startLine}` });
  } else if (maxLines !== null) {
    chips.push({ key: "limit", value: `${maxLines} lines` });
  }
  pushStringChip(chips, args, "mode", ["mode", "format"]);
  pushStringChip(chips, args, "pages", ["pages"]);
  return { primary: truncateSingleLine(path, MAX_PRIMARY_LENGTH), chips };
}

function summarizeWriteFile(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const path = firstString(args, ["path", "file_path", "file"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  const content = firstString(args, ["content", "text", "body"]);
  if (content !== null) {
    chips.push({ key: "size", value: formatBytes(utf8ByteLength(content)) });
    const lineCount = content.length === 0 ? 0 : content.replace(/\r\n?/g, "\n").split("\n").length;
    chips.push({ key: "lines", value: String(lineCount) });
  }
  if (typeof args.append === "boolean" && args.append) {
    chips.push({ key: "mode", value: "append" });
  } else if (typeof args.overwrite === "boolean" && args.overwrite) {
    chips.push({ key: "mode", value: "overwrite" });
  }
  return { primary: truncateSingleLine(path, MAX_PRIMARY_LENGTH), chips };
}

function summarizeEditFile(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const path = firstString(args, ["path", "file_path", "file"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  const edits = args.edits ?? args.Edits;
  if (Array.isArray(edits)) {
    chips.push({ key: "edits", value: String(edits.length) });
  }
  return { primary: truncateSingleLine(path, MAX_PRIMARY_LENGTH), chips };
}

function summarizeApplyPatch(
  args: JsonObject,
  tool: TrajectoryToolDetails,
  record: TrajectoryRecord,
): ToolSummaryView {
  const paths: string[] = [];
  let adds = 0;
  let updates = 0;
  let deletes = 0;

  const patchText = firstString(args, ["patch", "input", "diff", "content"]);
  if (patchText !== null) {
    for (const rawLine of patchText.replace(/\r\n?/g, "\n").split("\n")) {
      const line = rawLine.trim();
      if (line.startsWith("*** Add File: ")) {
        paths.push(line.slice("*** Add File: ".length).trim());
        adds += 1;
      } else if (line.startsWith("*** Update File: ")) {
        paths.push(line.slice("*** Update File: ".length).trim());
        updates += 1;
      } else if (line.startsWith("*** Delete File: ")) {
        paths.push(line.slice("*** Delete File: ".length).trim());
        deletes += 1;
      }
    }
  }

  if (paths.length === 0 && tool.output !== null) {
    try {
      const parsed: unknown = JSON.parse(tool.output.content);
      if (isJsonObject(parsed) && Array.isArray(parsed.changes)) {
        for (const change of parsed.changes) {
          if (isJsonObject(change) && typeof change.path === "string") {
            paths.push(change.path);
            if (change.op === "add") adds += 1;
            else if (change.op === "delete") deletes += 1;
            else updates += 1;
          }
        }
      }
    } catch {
      // Ignore non-JSON outputs.
    }
  }

  const primary = paths.length === 0
    ? fallbackPrimary(record)
    : paths.length === 1
      ? (paths[0] ?? fallbackPrimary(record))
      : `${paths[0] ?? ""} (+${paths.length - 1} more)`;

  const chips: ToolSummaryChip[] = [];
  if (paths.length > 0) {
    chips.push({ key: "files", value: String(paths.length) });
  }
  if (adds > 0) chips.push({ key: "add", value: String(adds) });
  if (updates > 0) chips.push({ key: "update", value: String(updates) });
  if (deletes > 0) chips.push({ key: "delete", value: String(deletes) });

  return { primary: truncateSingleLine(primary, MAX_PRIMARY_LENGTH), chips };
}

function summarizeProcess(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  let command = "";
  const program = firstString(args, ["program", "executable", "binary"]);
  if (program !== null) {
    const argv = readStringArray(args.args ?? args.arguments);
    command = argv.length > 0 ? `${program} ${argv.join(" ")}` : program;
  } else {
    const cmdArray = readStringArray(args.command ?? args.cmd ?? args.argv);
    if (cmdArray.length > 0) {
      command = cmdArray.join(" ");
    } else {
      command = firstString(args, ["command", "command_line", "cmd", "script"]) ?? fallbackPrimary(record);
    }
  }

  const chips: ToolSummaryChip[] = [];
  pushStringChip(chips, args, "cwd", ["working_dir", "cwd", "dir"]);
  const timeout = firstNumber(args, ["timeout_ms", "timeout_secs", "timeout"]);
  if (timeout !== null) {
    const suffix = args.timeout_ms !== undefined ? "ms" : "s";
    chips.push({ key: "timeout", value: `${timeout}${suffix}` });
  }
  pushStringChip(chips, args, "sandbox", ["sandbox", "sandbox_mode"]);
  return { primary: truncateSingleLine(command, MAX_PRIMARY_LENGTH), chips };
}

function summarizeSearch(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const primary = firstString(args, ["pattern", "query", "glob", "regex", "path"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  const pathVal = firstString(args, ["path", "dir", "root", "directory"]);
  if (pathVal !== null && pathVal !== primary) {
    chips.push({ key: "path", value: truncateSingleLine(pathVal, MAX_CHIP_VALUE_LENGTH) });
  }
  pushStringChip(chips, args, "glob", ["glob", "include", "file_pattern"]);
  const limit = firstNumber(args, ["max_results", "limit"]);
  if (limit !== null) {
    chips.push({ key: "limit", value: String(limit) });
  }
  return { primary: truncateSingleLine(primary, MAX_PRIMARY_LENGTH), chips };
}

function summarizeWebFetch(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const url = firstString(args, ["url", "uri", "href"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  pushStringChip(chips, args, "method", ["method"]);
  const maxChars = firstNumber(args, ["max_chars", "max_bytes"]);
  if (maxChars !== null) {
    chips.push({ key: "max", value: String(maxChars) });
  }
  return { primary: truncateSingleLine(url, MAX_PRIMARY_LENGTH), chips };
}

function summarizeWebSearch(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const query = firstString(args, ["query", "q", "search"]) ?? fallbackPrimary(record);
  const chips: ToolSummaryChip[] = [];
  pushStringChip(chips, args, "domain", ["domain", "site"]);
  const limit = firstNumber(args, ["max_results", "limit"]);
  if (limit !== null) {
    chips.push({ key: "limit", value: String(limit) });
  }
  return { primary: truncateSingleLine(query, MAX_PRIMARY_LENGTH), chips };
}

function summarizeSubagents(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const tasks = args.tasks ?? args.agents ?? args.subagents;
  const chips: ToolSummaryChip[] = [];
  if (Array.isArray(tasks) && tasks.length > 0) {
    const roles: string[] = [];
    for (const task of tasks) {
      if (isJsonObject(task)) {
        const role = firstString(task, ["role", "agent", "name"]);
        if (role !== null && !roles.includes(role)) {
          roles.push(role);
        }
      }
    }
    chips.push({ key: "tasks", value: String(tasks.length) });
    if (roles.length > 0) {
      chips.push({ key: "roles", value: truncateSingleLine(roles.join(", "), MAX_CHIP_VALUE_LENGTH) });
    }
    pushStringChip(chips, args, "wait", ["wait"]);

    if (tasks.length === 1 && isJsonObject(tasks[0])) {
      const single = firstString(tasks[0], ["title", "name", "prompt", "task", "role"]);
      if (single !== null) {
        return { primary: truncateSingleLine(single, MAX_PRIMARY_LENGTH), chips };
      }
    }
    return {
      primary: `${tasks.length} ${tasks.length === 1 ? "subagent" : "subagents"}`,
      chips,
    };
  }

  const single = firstString(args, ["prompt", "task", "name", "role"]) ?? fallbackPrimary(record);
  pushStringChip(chips, args, "role", ["role", "agent"]);
  pushStringChip(chips, args, "wait", ["wait"]);
  return { primary: truncateSingleLine(single, MAX_PRIMARY_LENGTH), chips };
}

function summarizeGeneric(args: JsonObject, record: TrajectoryRecord): ToolSummaryView {
  const primaryKeys = [
    "path",
    "file_path",
    "file",
    "command",
    "command_line",
    "cmd",
    "program",
    "query",
    "url",
    "pattern",
    "target",
    "name",
    "id",
    "title",
    "prompt",
    "message",
  ];
  let primaryKey: string | null = null;
  let primaryValue: string | null = null;
  for (const key of primaryKeys) {
    const val = args[key];
    if (typeof val === "string" && val.trim().length > 0) {
      primaryKey = key;
      primaryValue = val;
      break;
    }
  }

  const chips: ToolSummaryChip[] = [];
  for (const [key, value] of Object.entries(args)) {
    if (key === primaryKey || chips.length >= 4) {
      continue;
    }
    const formatted = formatScalarChipValue(value);
    if (formatted !== null) {
      chips.push({ key, value: formatted });
    }
  }

  return {
    primary: truncateSingleLine(primaryValue ?? fallbackPrimary(record), MAX_PRIMARY_LENGTH),
    chips,
  };
}

function resolveToolArguments(tool: TrajectoryToolDetails): JsonObject {
  if (Object.keys(tool.arguments).length > 0) {
    return tool.arguments;
  }
  const raw = tool.arguments_json.trim();
  if (raw.length === 0) {
    return {};
  }
  try {
    const parsed: unknown = JSON.parse(raw);
    return isJsonObject(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

function fallbackPrimary(record: TrajectoryRecord): string {
  return record.summary ?? record.label;
}

function firstString(obj: JsonObject, keys: readonly string[]): string | null {
  for (const key of keys) {
    const value = obj[key];
    if (typeof value === "string" && value.trim().length > 0) {
      return value;
    }
  }
  return null;
}

function firstNumber(obj: JsonObject, keys: readonly string[]): number | null {
  for (const key of keys) {
    const value = obj[key];
    if (typeof value === "number" && Number.isFinite(value)) {
      return value;
    }
  }
  return null;
}

function readStringArray(value: JsonValue | undefined): string[] {
  if (!Array.isArray(value)) {
    return [];
  }
  const out: string[] = [];
  for (const entry of value) {
    if (typeof entry === "string") {
      out.push(entry);
    }
  }
  return out;
}

function pushStringChip(
  chips: ToolSummaryChip[],
  obj: JsonObject,
  chipKey: string,
  sourceKeys: readonly string[],
): void {
  const val = firstString(obj, sourceKeys);
  if (val !== null) {
    chips.push({ key: chipKey, value: truncateSingleLine(val, MAX_CHIP_VALUE_LENGTH) });
  }
}

function formatScalarChipValue(value: JsonValue): string | null {
  if (typeof value === "string" && value.trim().length > 0) {
    return truncateSingleLine(value, MAX_CHIP_VALUE_LENGTH);
  }
  if (typeof value === "number" && Number.isFinite(value)) {
    return String(value);
  }
  if (typeof value === "boolean") {
    return value ? "true" : "false";
  }
  if (Array.isArray(value)) {
    return `${value.length} ${value.length === 1 ? "item" : "items"}`;
  }
  return null;
}

function truncateSingleLine(value: string, maxLen: number): string {
  const single = value.replace(/\s+/g, " ").trim();
  if (single.length <= maxLen) {
    return single;
  }
  return `${single.slice(0, Math.max(maxLen - 1, 1))}…`;
}

function utf8ByteLength(value: string): number {
  return new TextEncoder().encode(value).byteLength;
}

function isJsonObject(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
