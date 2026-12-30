import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, relative, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const testDir = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(testDir, "..");
const distDir = resolve(webDir, "dist");

function collectJsFiles(dir) {
  const results = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const fullPath = resolve(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectJsFiles(fullPath));
    } else if (entry.isFile() && entry.name.endsWith(".js")) {
      results.push(fullPath);
    }
  }
  return results.sort();
}

function extractThemeBlock(css, selector) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const pattern = new RegExp(`(?:^|\\n)${escaped}\\s*\\{([\\s\\S]*?)\\n\\}`, "gm");
  const tokens = new Map();
  let matchedBlocks = 0;
  let match = pattern.exec(css);
  while (match !== null) {
    matchedBlocks += 1;
    for (const line of match[1].split("\n")) {
      const tokenMatch = /^\s*(--[a-z0-9-]+)\s*:\s*([^;]+);/i.exec(line);
      if (tokenMatch !== null) {
        tokens.set(tokenMatch[1], tokenMatch[2].trim());
      }
    }
    match = pattern.exec(css);
  }
  assert.ok(matchedBlocks > 0, `expected CSS block for ${selector}`);
  return tokens;
}

function relativeLuminance(hex) {
  const value = Number.parseInt(hex.slice(1), 16);
  const channels = [(value >> 16) & 255, (value >> 8) & 255, value & 255].map((channel) => {
    const srgb = channel / 255;
    return srgb <= 0.03928 ? srgb / 12.92 : Math.pow((srgb + 0.055) / 1.055, 2.4);
  });
  return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
}

function contrastRatio(fgHex, bgHex) {
  const l1 = relativeLuminance(fgHex);
  const l2 = relativeLuminance(bgHex);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

function stripJsComments(source) {
  let out = "";
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let escaped = false;
  for (let i = 0; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];
    if (inSingle || inDouble || inTemplate) {
      out += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (inSingle && ch === "'") {
        inSingle = false;
      } else if (inDouble && ch === '"') {
        inDouble = false;
      } else if (inTemplate && ch === "`") {
        inTemplate = false;
      }
      continue;
    }
    if (ch === "/" && next === "/") {
      while (i < source.length && source[i] !== "\n") {
        i += 1;
      }
      out += "\n";
      continue;
    }
    if (ch === "/" && next === "*") {
      i += 2;
      while (i < source.length && !(source[i] === "*" && source[i + 1] === "/")) {
        i += 1;
      }
      i += 1;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
    } else if (ch === '"') {
      inDouble = true;
    } else if (ch === "`") {
      inTemplate = true;
    }
    out += ch;
  }
  return out;
}

function extractRelativeSpecifiers(jsSource) {
  const cleaned = stripJsComments(jsSource);
  const specifiers = [];
  const patterns = [
    /^[ \t]*(?:import|export)\s+(?:[^;"']+\s+from\s+)?["'](\.\.?\/[^"']+)["']/gm,
    /\bimport\(\s*["'](\.\.?\/[^"']+)["']\s*\)/g,
  ];
  for (const pattern of patterns) {
    let match = pattern.exec(cleaned);
    while (match !== null) {
      specifiers.push(match[1]);
      match = pattern.exec(cleaned);
    }
  }
  return specifiers;
}

test("build emits required root assets and ordered modular CSS bundle", () => {
  for (const asset of ["index.html", "app.js", "app.css"]) {
    const assetPath = resolve(distDir, asset);
    assert.ok(existsSync(assetPath), `expected dist/${asset} to exist`);
    assert.ok(readFileSync(assetPath, "utf8").trim().length > 0, `expected dist/${asset} to be non-empty`);
  }

  const css = readFileSync(resolve(distDir, "app.css"), "utf8");
  const expectedHeaders = [
    "/* === 01-tokens.css === */",
    "/* === 02-layout.css === */",
    "/* === 03-timeline.css === */",
    "/* === 04-ledger.css === */",
    "/* === 05-inspector.css === */",
    "/* === 06-agents.css === */",
  ];
  let previousIndex = -1;
  for (const header of expectedHeaders) {
    const index = css.indexOf(header);
    assert.ok(index > previousIndex, `expected ${header} in sorted order inside dist/app.css`);
    previousIndex = index;
  }
});

test("dist/app.css defines matching core light/dark tokens with WCAG AA contrast", () => {
  const css = readFileSync(resolve(distDir, "app.css"), "utf8");
  const lightTokens = extractThemeBlock(css, '[data-theme="light"]');
  const darkTokens = extractThemeBlock(css, '[data-theme="dark"]');

  const requiredCoreTokens = [
    "--bg-canvas",
    "--bg-surface",
    "--bg-elevated",
    "--bg-subtle",
    "--bg-hover",
    "--bg-selected",
    "--border-subtle",
    "--border-strong",
    "--text-primary",
    "--text-secondary",
    "--text-muted",
    "--diff-add-bg",
    "--diff-add-fg",
    "--diff-del-bg",
    "--diff-del-fg",
    "--diff-hunk-bg",
    "--diff-hunk-fg",
    "--search-hit-bg",
    "--search-hit-fg",
    "--agent-sidebar-bg",
    "--agent-role-fg",
    "--agent-role-bg",
    "--agent-model-fg",
    "--agent-model-bg",
    "--agent-banner-bg",
    "--comm-spawn-fg",
    "--comm-spawn-bg",
    "--comm-message-fg",
    "--comm-message-bg",
    "--comm-wait-fg",
    "--comm-wait-bg",
    "--comm-notification-fg",
    "--comm-notification-bg",
    "--comm-cancel-fg",
    "--comm-cancel-bg",
    "--comm-handoff-fg",
    "--comm-handoff-bg",
    "--comm-canvas-bg",
  ];

  for (const token of requiredCoreTokens) {
    assert.ok(lightTokens.has(token), `light theme missing ${token}`);
    assert.ok(darkTokens.has(token), `dark theme missing ${token}`);
  }
  assert.deepEqual(
    [...lightTokens.keys()].sort(),
    [...darkTokens.keys()].sort(),
    "light and dark themes must declare identical custom property keys",
  );
  assert.match(css, /@media\s*\(\s*prefers-color-scheme:\s*dark\s*\)/);
  assert.match(css, /@media\s*\(\s*prefers-reduced-motion:\s*reduce\s*\)/);

  const contrastPairs = [
    ["--text-primary", "--bg-surface"],
    ["--text-secondary", "--bg-subtle"],
    ["--text-muted", "--bg-surface"],
    ["--text-muted", "--bg-subtle"],
    ["--diff-add-fg", "--diff-add-bg"],
    ["--diff-del-fg", "--diff-del-bg"],
    ["--diff-hunk-fg", "--diff-hunk-bg"],
    ["--search-hit-fg", "--search-hit-bg"],
    ["--text-primary", "--agent-sidebar-bg"],
    ["--text-muted", "--agent-sidebar-bg"],
    ["--text-primary", "--agent-banner-bg"],
    ["--text-primary", "--comm-canvas-bg"],
    ["--text-muted", "--comm-canvas-bg"],
    ["--agent-role-fg", "--agent-role-bg"],
    ["--agent-model-fg", "--agent-model-bg"],
    ["--comm-spawn-fg", "--comm-spawn-bg"],
    ["--comm-message-fg", "--comm-message-bg"],
    ["--comm-wait-fg", "--comm-wait-bg"],
    ["--comm-notification-fg", "--comm-notification-bg"],
    ["--comm-cancel-fg", "--comm-cancel-bg"],
    ["--comm-handoff-fg", "--comm-handoff-bg"],
  ];

  for (const [themeName, tokens] of [["light", lightTokens], ["dark", darkTokens]]) {
    for (const [fgKey, bgKey] of contrastPairs) {
      const fg = tokens.get(fgKey);
      const bg = tokens.get(bgKey);
      assert.match(fg, /^#[0-9a-f]{6}$/i, `${themeName} ${fgKey} must be a 6-digit hex color`);
      assert.match(bg, /^#[0-9a-f]{6}$/i, `${themeName} ${bgKey} must be a 6-digit hex color`);
      const ratio = contrastRatio(fg, bg);
      assert.ok(
        ratio >= 4.5,
        `${themeName} contrast for ${fgKey} (${fg}) on ${bgKey} (${bg}) is ${ratio.toFixed(2)}:1 (< 4.5:1)`,
      );
    }
  }
});

test("dist/index.html satisfies strict CSP and accessibility shell contract", () => {
  const html = readFileSync(resolve(distDir, "index.html"), "utf8");

  assert.match(html, /<meta\s+name="color-scheme"\s+content="light dark"\s*\/?>/i);
  assert.match(html, /<a\s+class="skip-link"\s+href="#ledger-main">/i);
  assert.match(html, /<div\s+id="app"\s*><\/div>/i);
  assert.match(html, /<script\s+type="module"\s+src="\/assets\/app\.js"\s*><\/script>/i);

  const scriptTags = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
  assert.equal(scriptTags.length, 1, "expected exactly one external module script tag");
  for (const [, attrs, body] of scriptTags) {
    assert.match(attrs, /\bsrc="/i, "inline <script> tags without src are forbidden by CSP");
    assert.equal(body.trim(), "", "script tags must not contain inline JavaScript");
  }
  assert.doesNotMatch(html, /\son[a-z]+\s*=/i, "inline event handler attributes are forbidden by CSP");
});

test("every relative ESM import across dist/**/*.js resolves to an existing .js file", () => {
  const jsFiles = collectJsFiles(distDir);
  assert.ok(jsFiles.length > 0, "expected compiled JavaScript files in dist/");

  for (const filePath of jsFiles) {
    const source = readFileSync(filePath, "utf8");
    for (const specifier of extractRelativeSpecifiers(source)) {
      assert.ok(
        specifier.endsWith(".js"),
        `${relative(distDir, filePath)} imports "${specifier}" without an explicit .js extension`,
      );
      const targetPath = resolve(dirname(filePath), specifier);
      assert.ok(
        targetPath.startsWith(distDir),
        `${relative(distDir, filePath)} imports "${specifier}" outside dist/`,
      );
      assert.ok(
        existsSync(targetPath),
        `${relative(distDir, filePath)} imports "${specifier}", which does not exist at ${relative(distDir, targetPath)}`,
      );
    }
  }
});
