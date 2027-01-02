import assert from "node:assert/strict";
import test from "node:test";
import {
  applyCapabilitiesAndSessionsResult,
  createCapabilitiesLoader,
  createInitialViewState,
  fetchCapabilitiesAndSessions,
} from "../dist/model/api-client.js";
import { createTrajectoryView } from "../dist/trajectory-view.js";
import { renderSessionDirectoryHtml } from "../dist/views/overlays-view.js";

const CAPABILITIES_WITH_LIST = {
  api_version: "v1",
  routes: ["/api/v1/capabilities", "/api/v1/sessions"],
  session_list: true,
  tool_output_download: true,
  agent_tree: true,
};

const SAMPLE_SESSION = {
  session_id: "sess-recovered",
  closed: false,
  revision: "4",
  latest_sequence: "9",
  record_count: 5,
  turn_count: 2,
  tool_call_count: 1,
  failed_count: 0,
  running_count: 1,
  preview: "Investigate web error handling",
  started_at_ms: "1000",
  finished_at_ms: "2500",
};

function jsonResponse(status, body) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function withMockFetch(handler, run) {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = handler;
  try {
    return await run();
  } finally {
    globalThis.fetch = originalFetch;
  }
}

function directoryInitialState() {
  return createInitialViewState(
    { route: "directory", sessionId: null, agentId: null },
    {},
    120,
  );
}

/**
 * Lightweight browser DOM harness for verifying real `createTrajectoryView`
 * DOM patching, focus/selection retention, and delegated click/submit events.
 * Detaching any focused node (such as via `innerHTML` replacement) clears
 * `document.activeElement`, matching real browser semantics.
 */
async function withDomHarness(run) {
  const VOID_TAGS = new Set(["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"]);

  const decodeEntities = (raw) => raw
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&amp;/g, "&");

  const toCamelCase = (name) => name.replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());

  class MiniEvent {
    constructor(type, init = {}) {
      this.type = type;
      this.bubbles = Boolean(init.bubbles ?? true);
      this.cancelable = Boolean(init.cancelable ?? true);
      this.defaultPrevented = false;
      this.target = null;
      this.currentTarget = null;
    }

    preventDefault() {
      if (this.cancelable) {
        this.defaultPrevented = true;
      }
    }
  }

  class MiniNode {
    constructor(ownerDocument) {
      this.ownerDocument = ownerDocument;
      this.parentNode = null;
      this.childNodes = [];
    }

    get isConnected() {
      let cursor = this;
      while (cursor !== null) {
        if (cursor === this.ownerDocument.root) {
          return true;
        }
        cursor = cursor.parentNode;
      }
      return false;
    }

    appendChild(child) {
      child.parentNode = this;
      this.childNodes.push(child);
      return child;
    }
  }

  class MiniText extends MiniNode {
    constructor(ownerDocument, value) {
      super(ownerDocument);
      this.nodeValue = value;
    }

    get textContent() {
      return this.nodeValue;
    }
  }

  class MiniElement extends MiniNode {
    constructor(ownerDocument, tagName, attrs = new Map()) {
      super(ownerDocument);
      this.tagName = tagName.toUpperCase();
      this.attributes = new Map(attrs);
      this.listeners = new Map();
      this.hidden = this.attributes.has("hidden");
      this.style = {
        setProperty() {},
      };
      this.dataset = new Proxy(
        {},
        {
          get: (_, prop) => {
            if (typeof prop !== "string") {
              return undefined;
            }
            for (const [key, value] of this.attributes.entries()) {
              if (key.startsWith("data-") && toCamelCase(key.slice(5)) === prop) {
                return value;
              }
            }
            return undefined;
          },
        },
      );
    }

    get id() {
      return this.attributes.get("id") ?? "";
    }

    get className() {
      return this.attributes.get("class") ?? "";
    }

    getAttribute(name) {
      return this.attributes.has(name) ? (this.attributes.get(name) ?? "") : null;
    }

    hasAttribute(name) {
      return this.attributes.has(name);
    }

    setAttribute(name, value) {
      this.attributes.set(name, String(value));
    }

    removeAttribute(name) {
      this.attributes.delete(name);
    }

    get textContent() {
      return this.childNodes.map((child) => child.textContent).join("");
    }

    set textContent(value) {
      this.#clearChildren();
      if (value.length > 0) {
        this.appendChild(new MiniText(this.ownerDocument, String(value)));
      }
    }

    set innerHTML(html) {
      this.#clearChildren();
      parseHtmlInto(this.ownerDocument, this, String(html));
    }

    #clearChildren() {
      const detachSubtree = (node) => {
        if (this.ownerDocument.activeElement === node) {
          this.ownerDocument.activeElement = null;
        }
        for (const child of node.childNodes) {
          detachSubtree(child);
        }
        node.parentNode = null;
      };
      for (const child of this.childNodes) {
        detachSubtree(child);
      }
      this.childNodes = [];
    }

    focus() {
      if (this.isConnected) {
        this.ownerDocument.activeElement = this;
      }
    }

    addEventListener(type, listener) {
      const bucket = this.listeners.get(type) ?? [];
      bucket.push(listener);
      this.listeners.set(type, bucket);
    }

    dispatchEvent(event) {
      event.target = this;
      let cursor = this;
      while (cursor !== null) {
        event.currentTarget = cursor;
        const bucket = cursor.listeners?.get(event.type) ?? [];
        for (const listener of bucket) {
          listener(event);
        }
        if (!event.bubbles) {
          break;
        }
        cursor = cursor.parentNode;
      }
      return !event.defaultPrevented;
    }

    click() {
      if (this.disabled) {
        return;
      }
      this.dispatchEvent(new MiniEvent("click", { bubbles: true, cancelable: true }));
    }

    matches(selector) {
      return selector
        .split(",")
        .map((part) => part.trim())
        .some((part) => matchesComplexSelector(this, part));
    }

    closest(selector) {
      let cursor = this;
      while (cursor instanceof MiniElement) {
        if (cursor.matches(selector)) {
          return cursor;
        }
        cursor = cursor.parentNode;
      }
      return null;
    }

    querySelector(selector) {
      return this.querySelectorAll(selector)[0] ?? null;
    }

    querySelectorAll(selector) {
      const results = [];
      const walk = (node) => {
        for (const child of node.childNodes) {
          if (child instanceof MiniElement) {
            if (child.matches(selector)) {
              results.push(child);
            }
            walk(child);
          }
        }
      };
      walk(this);
      return results;
    }
  }

  class MiniHTMLElement extends MiniElement {}
  class MiniSVGElement extends MiniElement {}

  class MiniHTMLInputElement extends MiniHTMLElement {
    constructor(ownerDocument, attrs) {
      super(ownerDocument, "input", attrs);
      this.value = attrs.get("value") ?? "";
      this.selectionStart = 0;
      this.selectionEnd = 0;
    }

    setSelectionRange(start, end) {
      this.selectionStart = start;
      this.selectionEnd = end;
    }
  }

  class MiniHTMLButtonElement extends MiniHTMLElement {
    constructor(ownerDocument, attrs) {
      super(ownerDocument, "button", attrs);
      this._disabled = attrs.has("disabled");
    }

    get disabled() {
      return this._disabled;
    }

    set disabled(next) {
      this._disabled = Boolean(next);
      if (this._disabled) {
        this.attributes.set("disabled", "");
      } else {
        this.attributes.delete("disabled");
      }
    }
  }

  class MiniHTMLFormElement extends MiniHTMLElement {
    constructor(ownerDocument, attrs) {
      super(ownerDocument, "form", attrs);
    }
  }

  class MiniHTMLSelectElement extends MiniHTMLElement {
    constructor(ownerDocument, attrs) {
      super(ownerDocument, "select", attrs);
      this.value = "";
    }
  }

  function createElement(ownerDocument, tagName, attrs) {
    const lower = tagName.toLowerCase();
    if (lower === "input") {
      return new MiniHTMLInputElement(ownerDocument, attrs);
    }
    if (lower === "button") {
      return new MiniHTMLButtonElement(ownerDocument, attrs);
    }
    if (lower === "form") {
      return new MiniHTMLFormElement(ownerDocument, attrs);
    }
    if (lower === "select") {
      return new MiniHTMLSelectElement(ownerDocument, attrs);
    }
    return new MiniHTMLElement(ownerDocument, lower, attrs);
  }

  function parseAttributes(rawAttrs) {
    const attrs = new Map();
    const attrPattern = /([a-zA-Z_:][-a-zA-Z0-9_:.]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
    let match = attrPattern.exec(rawAttrs);
    while (match !== null) {
      const name = match[1].toLowerCase();
      const value = match[2] ?? match[3] ?? match[4] ?? "";
      attrs.set(name, decodeEntities(value));
      match = attrPattern.exec(rawAttrs);
    }
    return attrs;
  }

  function parseHtmlInto(ownerDocument, container, html) {
    const stack = [container];
    const tokenPattern = /<\/([a-zA-Z][a-zA-Z0-9-]*)\s*>|<([a-zA-Z][a-zA-Z0-9-]*)((?:\s+[^<>]*?)?)\s*(\/?)>|([^<]+)/g;
    let match = tokenPattern.exec(html);
    while (match !== null) {
      const [, closeTag, openTag, rawAttrs, selfClose, textChunk] = match;
      if (closeTag !== undefined) {
        const targetTag = closeTag.toUpperCase();
        for (let idx = stack.length - 1; idx > 0; idx -= 1) {
          if (stack[idx].tagName === targetTag) {
            stack.length = idx;
            break;
          }
        }
      } else if (openTag !== undefined) {
        const attrs = parseAttributes(rawAttrs ?? "");
        const el = createElement(ownerDocument, openTag, attrs);
        stack[stack.length - 1].appendChild(el);
        if (selfClose !== "/" && !VOID_TAGS.has(openTag.toLowerCase())) {
          stack.push(el);
        }
      } else if (textChunk !== undefined) {
        stack[stack.length - 1].appendChild(new MiniText(ownerDocument, decodeEntities(textChunk)));
      }
      match = tokenPattern.exec(html);
    }
  }

  function matchesSimpleSelector(el, simple) {
    let remaining = simple;
    const tagMatch = /^([a-zA-Z][a-zA-Z0-9-]*)/.exec(remaining);
    if (tagMatch !== null) {
      if (el.tagName !== tagMatch[1].toUpperCase()) {
        return false;
      }
      remaining = remaining.slice(tagMatch[0].length);
    }
    const partPattern = /#([a-zA-Z0-9_-]+)|\.([a-zA-Z0-9_-]+)|\[([a-zA-Z0-9_-]+)(?:=(?:'([^']*)'|"([^"]*)"|([^\]]*)))?\]/g;
    let consumed = 0;
    let match = partPattern.exec(remaining);
    while (match !== null) {
      if (match.index !== consumed) {
        return false;
      }
      consumed = partPattern.lastIndex;
      const [, idVal, classVal, attrName, sqVal, dqVal, bareVal] = match;
      if (idVal !== undefined && el.id !== idVal) {
        return false;
      }
      if (classVal !== undefined && !el.className.split(/\s+/).includes(classVal)) {
        return false;
      }
      if (attrName !== undefined) {
        if (!el.hasAttribute(attrName)) {
          return false;
        }
        const expected = sqVal ?? dqVal ?? bareVal;
        if (expected !== undefined && el.getAttribute(attrName) !== expected) {
          return false;
        }
      }
      match = partPattern.exec(remaining);
    }
    return consumed === remaining.length;
  }

  function matchesComplexSelector(el, selector) {
    const segments = selector.trim().split(/\s+/);
    if (segments.length === 0 || !matchesSimpleSelector(el, segments[segments.length - 1])) {
      return false;
    }
    let cursor = el.parentNode;
    for (let idx = segments.length - 2; idx >= 0; idx -= 1) {
      let matched = false;
      while (cursor instanceof MiniElement) {
        if (matchesSimpleSelector(cursor, segments[idx])) {
          matched = true;
          cursor = cursor.parentNode;
          break;
        }
        cursor = cursor.parentNode;
      }
      if (!matched) {
        return false;
      }
    }
    return true;
  }

  const miniDocument = {
    activeElement: null,
    root: null,
  };
  const root = new MiniHTMLElement(miniDocument, "div", new Map([["id", "app"]]));
  miniDocument.root = root;

  const savedGlobals = new Map();
  const patchGlobal = (key, value) => {
    savedGlobals.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  };

  patchGlobal("document", miniDocument);
  patchGlobal("Element", MiniElement);
  patchGlobal("HTMLElement", MiniHTMLElement);
  patchGlobal("SVGElement", MiniSVGElement);
  patchGlobal("HTMLInputElement", MiniHTMLInputElement);
  patchGlobal("HTMLButtonElement", MiniHTMLButtonElement);
  patchGlobal("HTMLFormElement", MiniHTMLFormElement);
  patchGlobal("HTMLSelectElement", MiniHTMLSelectElement);

  try {
    return await run({ document: miniDocument, root, MiniEvent });
  } finally {
    for (const [key, desc] of savedGlobals.entries()) {
      if (desc === undefined) {
        delete globalThis[key];
      } else {
        Object.defineProperty(globalThis, key, desc);
      }
    }
  }
}

test("HTTP 500 on /api/v1/sessions renders role=alert error banner with Retry and recovers on HTTP 200", async () => {
  let sessionRequests = 0;

  await withMockFetch(
    async (url) => {
      if (url === "/api/v1/capabilities") {
        return jsonResponse(200, CAPABILITIES_WITH_LIST);
      }
      if (url === "/api/v1/sessions") {
        sessionRequests += 1;
        if (sessionRequests === 1) {
          return jsonResponse(500, { code: "internal_error", message: "boom" });
        }
        return jsonResponse(200, { sessions: [SAMPLE_SESSION] });
      }
      throw new Error(`Unexpected URL: ${String(url)}`);
    },
    async () => {
      let state = directoryInitialState();

      // Initial load fails with HTTP 500.
      const errorResult = await fetchCapabilitiesAndSessions();
      state = applyCapabilitiesAndSessionsResult(state, errorResult);
      const errorHtml = renderSessionDirectoryHtml(state);

      assert.equal(state.sessionsError, "Failed to load sessions (HTTP 500)");
      assert.equal(state.sessions.length, 0);
      assert.match(errorHtml, /role="alert"/);
      assert.match(errorHtml, /Failed to load sessions \(HTTP 500\)/);
      assert.match(errorHtml, /data-action="refresh"[^>]*>Retry<\/button>/);
      assert.doesNotMatch(errorHtml, /No active sessions reported yet/);
      assert.match(errorHtml, /data-action="open-session-form"/);

      // While retry is in flight, banner stays visible with disabled Retrying button and no empty state.
      const retryingHtml = renderSessionDirectoryHtml({ ...state, sessionsLoading: true });
      assert.match(retryingHtml, /role="alert"/);
      assert.match(retryingHtml, /data-action="refresh"[^>]*disabled[^>]*>Retrying\.\.\.<\/button>/);
      assert.doesNotMatch(retryingHtml, /No active sessions reported yet/);

      // Retry succeeds with HTTP 200 and clears the error banner.
      const recoveredResult = await fetchCapabilitiesAndSessions();
      state = applyCapabilitiesAndSessionsResult(state, recoveredResult);
      const recoveredHtml = renderSessionDirectoryHtml(state);

      assert.equal(sessionRequests, 2);
      assert.equal(state.sessionsError, null);
      assert.equal(state.sessions.length, 1);
      assert.doesNotMatch(recoveredHtml, /role="alert"/);
      assert.doesNotMatch(recoveredHtml, /Failed to load sessions/);
      assert.match(recoveredHtml, /class="session-card"/);
      assert.match(recoveredHtml, /sess-recovered/);
    },
  );
});

test("non-200 2xx statuses (HTTP 202 and HTTP 206) render role=alert error banner instead of empty state", async () => {
  for (const status of [202, 206]) {
    await withMockFetch(
      async (url) => {
        if (url === "/api/v1/capabilities") {
          return jsonResponse(200, CAPABILITIES_WITH_LIST);
        }
        if (url === "/api/v1/sessions") {
          return jsonResponse(status, { sessions: [] });
        }
        throw new Error(`Unexpected URL: ${String(url)}`);
      },
      async () => {
        const result = await fetchCapabilitiesAndSessions();
        const state = applyCapabilitiesAndSessionsResult(directoryInitialState(), result);
        const html = renderSessionDirectoryHtml(state);

        assert.equal(state.sessionsError, `Failed to load sessions (HTTP ${status})`);
        assert.deepEqual(state.sessions, []);
        assert.match(html, /role="alert"/);
        assert.match(html, new RegExp(`Failed to load sessions \\(HTTP ${status}\\)`));
        assert.match(html, /data-action="refresh"[^>]*>Retry<\/button>/);
        assert.doesNotMatch(html, /No active sessions reported yet/);
      },
    );

    await withMockFetch(
      async (url) => {
        assert.equal(url, "/api/v1/capabilities");
        return jsonResponse(status, CAPABILITIES_WITH_LIST);
      },
      async () => {
        const result = await fetchCapabilitiesAndSessions();
        const state = applyCapabilitiesAndSessionsResult(directoryInitialState(), result);
        const html = renderSessionDirectoryHtml(state);

        assert.equal(state.sessionsError, `Failed to load sessions (HTTP ${status})`);
        assert.match(html, /role="alert"/);
        assert.match(html, new RegExp(`Failed to load sessions \\(HTTP ${status}\\)`));
        assert.doesNotMatch(html, /No active sessions reported yet/);
      },
    );
  }
});

test("network error on /api/v1/sessions renders role=alert banner instead of empty state and recovers to empty 200", async () => {
  let attempt = 0;

  await withMockFetch(
    async (url) => {
      if (url === "/api/v1/capabilities") {
        return jsonResponse(200, CAPABILITIES_WITH_LIST);
      }
      if (url === "/api/v1/sessions") {
        attempt += 1;
        if (attempt === 1) {
          throw new TypeError("NetworkError when attempting to fetch resource <script>");
        }
        return jsonResponse(200, { sessions: [] });
      }
      throw new Error(`Unexpected URL: ${String(url)}`);
    },
    async () => {
      let state = directoryInitialState();

      const errorResult = await fetchCapabilitiesAndSessions();
      state = applyCapabilitiesAndSessionsResult(state, errorResult);
      const errorHtml = renderSessionDirectoryHtml(state);

      assert.match(errorHtml, /role="alert"/);
      assert.match(errorHtml, /NetworkError when attempting to fetch resource &lt;script&gt;/);
      assert.doesNotMatch(errorHtml, /<script>/);
      assert.match(errorHtml, /data-action="refresh"[^>]*>Retry<\/button>/);
      assert.doesNotMatch(errorHtml, /No active sessions reported yet/);

      // Retrying against a verified HTTP 200 empty array clears the alert and renders the empty state.
      const emptyResult = await fetchCapabilitiesAndSessions();
      state = applyCapabilitiesAndSessionsResult(state, emptyResult);
      const emptyHtml = renderSessionDirectoryHtml(state);

      assert.equal(state.sessionsError, null);
      assert.deepEqual(state.sessions, []);
      assert.doesNotMatch(emptyHtml, /role="alert"/);
      assert.match(emptyHtml, /No active sessions reported yet/);
    },
  );
});

test("verified HTTP 200 empty session array renders empty state without error banner", async () => {
  await withMockFetch(
    async (url) => {
      if (url === "/api/v1/capabilities") {
        return jsonResponse(200, CAPABILITIES_WITH_LIST);
      }
      if (url === "/api/v1/sessions") {
        return jsonResponse(200, { sessions: [] });
      }
      throw new Error(`Unexpected URL: ${String(url)}`);
    },
    async () => {
      const result = await fetchCapabilitiesAndSessions();
      const state = applyCapabilitiesAndSessionsResult(directoryInitialState(), result);
      const html = renderSessionDirectoryHtml(state);

      assert.equal(state.sessionsError, null);
      assert.deepEqual(state.sessions, []);
      assert.doesNotMatch(html, /role="alert"/);
      assert.match(html, /No active sessions reported yet/);
      assert.match(html, /data-action="open-session-form"/);
    },
  );
});

test("preserves unsupported directory fallback when session_list is false or capabilities returns 404/501, but surfaces 500", async () => {
  await withMockFetch(
    async (url) => {
      assert.equal(url, "/api/v1/capabilities");
      return jsonResponse(200, { ...CAPABILITIES_WITH_LIST, session_list: false });
    },
    async () => {
      const state = applyCapabilitiesAndSessionsResult(
        directoryInitialState(),
        await fetchCapabilitiesAndSessions(),
      );
      const html = renderSessionDirectoryHtml(state);

      assert.equal(state.sessionsError, null);
      assert.doesNotMatch(html, /role="alert"/);
      assert.match(html, /Open a trajectory session/);
      assert.doesNotMatch(html, /No active sessions reported yet/);
      assert.match(html, /data-action="open-session-form"/);
    },
  );

  for (const status of [404, 501]) {
    await withMockFetch(
      async () => new Response("Unsupported", { status }),
      async () => {
        const state = applyCapabilitiesAndSessionsResult(
          directoryInitialState(),
          await fetchCapabilitiesAndSessions(),
        );
        const html = renderSessionDirectoryHtml(state);

        assert.equal(state.sessionsError, null);
        assert.doesNotMatch(html, /role="alert"/);
        assert.match(html, /Open a trajectory session/);
      },
    );
  }

  await withMockFetch(
    async () => new Response("Internal Server Error", { status: 500 }),
    async () => {
      const state = applyCapabilitiesAndSessionsResult(
        directoryInitialState(),
        await fetchCapabilitiesAndSessions(),
      );
      const html = renderSessionDirectoryHtml(state);

      assert.equal(state.sessionsError, "Failed to load sessions (HTTP 500)");
      assert.match(html, /role="alert"/);
      assert.match(html, /Failed to load sessions \(HTTP 500\)/);
      assert.doesNotMatch(html, /No active sessions reported yet/);
      assert.doesNotMatch(html, /Open a trajectory session/);
    },
  );
});

test("DOM: Refresh/Retry through loading -> HTTP 500 -> Retry -> HTTP 200 preserves manual session input value, focus, selection, and submit", async () => {
  await withDomHarness(async ({ document, root, MiniEvent }) => {
    const firstSessionResp = deferred();
    const retrySessionResp = deferred();
    let sessionFetchCount = 0;

    await withMockFetch(
      async (url) => {
        if (url === "/api/v1/capabilities") {
          return jsonResponse(200, CAPABILITIES_WITH_LIST);
        }
        if (url === "/api/v1/sessions") {
          sessionFetchCount += 1;
          return sessionFetchCount === 1 ? firstSessionResp.promise : retrySessionResp.promise;
        }
        throw new Error(`Unexpected URL: ${String(url)}`);
      },
      async () => {
        let state = directoryInitialState();
        const dispatched = [];
        let pendingLoad = null;

        const view = createTrajectoryView(root, (action) => {
          dispatched.push(action);
          if (action.type === "refresh") {
            pendingLoad = loadCapabilities();
          }
        });
        const render = () => view.render(state, null, null);
        const loadCapabilities = createCapabilitiesLoader({
          getState: () => state,
          setState: (next) => {
            state = next;
          },
          render,
        });

        render();

        const manualInput = root.querySelector("#merry-open-session-input");
        assert.ok(manualInput !== null, "expected manual session input to mount");
        manualInput.focus();
        manualInput.value = "sess-manual-42";
        manualInput.setSelectionRange(5, 11);

        const assertManualInputIntact = (phase) => {
          assert.equal(root.querySelector("#merry-open-session-input"), manualInput, `${phase}: input node must not be recreated`);
          assert.equal(manualInput.isConnected, true, `${phase}: input must stay connected`);
          assert.equal(document.activeElement, manualInput, `${phase}: input must retain focus`);
          assert.equal(manualInput.value, "sess-manual-42", `${phase}: typed value must be preserved`);
          assert.equal(manualInput.selectionStart, 5, `${phase}: selectionStart must be preserved`);
          assert.equal(manualInput.selectionEnd, 11, `${phase}: selectionEnd must be preserved`);
        };

        // 1. Start initial load (loading state).
        const initialLoad = loadCapabilities();
        assertManualInputIntact("during initial loading");
        const headerRefreshBtn = root.querySelector(".overview-header [data-action='refresh']");
        assert.equal(headerRefreshBtn?.disabled, true);
        assert.match(root.querySelector("[data-region='directory-body']")?.textContent ?? "", /Loading sessions\.\.\./);
        assert.doesNotMatch(root.querySelector("[data-region='directory-body']")?.textContent ?? "", /No active sessions reported yet/);

        // 2. First response fails with HTTP 500.
        firstSessionResp.resolve(jsonResponse(500, { code: "internal_error", message: "boom" }));
        await initialLoad;
        assertManualInputIntact("after HTTP 500 error");
        assert.equal(headerRefreshBtn?.disabled, false);

        const alertBanner = root.querySelector("[role='alert']");
        assert.ok(alertBanner !== null, "expected role=alert banner on HTTP 500");
        assert.match(alertBanner.textContent, /Failed to load sessions \(HTTP 500\)/);
        assert.doesNotMatch(root.querySelector("[data-region='directory-body']")?.textContent ?? "", /No active sessions reported yet/);

        // 3. Click Retry inside the alert banner; while in flight, disabled Retrying button suppresses duplicate clicks.
        const retryBtn = alertBanner.querySelector("[data-action='refresh']");
        assert.ok(retryBtn !== null, "expected Retry button inside role=alert banner");
        assert.equal(retryBtn.textContent, "Retry");
        retryBtn.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 1);
        assertManualInputIntact("while Retry is in flight");

        const retryingBtn = root.querySelector("[role='alert'] [data-action='refresh']");
        assert.equal(retryingBtn?.disabled, true);
        assert.equal(retryingBtn?.textContent, "Retrying...");
        retryingBtn?.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 1, "disabled Retrying button must not dispatch duplicate refresh");

        // 4. Retry settles with HTTP 200 and clears the error banner without disturbing manual input.
        retrySessionResp.resolve(jsonResponse(200, { sessions: [SAMPLE_SESSION] }));
        await pendingLoad;
        assertManualInputIntact("after HTTP 200 recovery");
        assert.equal(root.querySelector("[role='alert']"), null, "error banner must clear after recovery");
        assert.ok(root.querySelector(".session-card") !== null, "expected recovered session card");
        assert.match(root.querySelector(".session-card")?.textContent ?? "", /sess-recovered/);
        assert.equal(headerRefreshBtn?.disabled, false);

        // 5. Manual session form submission still works with the preserved input value.
        const form = root.querySelector("form[data-action='open-session-form']");
        assert.ok(form !== null, "expected manual open-session form");
        const submitEvent = new MiniEvent("submit", { bubbles: true, cancelable: true });
        form.dispatchEvent(submitEvent);
        assert.equal(submitEvent.defaultPrevented, true);
        assert.deepEqual(dispatched.at(-1), { type: "navigate_session", sessionId: "sess-manual-42" });
      },
    );
  });
});

test("DOM: decode failure recovery and out-of-order response generation guard preserve manual input and latest state", async () => {
  await withDomHarness(async ({ document, root, MiniEvent }) => {
    const slowStaleSessionResp = deferred();
    const fastRetrySessionResp = deferred();
    let sessionFetchCount = 0;

    await withMockFetch(
      async (url) => {
        if (url === "/api/v1/capabilities") {
          return jsonResponse(200, CAPABILITIES_WITH_LIST);
        }
        if (url === "/api/v1/sessions") {
          sessionFetchCount += 1;
          if (sessionFetchCount === 1) {
            return new Response("{not-valid-json", {
              status: 200,
              headers: { "Content-Type": "application/json" },
            });
          }
          if (sessionFetchCount === 2) {
            return slowStaleSessionResp.promise;
          }
          return fastRetrySessionResp.promise;
        }
        throw new Error(`Unexpected URL: ${String(url)}`);
      },
      async () => {
        let state = directoryInitialState();
        const dispatched = [];
        const view = createTrajectoryView(root, (action) => {
          dispatched.push(action);
        });
        const render = () => view.render(state, null, null);
        const loadCapabilities = createCapabilitiesLoader({
          getState: () => state,
          setState: (next) => {
            state = next;
          },
          render,
        });

        render();

        const manualInput = root.querySelector("#merry-open-session-input");
        assert.ok(manualInput !== null);
        manualInput.focus();
        manualInput.value = "sess-keep";
        manualInput.setSelectionRange(0, 4);

        const assertInputPreserved = (phase) => {
          assert.equal(root.querySelector("#merry-open-session-input"), manualInput, `${phase}: input node replaced`);
          assert.equal(document.activeElement, manualInput, `${phase}: focus lost`);
          assert.equal(manualInput.value, "sess-keep", `${phase}: value lost`);
          assert.equal(manualInput.selectionStart, 0, `${phase}: selectionStart lost`);
          assert.equal(manualInput.selectionEnd, 4, `${phase}: selectionEnd lost`);
        };

        // 1. Decode failure on HTTP 200 malformed JSON surfaces role=alert and keeps input intact.
        await loadCapabilities();
        assertInputPreserved("after decode failure");
        assert.ok(root.querySelector("[role='alert']") !== null, "expected role=alert on JSON decode failure");
        assert.match(root.querySelector("[role='alert']")?.textContent ?? "", /Failed to load sessions/);
        assert.doesNotMatch(root.querySelector("[data-region='directory-body']")?.textContent ?? "", /No active sessions reported yet/);

        // 2. Start slow retry #2, then supersede it with faster retry #3 before #2 resolves.
        const slowLoad = loadCapabilities();
        const fastLoad = loadCapabilities();
        assertInputPreserved("while overlapping retries are in flight");

        fastRetrySessionResp.resolve(jsonResponse(200, { sessions: [SAMPLE_SESSION] }));
        await fastLoad;
        assertInputPreserved("after newer retry recovers");
        assert.equal(root.querySelector("[role='alert']"), null);
        assert.ok(root.querySelector(".session-card") !== null);
        assert.equal(state.sessionsLoading, false);

        // 3. Stale request #2 resolves late with HTTP 500 and must be ignored by the generation guard.
        slowStaleSessionResp.resolve(jsonResponse(500, { code: "stale_failure" }));
        await slowLoad;
        assertInputPreserved("after stale response settles");
        assert.equal(state.sessionsError, null, "stale failure must not overwrite recovered state");
        assert.equal(state.sessions.length, 1);
        assert.equal(root.querySelector("[role='alert']"), null, "stale failure must not re-render alert banner");
        assert.ok(root.querySelector(".session-card") !== null);

        // 4. Form submission still submits the preserved session ID.
        const form = root.querySelector("form[data-action='open-session-form']");
        form?.dispatchEvent(new MiniEvent("submit", { bubbles: true, cancelable: true }));
        assert.deepEqual(dispatched.at(-1), { type: "navigate_session", sessionId: "sess-keep" });
      },
    );
  });
});

test("initial loading state does not prematurely show empty state", () => {
  const html = renderSessionDirectoryHtml({
    ...directoryInitialState(),
    capabilities: CAPABILITIES_WITH_LIST,
    sessionsLoading: true,
  });

  assert.match(html, /Loading sessions\.\.\./);
  assert.doesNotMatch(html, /No active sessions reported yet/);
  assert.doesNotMatch(html, /role="alert"/);
});
