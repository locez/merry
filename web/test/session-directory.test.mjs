import assert from "node:assert/strict";
import test from "node:test";
import {
  applyCapabilitiesAndSessionsResult,
  createInitialViewState,
  fetchCapabilitiesAndSessions,
} from "../dist/model/api-client.js";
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

test("preserves unsupported directory fallback when session_list is false or capabilities returns 404, but surfaces 500", async () => {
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

  await withMockFetch(
    async () => new Response("Not Found", { status: 404 }),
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
