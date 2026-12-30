import type { JsonObject, TrajectoryRecord } from "../trajectory-contract.js";
import { escapeHtml, formatBytes } from "../trajectory-format.js";

export type DiffOperation = "add" | "update" | "delete";
export type DiffLineKind = "add" | "del" | "ctx" | "hunk";

export interface DiffLine {
  readonly kind: DiffLineKind;
  readonly oldLine: number | null;
  readonly newLine: number | null;
  readonly text: string;
}

export interface DiffHunk {
  readonly header: string;
  readonly lines: readonly DiffLine[];
}

export interface DiffFile {
  readonly path: string;
  readonly op: DiffOperation;
  readonly additions: number;
  readonly deletions: number;
  readonly hunks: readonly DiffHunk[];
  readonly linesBefore?: number;
  readonly linesAfter?: number;
  readonly bytesBefore?: number;
  readonly bytesAfter?: number;
}

export interface DiffDocument {
  readonly source: "apply_patch" | "unified_diff" | "patch_envelope";
  readonly files: readonly DiffFile[];
  readonly totalAdditions: number;
  readonly totalDeletions: number;
}

const PATCH_BEGIN_RE = /^\*\*\*\s+Begin\s+(?:Workspace\s+)?Patch\s*$/m;

/**
 * Detects Merry `apply_patch` payloads, standard unified diffs, or `apply_patch`
 * JSON output envelopes (`changes[]`) inside a trajectory record.
 */
export function detectDiffPayload(record: TrajectoryRecord): DiffDocument | null {
  if (record.details.type === "tool") {
    const tool = record.details.tool;
    const envelopeDoc = tool.output !== null ? parsePatchEnvelopeJson(tool.output.content) : null;
    const patchCandidate = extractPatchTextFromTool(tool.arguments, tool.arguments_json);
    const applyPatchDoc = patchCandidate !== null ? parseApplyPatchText(patchCandidate) : null;

    // Prefer envelope when it contains line-level hunks (carries exact resolved line numbers).
    if (envelopeDoc !== null && hasAnyHunkLines(envelopeDoc)) {
      return envelopeDoc;
    }
    if (applyPatchDoc !== null) {
      return applyPatchDoc;
    }
    if (envelopeDoc !== null) {
      return envelopeDoc;
    }

    // Fall back to unified diff inside tool arguments or output.
    const unifiedCandidates = collectTextCandidatesFromTool(tool.arguments, tool.arguments_json, tool.output?.content ?? null);
    for (const candidate of unifiedCandidates) {
      const unified = parseUnifiedDiff(candidate);
      if (unified !== null) {
        return unified;
      }
    }
    return null;
  }

  if (record.details.type === "message") {
    const content = record.details.content;
    if (PATCH_BEGIN_RE.test(content)) {
      const parsed = parseApplyPatchText(content);
      if (parsed !== null) {
        return parsed;
      }
    }
    return parseUnifiedDiff(content);
  }

  return null;
}

/** Renders a parsed `DiffDocument` into structured, HTML-escaped diff cards. */
export function renderDiffDocument(doc: DiffDocument): string {
  const fileCountLabel = `${doc.files.length} ${doc.files.length === 1 ? "file" : "files"}`;
  const summaryHtml =
    `<div class="diff-summary">` +
    `<span>${escapeHtml(fileCountLabel)} changed</span>` +
    `<span class="diff-stats">` +
    `<span class="diff-stat-add">+${doc.totalAdditions}</span>` +
    `<span class="diff-stat-del">-${doc.totalDeletions}</span>` +
    `</span>` +
    `</div>`;

  const filesHtml = doc.files.map(renderDiffFile).join("");
  return `<div class="diff-view">${summaryHtml}${filesHtml}</div>`;
}

/**
 * Parses and renders a Merry `apply_patch` JSON result envelope (`changes[]`)
 * when present in a tool output payload; returns `null` otherwise.
 */
export function renderPatchEnvelope(outputContent: string): string | null {
  const doc = parsePatchEnvelopeJson(outputContent);
  if (doc === null) {
    return null;
  }
  return renderDiffDocument(doc);
}

function renderDiffFile(file: DiffFile): string {
  const badgeLabel = file.op === "add" ? "ADD" : file.op === "delete" ? "DELETE" : "UPDATE";
  const metaParts: string[] = [];
  if (file.linesBefore !== undefined && file.linesAfter !== undefined) {
    metaParts.push(`${file.linesBefore}→${file.linesAfter} lines`);
  }
  if (file.bytesBefore !== undefined && file.bytesAfter !== undefined) {
    metaParts.push(`${formatBytes(file.bytesBefore)}→${formatBytes(file.bytesAfter)}`);
  }
  const extraMeta = metaParts.length > 0
    ? `<span class="diff-meta">${escapeHtml(metaParts.join(" · "))}</span>`
    : "";

  const headerHtml =
    `<header class="diff-file-header">` +
    `<span class="diff-file-badge is-${file.op}">${badgeLabel}</span>` +
    `<span class="diff-file-path">${escapeHtml(file.path)}</span>` +
    extraMeta +
    `<span class="diff-stats">` +
    `<span class="diff-stat-add">+${file.additions}</span>` +
    `<span class="diff-stat-del">-${file.deletions}</span>` +
    `</span>` +
    `</header>`;

  const linesHtml = file.hunks.length > 0
    ? file.hunks.map(renderDiffHunk).join("")
    : renderEmptyFileLines(file);

  return `<section class="diff-file">${headerHtml}<div class="diff-lines">${linesHtml}</div></section>`;
}

function renderDiffHunk(hunk: DiffHunk): string {
  const rows: string[] = [];
  if (hunk.header.length > 0) {
    rows.push(
      `<div class="diff-line diff-hunk">` +
      `<span class="diff-gutter"></span>` +
      `<span class="diff-gutter"></span>` +
      `<span class="diff-text">${escapeHtml(hunk.header)}</span>` +
      `</div>`,
    );
  }
  for (const line of hunk.lines) {
    const rowClass = lineClassForKind(line.kind);
    const marker = line.kind === "add" ? "+" : line.kind === "del" ? "-" : line.kind === "ctx" ? " " : "";
    const oldGutter = line.oldLine === null ? "" : String(line.oldLine);
    const newGutter = line.newLine === null ? "" : String(line.newLine);
    rows.push(
      `<div class="diff-line ${rowClass}">` +
      `<span class="diff-gutter">${oldGutter}</span>` +
      `<span class="diff-gutter">${newGutter}</span>` +
      `<span class="diff-text">${marker}${escapeHtml(line.text)}</span>` +
      `</div>`,
    );
  }
  return rows.join("");
}

function renderEmptyFileLines(file: DiffFile): string {
  const detail = file.op === "delete"
    ? (file.linesBefore !== undefined ? `Deleted file (${file.linesBefore} lines)` : "Deleted file")
    : file.op === "add"
      ? (file.linesAfter !== undefined ? `Added file (${file.linesAfter} lines)` : "Added file")
      : "No line-level diff hunks recorded";
  return (
    `<div class="diff-line diff-ctx">` +
    `<span class="diff-gutter"></span>` +
    `<span class="diff-gutter"></span>` +
    `<span class="diff-text">${escapeHtml(detail)}</span>` +
    `</div>`
  );
}

function lineClassForKind(kind: DiffLineKind): string {
  if (kind === "add") return "diff-add";
  if (kind === "del") return "diff-del";
  if (kind === "hunk") return "diff-hunk";
  return "diff-ctx";
}

function hasAnyHunkLines(doc: DiffDocument): boolean {
  return doc.files.some((file) => file.hunks.some((hunk) => hunk.lines.length > 0));
}

function extractPatchTextFromTool(args: JsonObject, argsJson: string): string | null {
  const priorityKeys = ["patch", "input", "diff", "content"];
  for (const key of priorityKeys) {
    const value = args[key];
    if (typeof value === "string" && PATCH_BEGIN_RE.test(value)) {
      return value;
    }
  }
  for (const value of Object.values(args)) {
    if (typeof value === "string" && PATCH_BEGIN_RE.test(value)) {
      return value;
    }
  }
  if (argsJson.trim().length > 0) {
    if (PATCH_BEGIN_RE.test(argsJson)) {
      return argsJson;
    }
    try {
      const parsed: unknown = JSON.parse(argsJson);
      if (typeof parsed === "string" && PATCH_BEGIN_RE.test(parsed)) {
        return parsed;
      }
      if (isRecordObject(parsed)) {
        for (const value of Object.values(parsed)) {
          if (typeof value === "string" && PATCH_BEGIN_RE.test(value)) {
            return value;
          }
        }
      }
    } catch {
      // Non-JSON raw arguments handled above.
    }
  }
  return null;
}

function collectTextCandidatesFromTool(
  args: JsonObject,
  argsJson: string,
  outputContent: string | null,
): string[] {
  const candidates: string[] = [];
  for (const value of Object.values(args)) {
    if (typeof value === "string" && value.length > 0) {
      candidates.push(value);
    }
  }
  if (outputContent !== null && outputContent.length > 0) {
    candidates.push(outputContent);
  }
  if (argsJson.trim().length > 0) {
    try {
      const parsed: unknown = JSON.parse(argsJson);
      if (typeof parsed === "string") {
        candidates.push(parsed);
      } else if (isRecordObject(parsed)) {
        for (const value of Object.values(parsed)) {
          if (typeof value === "string" && value.length > 0) {
            candidates.push(value);
          }
        }
      }
    } catch {
      candidates.push(argsJson);
    }
  }
  return candidates;
}

/** Parses Merry `*** Begin Patch` / `*** Begin Workspace Patch` envelopes. */
function parseApplyPatchText(raw: string): DiffDocument | null {
  const normalized = raw.replace(/^\uFEFF/, "").replace(/\r\n?/g, "\n");
  const lines = normalized.split("\n");
  const beginIndex = lines.findIndex((line) =>
    /^\*\*\*\s+Begin\s+(?:Workspace\s+)?Patch\s*$/.test(line.trim()),
  );
  if (beginIndex === -1) {
    return null;
  }

  const files: DiffFile[] = [];
  let index = beginIndex + 1;

  while (index < lines.length) {
    const trimmed = (lines[index] ?? "").trim();
    if (trimmed.length === 0) {
      index += 1;
      continue;
    }
    if (/^\*\*\*\s+End\s+(?:Workspace\s+)?Patch\s*$/.test(trimmed)) {
      break;
    }
    const header = matchApplyPatchHeader(trimmed);
    if (header === null) {
      index += 1;
      continue;
    }

    index += 1;
    let filePath = header.path;
    const hunks: DiffHunk[] = [];
    let currentHunkHeader = "";
    let currentLines: DiffLine[] = [];
    let additions = 0;
    let deletions = 0;
    let oldCounter: number | null = null;
    let newCounter: number | null = null;
    let addLineCounter = 1;

    const flushHunk = (): void => {
      if (currentLines.length > 0 || currentHunkHeader.length > 0) {
        hunks.push({ header: currentHunkHeader, lines: currentLines });
        currentHunkHeader = "";
        currentLines = [];
      }
    };

    while (index < lines.length) {
      const line = lines[index] ?? "";
      const lineTrimmed = line.trim();
      if (
        /^\*\*\*\s+End\s+(?:Workspace\s+)?Patch\s*$/.test(lineTrimmed) ||
        matchApplyPatchHeader(lineTrimmed) !== null
      ) {
        break;
      }
      if (lineTrimmed.startsWith("*** Move to: ")) {
        const movedTo = lineTrimmed.slice("*** Move to: ".length).trim();
        if (movedTo.length > 0) {
          filePath = `${filePath} → ${movedTo}`;
        }
        index += 1;
        continue;
      }
      if (lineTrimmed === "*** End of File") {
        index += 1;
        continue;
      }

      if (header.op === "add") {
        if (line.startsWith("+")) {
          currentLines.push({
            kind: "add",
            oldLine: null,
            newLine: addLineCounter,
            text: line.slice(1),
          });
          addLineCounter += 1;
          additions += 1;
        } else if (line.length > 0) {
          currentLines.push({
            kind: "add",
            oldLine: null,
            newLine: addLineCounter,
            text: line,
          });
          addLineCounter += 1;
          additions += 1;
        }
        index += 1;
        continue;
      }

      if (header.op === "delete") {
        if (line.startsWith("-")) {
          currentLines.push({
            kind: "del",
            oldLine: deletions + 1,
            newLine: null,
            text: line.slice(1),
          });
          deletions += 1;
        }
        index += 1;
        continue;
      }

      // Update file hunk lines.
      if (line.startsWith("@@")) {
        flushHunk();
        currentHunkHeader = line;
        const range = parseUnifiedHunkRange(line);
        oldCounter = range?.oldStart ?? null;
        newCounter = range?.newStart ?? null;
        index += 1;
        continue;
      }

      if (line.startsWith("+")) {
        currentLines.push({
          kind: "add",
          oldLine: null,
          newLine: newCounter,
          text: line.slice(1),
        });
        if (newCounter !== null) newCounter += 1;
        additions += 1;
      } else if (line.startsWith("-")) {
        currentLines.push({
          kind: "del",
          oldLine: oldCounter,
          newLine: null,
          text: line.slice(1),
        });
        if (oldCounter !== null) oldCounter += 1;
        deletions += 1;
      } else if (line.startsWith(" ")) {
        currentLines.push({
          kind: "ctx",
          oldLine: oldCounter,
          newLine: newCounter,
          text: line.slice(1),
        });
        if (oldCounter !== null) oldCounter += 1;
        if (newCounter !== null) newCounter += 1;
      } else if (line.length === 0 && currentLines.length > 0) {
        currentLines.push({
          kind: "ctx",
          oldLine: oldCounter,
          newLine: newCounter,
          text: "",
        });
        if (oldCounter !== null) oldCounter += 1;
        if (newCounter !== null) newCounter += 1;
      }
      index += 1;
    }

    flushHunk();
    files.push({
      path: filePath,
      op: header.op,
      additions,
      deletions,
      hunks,
    });
  }

  if (files.length === 0) {
    return null;
  }
  return buildDiffDocument("apply_patch", files);
}

function matchApplyPatchHeader(line: string): { op: DiffOperation; path: string } | null {
  if (line.startsWith("*** Add File: ")) {
    const path = line.slice("*** Add File: ".length).trim();
    return path.length > 0 ? { op: "add", path } : null;
  }
  if (line.startsWith("*** Update File: ")) {
    const path = line.slice("*** Update File: ".length).trim();
    return path.length > 0 ? { op: "update", path } : null;
  }
  if (line.startsWith("*** Delete File: ")) {
    const path = line.slice("*** Delete File: ".length).trim();
    return path.length > 0 ? { op: "delete", path } : null;
  }
  return null;
}

/** Parses standard unified diffs (`diff --git` or `---`/`+++`/`@@`). */
function parseUnifiedDiff(raw: string): DiffDocument | null {
  const normalized = raw.replace(/\r\n?/g, "\n");
  if (!/^@@\s+-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s+@@/m.test(normalized)) {
    return null;
  }

  const lines = normalized.split("\n");
  const files: DiffFile[] = [];
  let index = 0;

  while (index < lines.length) {
    const line = lines[index] ?? "";
    const isGitHeader = line.startsWith("diff --git ");
    const isFilePair = line.startsWith("--- ") && (lines[index + 1] ?? "").startsWith("+++ ");
    if (!isGitHeader && !isFilePair) {
      index += 1;
      continue;
    }

    let oldPath = "";
    let newPath = "";
    let op: DiffOperation = "update";

    if (isGitHeader) {
      const gitMatch = /^diff --git a\/(.+?)\s+b\/(.+)$/.exec(line);
      if (gitMatch !== null) {
        oldPath = gitMatch[1] ?? "";
        newPath = gitMatch[2] ?? "";
      }
      index += 1;
      while (index < lines.length) {
        const meta = lines[index] ?? "";
        if (meta.startsWith("new file mode")) {
          op = "add";
          index += 1;
          continue;
        }
        if (meta.startsWith("deleted file mode")) {
          op = "delete";
          index += 1;
          continue;
        }
        if (
          meta.startsWith("index ") ||
          meta.startsWith("old mode") ||
          meta.startsWith("new mode") ||
          meta.startsWith("similarity index") ||
          meta.startsWith("rename from") ||
          meta.startsWith("rename to")
        ) {
          index += 1;
          continue;
        }
        break;
      }
    }

    if ((lines[index] ?? "").startsWith("--- ") && (lines[index + 1] ?? "").startsWith("+++ ")) {
      const rawOld = stripDiffTimestamp((lines[index] ?? "").slice(4).trim());
      const rawNew = stripDiffTimestamp((lines[index + 1] ?? "").slice(4).trim());
      if (rawOld === "/dev/null") {
        op = "add";
      } else {
        oldPath = stripGitPrefix(rawOld, "a/");
      }
      if (rawNew === "/dev/null") {
        op = "delete";
      } else {
        newPath = stripGitPrefix(rawNew, "b/");
      }
      index += 2;
    }

    const hunks: DiffHunk[] = [];
    let additions = 0;
    let deletions = 0;

    while (index < lines.length) {
      const hunkLine = lines[index] ?? "";
      if (
        hunkLine.startsWith("diff --git ") ||
        (hunkLine.startsWith("--- ") && (lines[index + 1] ?? "").startsWith("+++ "))
      ) {
        break;
      }
      const range = parseUnifiedHunkRange(hunkLine);
      if (range === null) {
        index += 1;
        continue;
      }
      const hunkHeader = hunkLine;
      const hunkLines: DiffLine[] = [];
      let oldCursor = range.oldStart;
      let newCursor = range.newStart;
      index += 1;

      while (index < lines.length) {
        const entry = lines[index] ?? "";
        if (
          entry.startsWith("diff --git ") ||
          entry.startsWith("@@ ") ||
          (entry.startsWith("--- ") && (lines[index + 1] ?? "").startsWith("+++ "))
        ) {
          break;
        }
        if (entry.startsWith("\\ No newline at end of file")) {
          index += 1;
          continue;
        }
        if (entry.startsWith("+")) {
          hunkLines.push({
            kind: "add",
            oldLine: null,
            newLine: newCursor,
            text: entry.slice(1),
          });
          newCursor += 1;
          additions += 1;
        } else if (entry.startsWith("-")) {
          hunkLines.push({
            kind: "del",
            oldLine: oldCursor,
            newLine: null,
            text: entry.slice(1),
          });
          oldCursor += 1;
          deletions += 1;
        } else if (entry.startsWith(" ")) {
          hunkLines.push({
            kind: "ctx",
            oldLine: oldCursor,
            newLine: newCursor,
            text: entry.slice(1),
          });
          oldCursor += 1;
          newCursor += 1;
        } else {
          break;
        }
        index += 1;
      }
      hunks.push({ header: hunkHeader, lines: hunkLines });
    }

    const displayPath = op === "delete" ? (oldPath || newPath) : (newPath || oldPath);
    if (displayPath.length > 0 && hunks.length > 0) {
      files.push({ path: displayPath, op, additions, deletions, hunks });
    }
  }

  if (files.length === 0) {
    return null;
  }
  return buildDiffDocument("unified_diff", files);
}

/** Parses Merry's `WorkspacePatchSuccess` JSON output envelope (`changes[]`). */
function parsePatchEnvelopeJson(raw: string): DiffDocument | null {
  const trimmed = raw.trim();
  if (!trimmed.startsWith("{")) {
    return null;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!isRecordObject(parsed) || !Array.isArray(parsed.changes) || parsed.changes.length === 0) {
    return null;
  }

  const files: DiffFile[] = [];
  for (const item of parsed.changes) {
    if (!isRecordObject(item) || typeof item.path !== "string" || typeof item.op !== "string") {
      return null;
    }
    const op: DiffOperation = item.op === "add"
      ? "add"
      : item.op === "delete"
        ? "delete"
        : "update";
    const linesBefore = readOptionalNumber(item.lines_before);
    const linesAfter = readOptionalNumber(item.lines_after);
    const bytesBefore = readOptionalNumber(item.bytes_before);
    const bytesAfter = readOptionalNumber(item.bytes_after);

    const parsedLines = parseEnvelopeLines(item.lines);
    const hunks = groupEnvelopeLinesIntoHunks(parsedLines);

    let additions = 0;
    let deletions = 0;
    if (parsedLines.length > 0) {
      for (const line of parsedLines) {
        if (line.kind === "add") additions += 1;
        if (line.kind === "del") deletions += 1;
      }
    } else if (op === "add" && linesAfter !== undefined) {
      additions = linesAfter;
    } else if (op === "delete" && linesBefore !== undefined) {
      deletions = linesBefore;
    }

    const file: DiffFile = {
      path: item.path,
      op,
      additions,
      deletions,
      hunks,
      ...(linesBefore !== undefined ? { linesBefore } : {}),
      ...(linesAfter !== undefined ? { linesAfter } : {}),
      ...(bytesBefore !== undefined ? { bytesBefore } : {}),
      ...(bytesAfter !== undefined ? { bytesAfter } : {}),
    };
    files.push(file);
  }

  return files.length > 0 ? buildDiffDocument("patch_envelope", files) : null;
}

function parseEnvelopeLines(rawLines: unknown): DiffLine[] {
  if (!Array.isArray(rawLines)) {
    return [];
  }
  const result: DiffLine[] = [];
  for (const entry of rawLines) {
    if (!isRecordObject(entry) || typeof entry.kind !== "string" || typeof entry.text !== "string") {
      continue;
    }
    const kind: DiffLineKind | null = entry.kind === "add"
      ? "add"
      : entry.kind === "remove" || entry.kind === "del"
        ? "del"
        : entry.kind === "context" || entry.kind === "ctx"
          ? "ctx"
          : null;
    if (kind === null) {
      continue;
    }
    result.push({
      kind,
      oldLine: readOptionalNumber(entry.old_line) ?? null,
      newLine: readOptionalNumber(entry.new_line) ?? null,
      text: entry.text,
    });
  }
  return result;
}

function groupEnvelopeLinesIntoHunks(lines: readonly DiffLine[]): DiffHunk[] {
  if (lines.length === 0) {
    return [];
  }
  const groups: DiffLine[][] = [];
  let current: DiffLine[] = [];
  let prevOld: number | null = null;
  let prevNew: number | null = null;

  for (const line of lines) {
    const oldJump = prevOld !== null && line.oldLine !== null && line.oldLine > prevOld + 1;
    const newJump = prevNew !== null && line.newLine !== null && line.newLine > prevNew + 1;
    if (current.length > 0 && (oldJump || newJump)) {
      groups.push(current);
      current = [];
    }
    current.push(line);
    if (line.oldLine !== null) prevOld = line.oldLine;
    if (line.newLine !== null) prevNew = line.newLine;
  }
  if (current.length > 0) {
    groups.push(current);
  }

  return groups.map((group) => {
    const firstOld = group.find((l) => l.oldLine !== null)?.oldLine;
    const firstNew = group.find((l) => l.newLine !== null)?.newLine;
    const oldCount = group.filter((l) => l.kind === "ctx" || l.kind === "del").length;
    const newCount = group.filter((l) => l.kind === "ctx" || l.kind === "add").length;
    const header = firstOld !== undefined || firstNew !== undefined
      ? `@@ -${firstOld ?? 0},${oldCount} +${firstNew ?? 0},${newCount} @@`
      : "@@";
    return { header, lines: group };
  });
}

function parseUnifiedHunkRange(line: string): { oldStart: number; newStart: number } | null {
  const match = /^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@/.exec(line);
  if (match === null) {
    return null;
  }
  return {
    oldStart: Number.parseInt(match[1] ?? "1", 10),
    newStart: Number.parseInt(match[2] ?? "1", 10),
  };
}

function stripDiffTimestamp(rawPath: string): string {
  const tabIndex = rawPath.indexOf("\t");
  return tabIndex === -1 ? rawPath : rawPath.slice(0, tabIndex).trim();
}

function stripGitPrefix(path: string, prefix: "a/" | "b/"): string {
  return path.startsWith(prefix) ? path.slice(prefix.length) : path;
}

function buildDiffDocument(
  source: DiffDocument["source"],
  files: readonly DiffFile[],
): DiffDocument {
  let totalAdditions = 0;
  let totalDeletions = 0;
  for (const file of files) {
    totalAdditions += file.additions;
    totalDeletions += file.deletions;
  }
  return { source, files, totalAdditions, totalDeletions };
}

function readOptionalNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function isRecordObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
