import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const webDir = resolve(scriptDir, "..");
const distDir = resolve(webDir, "dist");
const stylesDir = resolve(webDir, "src/styles");
const generateContractScript = resolve(scriptDir, "generate-trajectory-contract.mjs");
const tscScript = resolve(webDir, "node_modules/typescript/bin/tsc");
const tsconfigPath = resolve(webDir, "tsconfig.json");
const indexHtmlSource = resolve(webDir, "index.html");

function runNodeScript(scriptPath, args = []) {
  execFileSync(process.execPath, [scriptPath, ...args], {
    cwd: webDir,
    stdio: "inherit",
  });
}

function buildStylesBundle() {
  if (!existsSync(stylesDir)) {
    throw new Error(`Missing styles directory: ${stylesDir}`);
  }
  const styleFiles = readdirSync(stylesDir)
    .filter((entry) => entry.endsWith(".css"))
    .sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));

  if (styleFiles.length === 0) {
    throw new Error(`No CSS source files found in ${stylesDir}`);
  }

  const sections = styleFiles.map((fileName) => {
    const content = readFileSync(resolve(stylesDir, fileName), "utf8").trimEnd();
    return `/* === ${fileName} === */\n${content}`;
  });
  writeFileSync(resolve(distDir, "app.css"), `${sections.join("\n\n")}\n`, "utf8");
}

function main() {
  // 1. Regenerate trajectory contract types from schema.
  runNodeScript(generateContractScript);

  // 2. Clean web/dist/ so no stale modules or assets remain.
  rmSync(distDir, { recursive: true, force: true });
  mkdirSync(distDir, { recursive: true });

  // 3. Compile TypeScript modules using local TypeScript CLI.
  if (!existsSync(tscScript)) {
    throw new Error(
      `Local TypeScript compiler not found at ${tscScript}; run npm ci in web/ first`,
    );
  }
  runNodeScript(tscScript, ["--project", tsconfigPath]);

  // 4. Copy entrypoint JS and HTML shell.
  const indexJsPath = resolve(distDir, "index.js");
  if (!existsSync(indexJsPath)) {
    throw new Error(`Expected compiled entrypoint ${indexJsPath} was not emitted`);
  }
  copyFileSync(indexJsPath, resolve(distDir, "app.js"));
  copyFileSync(indexHtmlSource, resolve(distDir, "index.html"));

  // 5. Concatenate sorted modular stylesheets into dist/app.css.
  buildStylesBundle();
}

main();
