import assert from "node:assert/strict";
import test from "node:test";
import {
  escapeHtml,
  formatBytes,
  formatDurationMs,
  formatJsonContent,
  formatTimestamp,
  highlightJson,
  highlightMatches,
  highlightPlainText,
  renderCodeContent,
} from "../dist/trajectory-format.js";
import { renderMarkdown } from "../dist/render/markdown-render.js";

test("trajectory-format preserves existing helpers and formats bytes, durations, and UTC timestamps", () => {
  assert.equal(escapeHtml(`<a href="x" title='y'>&</a>`), "&lt;a href=&quot;x&quot; title=&#39;y&#39;&gt;&amp;&lt;/a&gt;");
  assert.equal(formatJsonContent('{"a":1,"b":[2,3]}'), '{\n  "a": 1,\n  "b": [\n    2,\n    3\n  ]\n}');
  assert.match(highlightJson('{"ok": true}'), /class="json-key".*class="json-boolean"/);
  const renderedText = renderCodeContent("alpha\nbeta", "text");
  assert.match(renderedText, /code-line-number.*1.*alpha.*2.*beta/s);
  assert.ok(!renderedText.includes("\n"), "renderCodeContent must not inject extra newlines inside <pre>");

  assert.equal(formatBytes(0), "0 B");
  assert.equal(formatBytes(-5), "0 B");
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(1024), "1 KiB");
  assert.equal(formatBytes(1536), "1.5 KiB");
  assert.equal(formatBytes(16384n), "16 KiB");
  assert.equal(formatBytes(1048576n), "1 MiB");

  assert.equal(formatDurationMs(0), "0ms");
  assert.equal(formatDurationMs(-10n), "0ms");
  assert.equal(formatDurationMs(350), "350ms");
  assert.equal(formatDurationMs(1250), "1.25s");
  assert.equal(formatDurationMs(12400n), "12.4s");
  assert.equal(formatDurationMs(125000), "2m 5s");
  assert.equal(formatDurationMs(3660000n), "1h 1m");

  assert.equal(formatTimestamp(0), "1970-01-01 00:00:00 UTC");
  assert.equal(formatTimestamp(1700000000123n), "2023-11-14 22:13:20.123 UTC");
  assert.equal(formatTimestamp(Number.NaN), "");
});

test("highlightPlainText and highlightMatches highlight case-insensitively without corrupting HTML or entities", () => {
  assert.equal(
    highlightPlainText("Foo <script> & foo", "foo"),
    '<mark class="search-hit">Foo</mark> &lt;script&gt; &amp; <mark class="search-hit">foo</mark>',
  );
  assert.equal(
    highlightPlainText("regex [a+b](c)?", "[a+b]"),
    'regex <mark class="search-hit">[a+b]</mark>(c)?',
  );

  // Searching for "amp" or "href" must never corrupt entity sequences or tag attributes.
  const html = '<a href="https://example.com?amp=1">Tom &amp; Jerry</a>';
  assert.equal(highlightMatches(html, "amp"), html);
  assert.equal(highlightMatches(html, "href"), html);
  assert.equal(
    highlightMatches(html, "jerry"),
    '<a href="https://example.com?amp=1">Tom &amp; <mark class="search-hit">Jerry</mark></a>',
  );
  assert.equal(
    highlightMatches(html, "&"),
    '<a href="https://example.com?amp=1">Tom <mark class="search-hit">&amp;</mark> Jerry</a>',
  );
});

test("renderMarkdown renders headings, lists, task lists, blockquotes, tables, and fenced code blocks", () => {
  const md = [
    "# Heading One",
    "",
    "Paragraph with **bold**, *italic*, ~~strike~~, `inline_code`, and snake_case_ident.",
    "",
    "---",
    "",
    "> Nested quote",
    "> - quoted item",
    "",
    "- [x] Completed check",
    "- [ ] Pending check",
    "  - Nested bullet",
    "",
    "3. Third ordered",
    "4. Fourth ordered",
    "",
    "| Tool | Status | Notes |",
    "| :--- | :---: | ---: |",
    "| `apply_patch` | ok | pipe \\| escaped |",
    "",
    "```rust",
    "fn main() {",
    "    println!(\"<hi>\");",
    "}",
    "```",
  ].join("\n");

  const html = renderMarkdown(md);
  assert.ok(html.startsWith('<div class="md-prose">'));
  assert.ok(html.includes("<h1>Heading One</h1>"));
  assert.ok(html.includes("<strong>bold</strong>"));
  assert.ok(html.includes("<em>italic</em>"));
  assert.ok(html.includes("<del>strike</del>"));
  assert.ok(html.includes("<code>inline_code</code>"));
  // Snake-case identifiers must not be italicized by `_`.
  assert.ok(html.includes("snake_case_ident"));
  assert.ok(!html.includes("snake<em>case</em>ident"));
  assert.ok(html.includes("<hr>"));
  assert.ok(html.includes("<blockquote><p>Nested quote</p><ul><li>quoted item</li></ul></blockquote>"));
  assert.ok(html.includes('<li class="md-task-item"><input type="checkbox" disabled checked aria-label="Completed task"><span>Completed check</span></li>'));
  assert.ok(html.includes('<li class="md-task-item"><input type="checkbox" disabled aria-label="Incomplete task"><span>Pending check</span><ul><li>Nested bullet</li></ul></li>'));
  assert.ok(html.includes('<ol start="3"><li>Third ordered</li><li>Fourth ordered</li></ol>'));
  assert.ok(html.includes('<div class="md-table-wrap"><table><thead><tr><th style="text-align:left">Tool</th><th style="text-align:center">Status</th><th style="text-align:right">Notes</th></tr></thead><tbody><tr><td style="text-align:left"><code>apply_patch</code></td><td style="text-align:center">ok</td><td style="text-align:right">pipe | escaped</td></tr></tbody></table></div>'));
  assert.ok(html.includes('<div class="md-code-block"><div class="md-code-header"><span class="md-code-lang">rust</span><button type="button" class="copy-btn" data-action="copy-code" data-copy-source="code" aria-label="Copy code">Copy</button></div><pre><code>fn main() {\n    println!(&quot;&lt;hi&gt;&quot;);\n}</code></pre></div>'));
});

test("renderMarkdown enforces strict XSS escaping and link URL validation", () => {
  const hostile = [
    '<script>alert("xss")</script>',
    '<img src=x onerror="alert(1)">',
    "[bad js](javascript:alert(1))",
    "[mixed case](JaVaScRiPt:alert(1))",
    "[tab obfuscated](java\tscript:alert(1))",
    "[bad data](data:text/html,<script>alert(1)</script>)",
    "[bad file](file:///etc/passwd)",
    "[protocol relative](//evil.example/x)",
    "[safe https](https://example.com/docs_(1)?a=1&b=2)",
    "[safe http](http://127.0.0.1:1225/app)",
    "[safe anchor](#details-section)",
  ].join("\n\n");

  const html = renderMarkdown(hostile);
  assert.ok(!/<script[\s>]/i.test(html), "must never emit raw <script>");
  assert.ok(!/<img[\s>]/i.test(html), "must never emit raw <img>");
  assert.ok(!/<[^>]*\bon\w+\s*=/i.test(html), "must never emit inline event handler attributes");
  assert.ok(html.includes("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"));
  assert.ok(html.includes("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;"));
  assert.ok(!/href\s*=\s*"\s*javascript:/i.test(html));
  assert.ok(!/href\s*=\s*"\s*data:/i.test(html));
  assert.ok(!/href\s*=\s*"\s*file:/i.test(html));
  assert.ok(!/href\s*=\s*"\s*\/\//i.test(html));

  // Rejected links degrade gracefully to escaped plain label text.
  assert.ok(html.includes("<p>bad js</p>"));
  assert.ok(html.includes("<p>bad data</p>"));

  // Safe links emit proper attributes.
  assert.ok(
    html.includes('<a href="https://example.com/docs_(1)?a=1&amp;b=2" target="_blank" rel="noopener noreferrer">safe https</a>'),
  );
  assert.ok(
    html.includes('<a href="http://127.0.0.1:1225/app" target="_blank" rel="noopener noreferrer">safe http</a>'),
  );
  assert.ok(html.includes('<a href="#details-section">safe anchor</a>'));

  // Nested links inside link labels must not emit nested <a> tags.
  const nested = renderMarkdown("[outer [inner](https://b.example)](https://a.example)");
  assert.equal(nested.match(/<a\b/g)?.length, 1);
  assert.ok(nested.includes('href="https://a.example/"'));
  assert.ok(nested.includes(">outer inner</a>"));
});

test("renderMarkdown highlights search hits in text and code without corrupting tags or buttons", () => {
  const md = [
    "Visit [https guide](https://example.com/copy) and `copy_text`.",
    "",
    "```ts",
    "const copy = 1;",
    "```",
  ].join("\n");

  const html = renderMarkdown(md, "copy");
  // Link href and copy button markup must remain intact.
  assert.ok(html.includes('<a href="https://example.com/copy" target="_blank" rel="noopener noreferrer">https guide</a>'));
  assert.ok(html.includes('data-action="copy-code" data-copy-source="code" aria-label="Copy code">Copy</button>'));
  // Matches in inline code and fenced code must be wrapped in <mark class="search-hit">.
  assert.ok(html.includes('<code><mark class="search-hit">copy</mark>_text</code>'));
  assert.ok(html.includes('<pre><code>const <mark class="search-hit">copy</mark> = 1;</code></pre>'));
});
