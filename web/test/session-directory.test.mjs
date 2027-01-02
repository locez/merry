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

const SAMPLE_DIRECT_SNAPSHOT = {
  session_id: "sess-direct",
  revision: "2",
  latest_sequence: "2",
  closed: true,
  prompt: {
    stable_blocks: [],
    dynamic_context_count: "0",
    latest_dynamic_sequence: null,
  },
  tool_specs: [],
  records: [
    {
      id: "u-direct-1",
      lane: "input",
      kind: "user_input",
      label: "User input",
      summary: "Inspect direct session",
      status: "completed",
      start_sequence: "1",
      sequence_order: 0,
      turn_id: "1",
      end_sequence: "1",
      parent_id: null,
      tool_call_id: null,
      diagnostic: null,
      started_at_ms: "1000",
      finished_at_ms: "1050",
      details: { type: "message", content: "Inspect direct session" },
    },
  ],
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

async function flushMicrotasks(turns = 8) {
  for (let i = 0; i < turns; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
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
 * and `dist/index.js` entry wiring, DOM patching, realistic pointer click
 * focus transfer, disabled-button blur, detach-to-body blur, and form submit.
 */
async function withDomHarness(optionsOrRun, maybeRun) {
  const options = typeof optionsOrRun === "function" ? {} : optionsOrRun;
  const run = typeof optionsOrRun === "function" ? optionsOrRun : maybeRun;
  const pathname = options.pathname ?? "/app";
  const search = options.search ?? "";
  const hash = options.hash ?? "";

  const VOID_TAGS = new Set([
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr",
  ]);
  const FOCUSABLE_TAGS = new Set(["BUTTON", "INPUT", "SELECT", "TEXTAREA", "A"]);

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
        if (cursor === this.ownerDocument.documentElement) {
          return true;
        }
        cursor = cursor.parentNode;
      }
      return false;
    }

    contains(other) {
      let cursor = other ?? null;
      while (cursor !== null) {
        if (cursor === this) {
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
      this.scrollTop = 0;
      this.scrollHeight = 0;
      this.style = {
        setProperty() {},
      };
      this.classList = {
        contains: (name) => this.#classTokens().includes(name),
        add: (...names) => {
          const next = new Set(this.#classTokens());
          for (const name of names) {
            next.add(name);
          }
          this.attributes.set("class", [...next].join(" "));
        },
        remove: (...names) => {
          const next = this.#classTokens().filter((token) => !names.includes(token));
          this.attributes.set("class", next.join(" "));
        },
        toggle: (name, force) => {
          const has = this.#classTokens().includes(name);
          const shouldHave = force === undefined ? !has : Boolean(force);
          if (shouldHave) {
            this.classList.add(name);
          } else {
            this.classList.remove(name);
          }
          return shouldHave;
        },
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
          set: (_, prop, value) => {
            if (typeof prop === "string") {
              const kebab = prop.replace(/[A-Z]/g, (ch) => `-${ch.toLowerCase()}`);
              this.attributes.set(`data-${kebab}`, String(value));
            }
            return true;
          },
          deleteProperty: (_, prop) => {
            if (typeof prop === "string") {
              const kebab = prop.replace(/[A-Z]/g, (ch) => `-${ch.toLowerCase()}`);
              this.attributes.delete(`data-${kebab}`);
            }
            return true;
          },
        },
      );
    }

    #classTokens() {
      return (this.attributes.get("class") ?? "").split(/\s+/).filter(Boolean);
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

    getBoundingClientRect() {
      return { top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 };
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
          this.ownerDocument.activeElement = this.ownerDocument.body;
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
      if (this.isConnected && !this.disabled) {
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

    /** Simulates a realistic pointer click (transfers focus to enabled focusable controls before click). */
    click() {
      if (this.disabled) {
        return;
      }
      if (FOCUSABLE_TAGS.has(this.tagName) || this.hasAttribute("tabindex")) {
        this.focus();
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

    select() {
      this.selectionStart = 0;
      this.selectionEnd = this.value.length;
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
        if (this.ownerDocument.activeElement === this) {
          this.ownerDocument.activeElement = this.ownerDocument.body;
        }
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

  class MiniEventSource {
    constructor(url) {
      this.url = url;
      this.closed = false;
    }

    addEventListener() {}

    close() {
      this.closed = true;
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
    documentElement: null,
    body: null,
    querySelector: (selector) => miniDocument.documentElement.querySelector(selector),
  };
  const docEl = new MiniHTMLElement(miniDocument, "html");
  const body = new MiniHTMLElement(miniDocument, "body");
  const root = new MiniHTMLElement(miniDocument, "div", new Map([["id", "app"]]));
  docEl.appendChild(body);
  body.appendChild(root);
  miniDocument.documentElement = docEl;
  miniDocument.body = body;
  miniDocument.activeElement = body;

  const storage = new Map();
  const windowListeners = new Map();
  const timers = new Set();
  const locationObj = {
    origin: "http://127.0.0.1:1225",
    pathname,
    search,
    hash,
  };
  const miniWindow = {
    location: locationObj,
    innerWidth: 1280,
    innerHeight: 800,
    scrollX: 0,
    scrollY: 0,
    localStorage: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => {
        storage.set(key, String(value));
      },
    },
    history: {
      pushState(_state, _title, url) {
        const parsed = new URL(String(url), locationObj.origin);
        locationObj.pathname = parsed.pathname;
        locationObj.search = parsed.search;
        locationObj.hash = parsed.hash;
      },
      replaceState(_state, _title, url) {
        const parsed = new URL(String(url), locationObj.origin);
        locationObj.pathname = parsed.pathname;
        locationObj.search = parsed.search;
        locationObj.hash = parsed.hash;
      },
    },
    addEventListener(type, listener) {
      const bucket = windowListeners.get(type) ?? [];
      bucket.push(listener);
      windowListeners.set(type, bucket);
    },
    requestAnimationFrame(cb) {
      cb(0);
      return 0;
    },
    scrollTo() {},
    setTimeout(fn, delay) {
      const id = setTimeout(() => {
        timers.delete(id);
        fn();
      }, delay);
      timers.add(id);
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
      clearTimeout(id);
    },
  };

  const savedGlobals = new Map();
  const patchGlobal = (key, value) => {
    savedGlobals.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  };

  patchGlobal("window", miniWindow);
  patchGlobal("document", miniDocument);
  patchGlobal("Node", MiniNode);
  patchGlobal("Element", MiniElement);
  patchGlobal("HTMLElement", MiniHTMLElement);
  patchGlobal("SVGElement", MiniSVGElement);
  patchGlobal("HTMLInputElement", MiniHTMLInputElement);
  patchGlobal("HTMLButtonElement", MiniHTMLButtonElement);
  patchGlobal("HTMLFormElement", MiniHTMLFormElement);
  patchGlobal("HTMLSelectElement", MiniHTMLSelectElement);
  patchGlobal("EventSource", MiniEventSource);

  const unhandled = [];
  const onUnhandledRejection = (reason) => {
    unhandled.push(reason);
  };
  process.on("unhandledRejection", onUnhandledRejection);

  try {
    const result = await run({ document: miniDocument, window: miniWindow, root, MiniEvent });
    await flushMicrotasks(4);
    assert.deepEqual(
      unhandled,
      [],
      `unexpected unhandled rejection(s): ${unhandled.map((err) => String(err)).join("; ")}`,
    );
    return result;
  } finally {
    process.off("unhandledRejection", onUnhandledRejection);
    for (const id of timers) {
      clearTimeout(id);
    }
    for (const [key, desc] of savedGlobals.entries()) {
      if (desc === undefined) {
        delete globalThis[key];
      } else {
        Object.defineProperty(globalThis, key, desc);
      }
    }
  }
}

test("index.js boot on /app automatically renders HTTP 500 error banner without TDZ crash and recovers on Retry", async () => {
  let sessionRequests = 0;

  await withDomHarness({ pathname: "/app" }, async ({ document, root }) => {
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
        await import(`../dist/index.js?boot=directory-500-${Date.now()}`);
        await flushMicrotasks();

        assert.equal(sessionRequests, 1, "initial bootstrap must fetch /api/v1/sessions automatically");
        const alertBanner = root.querySelector("[role='alert']");
        assert.ok(alertBanner !== null, "expected automatic role=alert banner on initial HTTP 500");
        assert.match(alertBanner.textContent, /Failed to load sessions \(HTTP 500\)/);
        assert.doesNotMatch(
          root.querySelector("[data-region='directory-body']")?.textContent ?? "",
          /No active sessions reported yet/,
        );

        const retryBtn = alertBanner.querySelector("[data-action='refresh']");
        assert.ok(retryBtn !== null, "expected Retry button inside error banner");
        retryBtn.click();
        await flushMicrotasks();

        assert.equal(sessionRequests, 2);
        assert.equal(root.querySelector("[role='alert']"), null, "error banner must clear after Retry recovers");
        assert.match(root.querySelector(".session-card")?.textContent ?? "", /sess-recovered/);
        assert.equal(
          document.activeElement,
          root.querySelector(".overview-header [data-action='refresh']"),
          "focus must land on live Refresh list control after Retry clears alert",
        );
      },
    );
  });
});

test("index.js boot on direct /app/sessions/:id/trajectory completes capabilities and trajectory load with zero unhandled rejections", async () => {
  const requestedUrls = [];

  await withDomHarness({ pathname: "/app/sessions/sess-direct/trajectory" }, async ({ root }) => {
    await withMockFetch(
      async (url) => {
        requestedUrls.push(String(url));
        if (url === "/api/v1/capabilities") {
          return jsonResponse(200, CAPABILITIES_WITH_LIST);
        }
        if (url === "/api/v1/sessions") {
          return jsonResponse(200, { sessions: [SAMPLE_SESSION] });
        }
        if (url === "/api/v1/sessions/sess-direct/trajectory") {
          return jsonResponse(200, SAMPLE_DIRECT_SNAPSHOT);
        }
        if (url === "/api/v1/sessions/sess-direct/agents") {
          return jsonResponse(200, {
            session_id: "sess-direct",
            total_agents: 0,
            active_agents: 0,
            agents: [],
          });
        }
        throw new Error(`Unexpected URL: ${String(url)}`);
      },
      async () => {
        await import(`../dist/index.js?boot=session-direct-${Date.now()}`);
        await flushMicrotasks();

        assert.ok(requestedUrls.includes("/api/v1/capabilities"), "must load capabilities");
        assert.ok(requestedUrls.includes("/api/v1/sessions"), "must load sessions");
        assert.ok(
          requestedUrls.includes("/api/v1/sessions/sess-direct/trajectory"),
          "must load direct trajectory snapshot",
        );
        assert.ok(
          requestedUrls.includes("/api/v1/sessions/sess-direct/agents"),
          "must load agent tree",
        );
        assert.match(root.querySelector("[data-region='ledger-list']")?.textContent ?? "", /Inspect direct session/);
      },
    );
  });
});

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

test("DOM: realistic Refresh/Retry clicks preserve manual input state, avoid stranded focus, and never steal active typing focus", async () => {
  await withDomHarness(async ({ document, root, MiniEvent }) => {
    const responses = [deferred(), deferred(), deferred(), deferred()];
    let sessionFetchCount = 0;

    await withMockFetch(
      async (url) => {
        if (url === "/api/v1/capabilities") {
          return jsonResponse(200, CAPABILITIES_WITH_LIST);
        }
        if (url === "/api/v1/sessions") {
          const idx = sessionFetchCount;
          sessionFetchCount += 1;
          return responses[idx].promise;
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
        const headerRefreshBtn = root.querySelector(".overview-header [data-action='refresh']");
        assert.ok(manualInput !== null, "expected manual session input to mount");
        assert.ok(headerRefreshBtn !== null, "expected Refresh list button");

        manualInput.focus();
        manualInput.value = "sess-manual-42";
        manualInput.setSelectionRange(5, 11);

        const assertManualInputValuePreserved = (phase) => {
          assert.equal(root.querySelector("#merry-open-session-input"), manualInput, `${phase}: input node must not be recreated`);
          assert.equal(manualInput.isConnected, true, `${phase}: input must stay connected`);
          assert.equal(manualInput.value, "sess-manual-42", `${phase}: typed value must be preserved`);
          assert.equal(manualInput.selectionStart, 5, `${phase}: selectionStart must be preserved`);
          assert.equal(manualInput.selectionEnd, 11, `${phase}: selectionEnd must be preserved`);
        };

        // 1. Background initial load -> HTTP 500 while user is actively typing in manual input.
        const initialLoad = loadCapabilities();
        assertManualInputValuePreserved("during initial loading");
        assert.equal(document.activeElement, manualInput, "initial loading must not steal typing focus");
        assert.equal(headerRefreshBtn.disabled, true);
        assert.match(root.querySelector("[data-region='directory-body']")?.textContent ?? "", /Loading sessions\.\.\./);

        responses[0].resolve(jsonResponse(500, { code: "internal_error", message: "boom-1" }));
        await initialLoad;
        assertManualInputValuePreserved("after initial HTTP 500");
        assert.equal(document.activeElement, manualInput, "HTTP 500 settlement must not steal typing focus");
        assert.equal(headerRefreshBtn.disabled, false);

        // 2. Realistic pointer click on Retry -> fails again with HTTP 500 -> focus restores to new Retry button (not stranded on body).
        const firstRetryBtn = root.querySelector("[role='alert'] [data-action='refresh']");
        assert.ok(firstRetryBtn !== null, "expected Retry button inside role=alert");
        firstRetryBtn.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 1);
        assertManualInputValuePreserved("while Retry #1 is in flight");

        const retryingBtn = root.querySelector("[role='alert'] [data-action='refresh']");
        assert.equal(retryingBtn?.disabled, true);
        assert.equal(retryingBtn?.textContent, "Retrying...");
        retryingBtn?.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 1, "disabled Retrying button must suppress duplicate click");

        responses[1].resolve(jsonResponse(500, { code: "internal_error", message: "boom-2" }));
        await pendingLoad;
        assertManualInputValuePreserved("after failed Retry #1");
        const secondRetryBtn = root.querySelector("[role='alert'] [data-action='refresh']");
        assert.ok(secondRetryBtn !== null && !secondRetryBtn.disabled);
        assert.equal(
          document.activeElement,
          secondRetryBtn,
          "after Retry fails again, focus must restore to the new enabled Retry button instead of dropping to body",
        );

        // 3. Realistic pointer click on Retry #2, then user resumes typing in manual input while in-flight -> recovery must NOT steal focus!
        secondRetryBtn.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 2);
        manualInput.focus();
        assert.equal(document.activeElement, manualInput);

        responses[2].resolve(jsonResponse(200, { sessions: [SAMPLE_SESSION] }));
        await pendingLoad;
        assertManualInputValuePreserved("after HTTP 200 recovery while typing");
        assert.equal(
          document.activeElement,
          manualInput,
          "recovery must never steal focus when user returned to manual session input",
        );
        assert.equal(root.querySelector("[role='alert']"), null, "error banner must clear after recovery");
        assert.match(root.querySelector(".session-card")?.textContent ?? "", /sess-recovered/);

        // 4. Realistic pointer click on Refresh list -> temporarily disables button, then restores focus to Refresh list on completion.
        headerRefreshBtn.click();
        assert.equal(dispatched.filter((a) => a.type === "refresh").length, 3);
        assert.equal(headerRefreshBtn.disabled, true);
        assertManualInputValuePreserved("while Refresh list is in flight");

        responses[3].resolve(jsonResponse(200, { sessions: [SAMPLE_SESSION] }));
        await pendingLoad;
        assertManualInputValuePreserved("after Refresh list completes");
        assert.equal(headerRefreshBtn.disabled, false);
        assert.equal(
          document.activeElement,
          headerRefreshBtn,
          "focus must restore to Refresh list button after re-enabling instead of remaining blurred on body",
        );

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
