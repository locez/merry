import { escapeHtml, highlightPlainText } from "../trajectory-format.js";

const MAX_NESTING_DEPTH = 8;

type TableAlignment = "left" | "center" | "right" | null;

/**
 * Renders untrusted Markdown text into sanitized HTML wrapped in `.md-prose`.
 * All raw text is HTML-escaped before markup insertion; only validated
 * `http://`, `https://`, and `#anchor` links are emitted.
 */
export function renderMarkdown(content: string, query = ""): string {
  const normalized = content.replace(/\r\n?/g, "\n");
  if (normalized.trim().length === 0) {
    return '<div class="md-prose"></div>';
  }
  const body = renderBlocks(normalized.split("\n"), query.trim(), 0);
  return `<div class="md-prose">${body}</div>`;
}

function renderBlocks(lines: readonly string[], query: string, depth: number): string {
  const parts: string[] = [];
  let index = 0;

  while (index < lines.length) {
    const line = lines[index] ?? "";

    if (line.trim().length === 0) {
      index += 1;
      continue;
    }

    const fence = matchFenceOpen(line);
    if (fence !== null) {
      const codeLines: string[] = [];
      index += 1;
      while (index < lines.length) {
        const candidate = lines[index] ?? "";
        if (isFenceClose(candidate, fence.marker, fence.length)) {
          index += 1;
          break;
        }
        codeLines.push(candidate);
        index += 1;
      }
      parts.push(renderCodeBlock(fence.lang, codeLines.join("\n"), query));
      continue;
    }

    const heading = matchHeading(line);
    if (heading !== null) {
      parts.push(
        `<h${heading.level}>${renderInline(heading.text, query)}</h${heading.level}>`,
      );
      index += 1;
      continue;
    }

    if (isHorizontalRule(line)) {
      parts.push("<hr>");
      index += 1;
      continue;
    }

    if (/^\s{0,3}>/.test(line)) {
      const quoteLines: string[] = [];
      while (index < lines.length && /^\s{0,3}>/.test(lines[index] ?? "")) {
        const rawQuoteLine = lines[index] ?? "";
        quoteLines.push(rawQuoteLine.replace(/^\s{0,3}>\s?/, ""));
        index += 1;
      }
      const inner = depth < MAX_NESTING_DEPTH
        ? renderBlocks(quoteLines, query, depth + 1)
        : `<p>${renderInline(quoteLines.join("\n"), query)}</p>`;
      parts.push(`<blockquote>${inner}</blockquote>`);
      continue;
    }

    const tableEnd = tryRenderTable(lines, index, query);
    if (tableEnd !== null) {
      parts.push(tableEnd.html);
      index = tableEnd.nextIndex;
      continue;
    }

    if (matchListItem(line) !== null) {
      const listResult = renderList(lines, index, query, depth);
      parts.push(listResult.html);
      index = listResult.nextIndex;
      continue;
    }

    const paraLines: string[] = [];
    while (index < lines.length) {
      const candidate = lines[index] ?? "";
      if (candidate.trim().length === 0) {
        break;
      }
      if (
        paraLines.length > 0 &&
        (matchFenceOpen(candidate) !== null ||
          matchHeading(candidate) !== null ||
          isHorizontalRule(candidate) ||
          /^\s{0,3}>/.test(candidate) ||
          matchListItem(candidate) !== null ||
          isTableStart(lines, index))
      ) {
        break;
      }
      paraLines.push(candidate);
      index += 1;
    }
    parts.push(`<p>${renderParagraphLines(paraLines, query)}</p>`);
  }

  return parts.join("");
}

function renderParagraphLines(lines: readonly string[], query: string): string {
  const rendered: string[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i] ?? "";
    const isLast = i === lines.length - 1;
    const hardBreak = !isLast && (/(?: {2}|\\)$/.test(raw));
    const cleaned = hardBreak ? raw.replace(/(?: {2}|\\)$/, "") : raw.trimEnd();
    rendered.push(renderInline(cleaned, query));
    if (!isLast) {
      rendered.push(hardBreak ? "<br>" : "\n");
    }
  }
  return rendered.join("");
}

function renderCodeBlock(lang: string, code: string, query: string): string {
  const displayLang = lang.length > 0 ? lang : "text";
  const escapedLang = escapeHtml(displayLang);
  const codeHtml = highlightPlainText(code, query);
  return `<div class="md-code-block"><div class="md-code-header"><span class="md-code-lang">${escapedLang}</span><button type="button" class="copy-btn" data-action="copy-code" data-copy-source="code" aria-label="Copy code">Copy</button></div><pre><code>${codeHtml}</code></pre></div>`;
}

function matchFenceOpen(line: string): { marker: "`" | "~"; length: number; lang: string } | null {
  const match = /^\s{0,3}(`{3,}|~{3,})(.*)$/.exec(line);
  if (match === null) {
    return null;
  }
  const fence = match[1] ?? "";
  const info = (match[2] ?? "").trim();
  const marker = fence[0] === "~" ? "~" : "`";
  if (marker === "`" && info.includes("`")) {
    return null;
  }
  const lang = info.split(/\s+/)[0] ?? "";
  return { marker, length: fence.length, lang };
}

function isFenceClose(line: string, marker: "`" | "~", minLength: number): boolean {
  const trimmed = line.trim();
  if (trimmed.length < minLength) {
    return false;
  }
  for (let i = 0; i < trimmed.length; i += 1) {
    if (trimmed[i] !== marker) {
      return false;
    }
  }
  return true;
}

function matchHeading(line: string): { level: number; text: string } | null {
  const match = /^\s{0,3}(#{1,6})(?:\s+(.*?))?\s*$/.exec(line);
  if (match === null) {
    return null;
  }
  const hashes = match[1] ?? "#";
  const rawText = (match[2] ?? "").replace(/\s+#+\s*$/, "").trim();
  return { level: hashes.length, text: rawText };
}

function isHorizontalRule(line: string): boolean {
  return /^\s{0,3}(?:(\*\s*){3,}|(-\s*){3,}|(_\s*){3,})$/.test(line);
}

interface ListItemMatch {
  readonly indent: number;
  readonly ordered: boolean;
  readonly startNumber: number;
  readonly text: string;
}

function matchListItem(line: string): ListItemMatch | null {
  const unordered = /^(\s*)[-*+]\s+(.*)$/.exec(line);
  if (unordered !== null) {
    return {
      indent: (unordered[1] ?? "").length,
      ordered: false,
      startNumber: 1,
      text: unordered[2] ?? "",
    };
  }
  const ordered = /^(\s*)(\d{1,9})[.)]\s+(.*)$/.exec(line);
  if (ordered !== null) {
    return {
      indent: (ordered[1] ?? "").length,
      ordered: true,
      startNumber: Number.parseInt(ordered[2] ?? "1", 10),
      text: ordered[3] ?? "",
    };
  }
  return null;
}

function renderList(
  lines: readonly string[],
  startIndex: number,
  query: string,
  depth: number,
): { html: string; nextIndex: number } {
  const first = matchListItem(lines[startIndex] ?? "");
  if (first === null) {
    return { html: "", nextIndex: startIndex + 1 };
  }
  const baseIndent = first.indent;
  const ordered = first.ordered;
  const tag = ordered ? "ol" : "ul";
  const startAttr = ordered && first.startNumber !== 1 ? ` start="${first.startNumber}"` : "";
  const items: string[] = [];
  let index = startIndex;

  while (index < lines.length) {
    const current = matchListItem(lines[index] ?? "");
    if (current === null || current.indent !== baseIndent || current.ordered !== ordered) {
      break;
    }

    const bodyLines: string[] = [current.text];
    index += 1;

    while (index < lines.length) {
      const nextLine = lines[index] ?? "";
      if (nextLine.trim().length === 0) {
        const lookahead = lines[index + 1];
        if (lookahead !== undefined && leadingSpaces(lookahead) > baseIndent) {
          bodyLines.push("");
          index += 1;
          continue;
        }
        break;
      }
      const nextItem = matchListItem(nextLine);
      if (nextItem !== null && nextItem.indent <= baseIndent) {
        break;
      }
      if (leadingSpaces(nextLine) > baseIndent) {
        const stripCount = Math.min(leadingSpaces(nextLine), baseIndent + 2);
        bodyLines.push(nextLine.slice(stripCount));
        index += 1;
        continue;
      }
      break;
    }

    const firstLine = bodyLines[0] ?? "";
    const restLines = bodyLines.slice(1);
    const taskMatch = !ordered ? /^\[([ xX])\]\s+(.*)$/.exec(firstLine) : null;
    const nestedHtml = restLines.some((entry) => entry.trim().length > 0)
      ? (depth < MAX_NESTING_DEPTH
        ? renderBlocks(restLines, query, depth + 1)
        : `<p>${renderInline(restLines.join("\n"), query)}</p>`)
      : "";

    if (taskMatch !== null) {
      const checked = (taskMatch[1] ?? "").toLowerCase() === "x";
      const labelHtml = renderInline(taskMatch[2] ?? "", query);
      const checkedAttr = checked ? " checked" : "";
      const aria = checked ? "Completed task" : "Incomplete task";
      items.push(
        `<li class="md-task-item"><input type="checkbox" disabled${checkedAttr} aria-label="${aria}"><span>${labelHtml}</span>${nestedHtml}</li>`,
      );
    } else {
      items.push(`<li>${renderInline(firstLine, query)}${nestedHtml}</li>`);
    }
  }

  return {
    html: `<${tag}${startAttr}>${items.join("")}</${tag}>`,
    nextIndex: index,
  };
}

function leadingSpaces(line: string): number {
  let count = 0;
  while (count < line.length && line[count] === " ") {
    count += 1;
  }
  return count;
}

function isTableStart(lines: readonly string[], index: number): boolean {
  const header = lines[index];
  const divider = lines[index + 1];
  if (header === undefined || divider === undefined) {
    return false;
  }
  if (!header.includes("|")) {
    return false;
  }
  return parseTableAlignments(divider) !== null;
}

function tryRenderTable(
  lines: readonly string[],
  startIndex: number,
  query: string,
): { html: string; nextIndex: number } | null {
  if (!isTableStart(lines, startIndex)) {
    return null;
  }
  const headerCells = splitTableRow(lines[startIndex] ?? "");
  const alignments = parseTableAlignments(lines[startIndex + 1] ?? "");
  if (alignments === null || headerCells.length === 0 || alignments.length !== headerCells.length) {
    return null;
  }

  const headHtml = headerCells
    .map((cell, idx) => `<th${alignAttr(alignments[idx] ?? null)}>${renderInline(cell, query)}</th>`)
    .join("");

  const bodyRows: string[] = [];
  let index = startIndex + 2;
  while (index < lines.length) {
    const rowLine = lines[index] ?? "";
    if (rowLine.trim().length === 0 || !rowLine.includes("|")) {
      break;
    }
    const rawCells = splitTableRow(rowLine);
    const cellsHtml = headerCells.map((_, idx) => {
      const value = rawCells[idx] ?? "";
      return `<td${alignAttr(alignments[idx] ?? null)}>${renderInline(value, query)}</td>`;
    }).join("");
    bodyRows.push(`<tr>${cellsHtml}</tr>`);
    index += 1;
  }

  const tbodyHtml = bodyRows.length > 0 ? `<tbody>${bodyRows.join("")}</tbody>` : "";
  return {
    html: `<div class="md-table-wrap"><table><thead><tr>${headHtml}</tr></thead>${tbodyHtml}</table></div>`,
    nextIndex: index,
  };
}

function alignAttr(alignment: TableAlignment): string {
  return alignment === null ? "" : ` style="text-align:${alignment}"`;
}

function parseTableAlignments(line: string): TableAlignment[] | null {
  const cells = splitTableRow(line);
  if (cells.length === 0) {
    return null;
  }
  const alignments: TableAlignment[] = [];
  for (const cell of cells) {
    const trimmed = cell.trim();
    if (!/^:?-{3,}:?$/.test(trimmed)) {
      return null;
    }
    const left = trimmed.startsWith(":");
    const right = trimmed.endsWith(":");
    if (left && right) {
      alignments.push("center");
    } else if (right) {
      alignments.push("right");
    } else if (left) {
      alignments.push("left");
    } else {
      alignments.push(null);
    }
  }
  return alignments;
}

function splitTableRow(line: string): string[] {
  let trimmed = line.trim();
  if (trimmed.startsWith("|")) {
    trimmed = trimmed.slice(1);
  }
  if (trimmed.endsWith("|") && !trimmed.endsWith("\\|")) {
    trimmed = trimmed.slice(0, -1);
  }
  const cells: string[] = [];
  let current = "";
  let inCode = false;
  for (let i = 0; i < trimmed.length; i += 1) {
    const ch = trimmed[i] ?? "";
    if (ch === "\\" && i + 1 < trimmed.length && trimmed[i + 1] === "|") {
      current += "|";
      i += 1;
      continue;
    }
    if (ch === "`") {
      inCode = !inCode;
      current += ch;
      continue;
    }
    if (ch === "|" && !inCode) {
      cells.push(current.trim());
      current = "";
      continue;
    }
    current += ch;
  }
  cells.push(current.trim());
  return cells;
}

function renderInline(text: string, query: string, insideLink = false): string {
  let output = "";
  let plainBuffer = "";
  let index = 0;

  const flushPlain = (): void => {
    if (plainBuffer.length > 0) {
      output += highlightPlainText(plainBuffer, query);
      plainBuffer = "";
    }
  };

  while (index < text.length) {
    const ch = text[index] ?? "";

    // Backslash escape for ASCII punctuation.
    if (ch === "\\" && index + 1 < text.length) {
      const next = text[index + 1] ?? "";
      if (/[\\`*_{}[\]()#+\-.!|~>]/.test(next)) {
        plainBuffer += next;
        index += 2;
        continue;
      }
    }

    // Inline code span (`code` or ``code``).
    if (ch === "`") {
      let tickLen = 0;
      while (index + tickLen < text.length && text[index + tickLen] === "`") {
        tickLen += 1;
      }
      const closer = findClosingTicks(text, index + tickLen, tickLen);
      if (closer !== -1) {
        flushPlain();
        let codeText = text.slice(index + tickLen, closer);
        if (
          codeText.length >= 2 &&
          codeText.startsWith(" ") &&
          codeText.endsWith(" ") &&
          codeText.trim().length > 0
        ) {
          codeText = codeText.slice(1, -1);
        }
        output += `<code>${highlightPlainText(codeText, query)}</code>`;
        index = closer + tickLen;
        continue;
      }
      plainBuffer += text.slice(index, index + tickLen);
      index += tickLen;
      continue;
    }

    // Image syntax ![alt](url) — render safely as plain alt text (no remote img/XSS).
    if (ch === "!" && text[index + 1] === "[") {
      const parsed = parseBracketLink(text, index + 1);
      if (parsed !== null) {
        flushPlain();
        const alt = parsed.label.trim();
        output += highlightPlainText(alt.length > 0 ? `[image: ${alt}]` : "[image]", query);
        index = parsed.nextIndex;
        continue;
      }
    }

    // Markdown link [label](url).
    if (ch === "[") {
      const parsed = parseBracketLink(text, index);
      if (parsed !== null) {
        flushPlain();
        const labelHtml = renderInline(parsed.label, query, true);
        const safeUrl = insideLink ? null : sanitizeMarkdownUrl(parsed.url);
        if (safeUrl === null) {
          output += labelHtml;
        } else if (safeUrl.startsWith("#")) {
          output += `<a href="${escapeHtml(safeUrl)}">${labelHtml}</a>`;
        } else {
          output += `<a href="${escapeHtml(safeUrl)}" target="_blank" rel="noopener noreferrer">${labelHtml}</a>`;
        }
        index = parsed.nextIndex;
        continue;
      }
    }

    // Strikethrough ~~text~~.
    if (ch === "~" && text[index + 1] === "~") {
      const closeIndex = text.indexOf("~~", index + 2);
      if (closeIndex !== -1 && closeIndex > index + 2) {
        flushPlain();
        output += `<del>${renderInline(text.slice(index + 2, closeIndex), query, insideLink)}</del>`;
        index = closeIndex + 2;
        continue;
      }
    }

    // Bold + italic ***text***.
    if (ch === "*" && text[index + 1] === "*" && text[index + 2] === "*") {
      const closeIndex = text.indexOf("***", index + 3);
      if (closeIndex !== -1 && closeIndex > index + 3) {
        flushPlain();
        output += `<strong><em>${renderInline(text.slice(index + 3, closeIndex), query, insideLink)}</em></strong>`;
        index = closeIndex + 3;
        continue;
      }
    }

    // Bold **text** or word-bounded __text__.
    if (
      (ch === "*" && text[index + 1] === "*") ||
      (ch === "_" && text[index + 1] === "_" && !isWordChar(text[index - 1]))
    ) {
      const delimiter = ch === "*" ? "**" : "__";
      const closeIndex = findClosingDelimiter(text, index + 2, delimiter, ch === "_");
      if (closeIndex !== -1) {
        flushPlain();
        output += `<strong>${renderInline(text.slice(index + 2, closeIndex), query, insideLink)}</strong>`;
        index = closeIndex + 2;
        continue;
      }
    }

    // Italic *text* or word-bounded _text_.
    if (
      (ch === "*" && text[index + 1] !== "*" && text[index + 1] !== " ") ||
      (ch === "_" && text[index + 1] !== "_" && text[index + 1] !== " " && !isWordChar(text[index - 1]))
    ) {
      const closeIndex = findClosingDelimiter(text, index + 1, ch, ch === "_");
      if (closeIndex !== -1) {
        flushPlain();
        output += `<em>${renderInline(text.slice(index + 1, closeIndex), query, insideLink)}</em>`;
        index = closeIndex + 1;
        continue;
      }
    }

    plainBuffer += ch;
    index += 1;
  }

  flushPlain();
  return output;
}

function findClosingTicks(text: string, start: number, tickLen: number): number {
  let index = start;
  while (index < text.length) {
    if (text[index] === "`") {
      let run = 0;
      while (index + run < text.length && text[index + run] === "`") {
        run += 1;
      }
      if (run === tickLen) {
        return index;
      }
      index += run;
      continue;
    }
    index += 1;
  }
  return -1;
}

function findClosingDelimiter(
  text: string,
  start: number,
  delimiter: string,
  requireWordBoundary: boolean,
): number {
  let index = start;
  while (index < text.length) {
    const candidate = text.indexOf(delimiter, index);
    if (candidate === -1) {
      return -1;
    }
    if (candidate === start) {
      index = candidate + 1;
      continue;
    }
    const prev = text[candidate - 1] ?? "";
    const after = text[candidate + delimiter.length];
    if (prev !== " " && prev !== "\\" && (!requireWordBoundary || !isWordChar(after))) {
      return candidate;
    }
    index = candidate + 1;
  }
  return -1;
}

function isWordChar(ch: string | undefined): boolean {
  return ch !== undefined && /[A-Za-z0-9]/.test(ch);
}

function parseBracketLink(
  text: string,
  openBracket: number,
): { label: string; url: string; nextIndex: number } | null {
  let depth = 0;
  let closeBracket = -1;
  for (let i = openBracket; i < text.length; i += 1) {
    const ch = text[i] ?? "";
    if (ch === "\\") {
      i += 1;
      continue;
    }
    if (ch === "[") {
      depth += 1;
    } else if (ch === "]") {
      depth -= 1;
      if (depth === 0) {
        closeBracket = i;
        break;
      }
    }
  }
  if (closeBracket === -1 || text[closeBracket + 1] !== "(") {
    return null;
  }
  let parenDepth = 0;
  let closeParen = -1;
  for (let i = closeBracket + 1; i < text.length; i += 1) {
    const ch = text[i] ?? "";
    if (ch === "\\") {
      i += 1;
      continue;
    }
    if (ch === "(") {
      parenDepth += 1;
    } else if (ch === ")") {
      parenDepth -= 1;
      if (parenDepth === 0) {
        closeParen = i;
        break;
      }
    }
  }
  if (closeParen === -1) {
    return null;
  }
  const label = text.slice(openBracket + 1, closeBracket);
  let rawDest = text.slice(closeBracket + 2, closeParen).trim();
  // Strip optional Markdown link title after whitespace: (https://example.com "title")
  const titleSplit = /^(\S+)\s+["'(]/.exec(rawDest);
  if (titleSplit !== null && titleSplit[1] !== undefined) {
    rawDest = titleSplit[1];
  }
  if (rawDest.startsWith("<") && rawDest.endsWith(">")) {
    rawDest = rawDest.slice(1, -1).trim();
  }
  return { label, url: rawDest, nextIndex: closeParen + 1 };
}

/**
 * Validates Markdown link destinations. Allows only `http://`, `https://`,
 * and safe relative `#anchor` links.
 */
function sanitizeMarkdownUrl(rawUrl: string): string | null {
  const trimmed = rawUrl.trim();
  if (trimmed.length === 0 || /[\u0000-\u001f\u007f\s<>"]/.test(trimmed)) {
    return null;
  }
  if (trimmed.startsWith("#")) {
    return /^#[A-Za-z0-9._~:/?@!$&'()*+,;=%-]*$/.test(trimmed) ? trimmed : null;
  }
  if (!/^https?:\/\//i.test(trimmed)) {
    return null;
  }
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return null;
    }
    return parsed.href;
  } catch {
    return null;
  }
}
