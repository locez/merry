import type {
  TrajectoryRecord,
  TrajectorySnapshot,
  WebToolOutput,
  WireInteger,
} from "../trajectory-contract.js";
import { buildMessageGroups, compareRecords } from "../trajectory-message-model.js";
import { computeSessionStats } from "./filter-model.js";

export interface SnapshotJsonExportOptions {
  readonly records?: readonly TrajectoryRecord[];
  readonly pretty?: boolean;
}

export interface MarkdownExportOptions {
  readonly records?: readonly TrajectoryRecord[];
  readonly includePrompt?: boolean;
  readonly toolOutputs?: ReadonlyMap<string, WebToolOutput>;
}

/**
 * Serializes a decoded `TrajectorySnapshot` back into lossless wire JSON,
 * preserving every `WireInteger` (`bigint`) as an exact decimal string.
 */
export function serializeSnapshotJson(
  snapshot: TrajectorySnapshot,
  options: SnapshotJsonExportOptions = {},
): string {
  const records = options.records === undefined
    ? [...snapshot.records].sort(compareRecords)
    : [...options.records].sort(compareRecords);
  const payload: TrajectorySnapshot = {
    ...snapshot,
    records,
  };
  const space = options.pretty === false ? undefined : 2;
  return JSON.stringify(
    payload,
    (_key: string, value: unknown) => (typeof value === "bigint" ? value.toString() : value),
    space,
  );
}

/** Exports a trajectory snapshot (or filtered subset) as a readable Markdown transcript. */
export function exportTrajectoryMarkdown(
  snapshot: TrajectorySnapshot,
  options: MarkdownExportOptions = {},
): string {
  const records = options.records === undefined
    ? [...snapshot.records].sort(compareRecords)
    : [...options.records].sort(compareRecords);
  const groups = buildMessageGroups(records);
  const stats = computeSessionStats(snapshot, records, groups, records.length);

  const lines: string[] = [
    `# Merry Trajectory: \`${snapshot.session_id}\``,
    "",
    `- **Status**: ${snapshot.closed ? "Closed" : "Live"}`,
    `- **Revision**: ${snapshot.revision.toString()}`,
    `- **Latest sequence**: #${snapshot.latest_sequence.toString()}`,
    `- **Records**: ${records.length} (${stats.turnCount} turns, ${stats.toolCallCount} tool calls, ${stats.errorCount} errors)`,
  ];
  if (stats.totalDurationMs !== null) {
    lines.push(`- **Duration**: ${formatDuration(stats.totalDurationMs)}`);
  }
  lines.push("");

  if (options.includePrompt && snapshot.prompt.stable_blocks.length > 0) {
    lines.push("## System Prompt", "");
    lines.push(
      `Retained blocks: ${snapshot.prompt.stable_blocks.length} · Dynamic context observations: ${snapshot.prompt.dynamic_context_count.toString()}`,
      "",
    );
    const orderedBlocks = [...snapshot.prompt.stable_blocks].sort(
      (left, right) => left.sequence_order - right.sequence_order,
    );
    for (const block of orderedBlocks) {
      lines.push(`### Prompt Block ${block.sequence_order + 1}`, "");
      lines.push(fencedBlock(block.content, "text"), "");
    }
  }

  if (groups.length === 0) {
    lines.push("_No records to export._", "");
    return lines.join("\n");
  }

  for (const group of groups) {
    const title = group.number === 0
      ? "Session History"
      : `Turn ${group.number}`;
    const seqRange = formatSequenceRange(group.startSequence, group.endSequence);
    lines.push(`## ${title} (${seqRange})`, "");
    for (const record of group.records) {
      appendRecordMarkdown(lines, record, options.toolOutputs);
    }
  }

  return lines.join("\n");
}

function appendRecordMarkdown(
  lines: string[],
  record: TrajectoryRecord,
  toolOutputs?: ReadonlyMap<string, WebToolOutput>,
): void {
  const seq = formatSequenceRange(record.start_sequence, record.end_sequence ?? record.start_sequence);
  const timing = record.started_at_ms !== null && record.finished_at_ms !== null
    ? ` · ${formatDuration(record.finished_at_ms > record.started_at_ms ? record.finished_at_ms - record.started_at_ms : 0n)}`
    : "";

  if (record.details.type === "message") {
    const speaker = record.kind === "user_input" ? "User" : "Assistant";
    lines.push(`### ${speaker} (${seq}${timing})`, "");
    lines.push(record.details.content.trimEnd(), "");
  } else if (record.details.type === "tool") {
    const tool = record.details.tool;
    const name = tool.tool_name ?? record.label;
    lines.push(`### Tool: \`${name}\` [${record.status}] (${seq}${timing})`, "");
    const rawArgs = tool.arguments_json.length > 0
      ? tool.arguments_json
      : JSON.stringify(tool.arguments, null, 2);
    lines.push("**Arguments**", "", fencedBlock(rawArgs, "json"), "");

    const loadedOutput = record.tool_call_id === null
      ? undefined
      : toolOutputs?.get(record.tool_call_id);
    const outputKind = loadedOutput?.kind ?? tool.output?.kind ?? null;
    const outputContent = loadedOutput?.content ?? tool.output?.content ?? null;
    const truncated = loadedOutput?.truncated ?? tool.output?.truncated ?? false;

    if (outputContent !== null && outputKind !== null) {
      const lang = outputKind === "json" ? "json" : "text";
      const note = truncated ? " _(truncated preview)_" : "";
      lines.push(`**Result**${note}`, "", fencedBlock(outputContent, lang), "");
    }
  } else {
    const headingKind = record.kind === "compaction" ? "Compaction" : "Lifecycle";
    lines.push(`### ${headingKind}: ${record.label} [${record.status}] (${seq}${timing})`, "");
    if (record.summary !== null) {
      lines.push(record.summary, "");
    }
  }

  if (record.diagnostic !== null) {
    lines.push(`> **Diagnostic (\`${record.diagnostic.code}\`)**: ${record.diagnostic.message}`, "");
  }
}

function fencedBlock(content: string, language: string): string {
  const longestBacktickRun = findLongestBacktickRun(content);
  const fence = "`".repeat(Math.max(3, longestBacktickRun + 1));
  const body = content.endsWith("\n") ? content.slice(0, -1) : content;
  return `${fence}${language}\n${body}\n${fence}`;
}

function findLongestBacktickRun(content: string): number {
  let longest = 0;
  let current = 0;
  for (let index = 0; index < content.length; index += 1) {
    if (content[index] === "`") {
      current += 1;
      if (current > longest) {
        longest = current;
      }
    } else {
      current = 0;
    }
  }
  return longest;
}

function formatSequenceRange(start: WireInteger, end: WireInteger): string {
  return start === end ? `#${start.toString()}` : `#${start.toString()} -> #${end.toString()}`;
}

function formatDuration(ms: WireInteger): string {
  if (ms < 1000n) {
    return `${ms.toString()} ms`;
  }
  const seconds = Number(ms) / 1000;
  if (seconds < 60) {
    return `${seconds.toFixed(seconds < 10 ? 2 : 1)} s`;
  }
  const minutes = Math.floor(seconds / 60);
  const remaining = Math.round(seconds % 60);
  return `${minutes}m ${remaining}s`;
}
