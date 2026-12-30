/** Escapes untrusted text before inserting it into HTML. */
export function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function decodeBasicHtmlEntities(value: string): string {
  return value
    .replaceAll("&#39;", "'")
    .replaceAll("&#x27;", "'")
    .replaceAll("&quot;", '"')
    .replaceAll("&gt;", ">")
    .replaceAll("&lt;", "<")
    .replaceAll("&amp;", "&");
}

/**
 * Escapes raw untrusted text and wraps case-insensitive search hits in
 * `<mark class="search-hit">`.
 */
export function highlightPlainText(raw: string, query: string): string {
  const trimmed = query.trim();
  if (trimmed.length === 0 || raw.length === 0) {
    return escapeHtml(raw);
  }
  const matcher = new RegExp(escapeRegExp(trimmed), "gi");
  let output = "";
  let lastIndex = 0;
  let match: RegExpExecArray | null = matcher.exec(raw);
  while (match !== null) {
    const matched = match[0];
    if (matched.length === 0) {
      break;
    }
    output += escapeHtml(raw.slice(lastIndex, match.index));
    output += `<mark class="search-hit">${escapeHtml(matched)}</mark>`;
    lastIndex = match.index + matched.length;
    match = matcher.exec(raw);
  }
  return output + escapeHtml(raw.slice(lastIndex));
}

/**
 * Highlights case-insensitive matches inside already-escaped HTML text nodes
 * without corrupting HTML tags, attributes, or entity references.
 */
export function highlightMatches(escapedHtmlText: string, query: string): string {
  const trimmed = query.trim();
  if (trimmed.length === 0 || escapedHtmlText.length === 0) {
    return escapedHtmlText;
  }
  const tagPattern = /<[^>]*>/g;
  let output = "";
  let lastIndex = 0;
  let insideMark = 0;
  let match: RegExpExecArray | null = tagPattern.exec(escapedHtmlText);
  while (match !== null) {
    const textChunk = escapedHtmlText.slice(lastIndex, match.index);
    if (textChunk.length > 0) {
      output += insideMark > 0
        ? textChunk
        : highlightPlainText(decodeBasicHtmlEntities(textChunk), trimmed);
    }
    const tag = match[0];
    if (/^<mark(?:\s|>)/i.test(tag)) {
      insideMark += 1;
    } else if (/^<\/mark\s*>/i.test(tag)) {
      insideMark = Math.max(insideMark - 1, 0);
    }
    output += tag;
    lastIndex = tagPattern.lastIndex;
    match = tagPattern.exec(escapedHtmlText);
  }
  const tail = escapedHtmlText.slice(lastIndex);
  if (tail.length > 0) {
    output += insideMark > 0
      ? tail
      : highlightPlainText(decodeBasicHtmlEntities(tail), trimmed);
  }
  return output;
}

/** Formats a byte count into a compact binary-unit string (B, KiB, MiB, GiB, TiB). */
export function formatBytes(bytes: number | bigint): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"] as const;
  if (typeof bytes === "bigint") {
    if (bytes <= 0n) {
      return "0 B";
    }
    let unitIndex = 0;
    let whole = bytes;
    let remainder = 0n;
    while (whole >= 1024n && unitIndex < units.length - 1) {
      remainder = whole % 1024n;
      whole /= 1024n;
      unitIndex += 1;
    }
    const unit = units[unitIndex] ?? "B";
    if (unitIndex === 0) {
      return `${whole.toString()} ${unit}`;
    }
    const tenths = (remainder * 10n + 512n) / 1024n;
    if (tenths >= 10n) {
      return `${(whole + 1n).toString()} ${unit}`;
    }
    return tenths === 0n
      ? `${whole.toString()} ${unit}`
      : `${whole.toString()}.${tenths.toString()} ${unit}`;
  }

  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  if (bytes < 1024) {
    return `${Math.round(bytes)} B`;
  }
  let value = bytes;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  const unit = units[unitIndex] ?? "B";
  const formatted = value.toFixed(1).replace(/\.0$/, "");
  return `${formatted} ${unit}`;
}

/** Formats a millisecond duration into a compact human-readable label. */
export function formatDurationMs(ms: number | bigint): string {
  const numeric = typeof ms === "bigint"
    ? (ms <= 0n ? 0 : Number(ms))
    : (!Number.isFinite(ms) || ms <= 0 ? 0 : ms);

  if (!Number.isFinite(numeric) || numeric <= 0) {
    return "0ms";
  }
  if (numeric < 1000) {
    return `${Math.round(numeric)}ms`;
  }
  if (numeric < 10_000) {
    const seconds = (numeric / 1000).toFixed(2).replace(/\.?0+$/, "");
    return `${seconds}s`;
  }
  if (numeric < 60_000) {
    const seconds = (numeric / 1000).toFixed(1).replace(/\.0$/, "");
    return `${seconds}s`;
  }
  const totalSeconds = Math.floor(numeric / 1000);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  if (hours === 0) {
    return seconds === 0 ? `${minutes}m` : `${minutes}m ${seconds}s`;
  }
  if (minutes === 0) {
    return seconds === 0 ? `${hours}h` : `${hours}h ${seconds}s`;
  }
  return `${hours}h ${minutes}m`;
}

/** Formats a Unix epoch timestamp in milliseconds as a deterministic UTC string. */
export function formatTimestamp(ms: number | bigint): string {
  const numeric = typeof ms === "bigint" ? Number(ms) : ms;
  if (!Number.isFinite(numeric)) {
    return "";
  }
  const date = new Date(numeric);
  const time = date.getTime();
  if (Number.isNaN(time)) {
    return "";
  }
  const year = String(date.getUTCFullYear()).padStart(4, "0");
  const month = String(date.getUTCMonth() + 1).padStart(2, "0");
  const day = String(date.getUTCDate()).padStart(2, "0");
  const hours = String(date.getUTCHours()).padStart(2, "0");
  const minutes = String(date.getUTCMinutes()).padStart(2, "0");
  const seconds = String(date.getUTCSeconds()).padStart(2, "0");
  const millis = date.getUTCMilliseconds();
  const frac = millis === 0 ? "" : `.${String(millis).padStart(3, "0")}`;
  return `${year}-${month}-${day} ${hours}:${minutes}:${seconds}${frac} UTC`;
}

/** Renders text or JSON with line numbers and token classes. */
export function renderCodeContent(content: string, kind: "json" | "text"): string {
  if (kind === "json") {
    return highlightJson(formatJsonContent(content));
  }
  const normalized = content.replace(/\r\n?/g, "\n");
  return normalized
    .split("\n")
    .map(
      (line, index) =>
        `<span class="code-line"><span class="code-line-number">${index + 1}</span><span class="code-line-content code-line-text">${escapeHtml(line) || " "}</span></span>`,
    )
    .join("");
}

/** Formats JSON without parsing numbers, preserving exact numeric lexemes. */
export function formatJsonContent(content: string): string {
  const output: string[] = [];
  const stack: string[] = [];
  let indent = 0;
  let inString = false;
  let escaped = false;
  let lastSignificant = "";

  const appendIndent = (): void => {
    output.push("  ".repeat(indent));
  };
  const nextSignificant = (start: number): string => {
    for (let index = start; index < content.length; index += 1) {
      if (!/\s/.test(content[index] ?? "")) {
        return content[index] ?? "";
      }
    }
    return "";
  };

  for (let index = 0; index < content.length; index += 1) {
    const character = content[index] ?? "";
    if (inString) {
      output.push(character);
      if (escaped) {
        escaped = false;
      } else if (character === "\\") {
        escaped = true;
      } else if (character === '"') {
        inString = false;
        lastSignificant = '"';
      }
      continue;
    }
    if (/\s/.test(character)) {
      continue;
    }
    if (character === '"') {
      inString = true;
      output.push(character);
      lastSignificant = '"';
      continue;
    }
    if (character === "{" || character === "[") {
      output.push(character);
      stack.push(character);
      if (nextSignificant(index + 1) !== (character === "{" ? "}" : "]")) {
        indent += 1;
        output.push("\n");
        appendIndent();
      }
    } else if (character === "}" || character === "]") {
      const opener = stack.pop();
      const expected = character === "}" ? "{" : "[";
      if (opener !== expected) {
        return content;
      }
      if (lastSignificant !== expected) {
        indent = Math.max(indent - 1, 0);
        output.push("\n");
        appendIndent();
      }
      output.push(character);
    } else if (character === ",") {
      output.push(",\n");
      appendIndent();
    } else if (character === ":") {
      output.push(": ");
    } else {
      output.push(character);
    }
    lastSignificant = character;
  }
  if (inString || stack.length > 0) {
    return content;
  }
  return output.join("");
}

/** Adds conservative syntax classes without changing the source text. */
export function highlightJson(content: string): string {
  const tokenPattern = /"(?:\\.|[^"\\])*"(?=\s*:)|"(?:\\.|[^"\\])*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?|true|false|null/g;
  let output = "";
  let lastIndex = 0;
  let match: RegExpExecArray | null = tokenPattern.exec(content);
  while (match !== null) {
    const token = match[0];
    output += escapeHtml(content.slice(lastIndex, match.index));
    const tokenClass = token.startsWith('"')
      ? content.slice(tokenPattern.lastIndex).match(/^\s*:/) === null ? "json-string" : "json-key"
      : token === "true" || token === "false" ? "json-boolean" : token === "null" ? "json-null" : "json-number";
    output += `<span class="${tokenClass}">${escapeHtml(token)}</span>`;
    lastIndex = tokenPattern.lastIndex;
    match = tokenPattern.exec(content);
  }
  return output + escapeHtml(content.slice(lastIndex));
}
