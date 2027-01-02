import {
  decodeAgentTree,
  decodeCapabilities,
  decodeEvent,
  decodeSessionList,
  decodeSnapshot,
  decodeWebToolOutput,
  type Capabilities,
  type SessionSummary,
  type TrajectoryEvent,
  type TrajectoryRecord,
  type TrajectorySnapshot,
  type WebAgentTree,
  type WebToolOutput,
} from "../trajectory-contract.js";
import { compareRecords, isConversationMessage } from "../trajectory-message-model.js";
import { DEFAULT_AGENT_COMMS_FILTER } from "./agent-comms-model.js";
import { exportTrajectoryMarkdown, serializeSnapshotJson } from "./export-model.js";
import { DEFAULT_FILTER } from "./filter-model.js";
import type { AppRoute, ThemeMode, ToolOutputFetchState, ViewState } from "./types.js";
import { DEFAULT_URL_DEFAULTS, type UrlStatePatch } from "./url-state.js";

const THEME_STORAGE_KEY = "merry.web.theme";
const SPLIT_STORAGE_KEY = "merry.web.inspectorSplit";

export interface ParsedAppRoute {
  readonly route: AppRoute;
  readonly sessionId: string | null;
  readonly agentId: string | null;
}

export interface PrefetchSnapshotsOptions {
  readonly concurrency?: number;
  readonly maxAgents?: number;
  readonly isStale?: () => boolean;
  readonly onSnapshot?: (agentId: string, snapshot: TrajectorySnapshot) => void;
}

/** Parses SPA route pathnames for session directory, root trajectory, and subagent trajectory views. */
export function parseAppRoute(pathname: string): ParsedAppRoute {
  const agentMatch = /^\/app\/sessions\/([^/]+)\/agents\/([^/]+)\/trajectory\/?$/.exec(pathname);
  if (agentMatch?.[1] !== undefined && agentMatch[2] !== undefined) {
    return {
      route: "session",
      sessionId: safeDecodeSegment(agentMatch[1]),
      agentId: safeDecodeSegment(agentMatch[2]),
    };
  }
  const sessionMatch = /^\/app\/sessions\/([^/]+)\/trajectory\/?$/.exec(pathname);
  if (sessionMatch?.[1] !== undefined) {
    return {
      route: "session",
      sessionId: safeDecodeSegment(sessionMatch[1]),
      agentId: null,
    };
  }
  return { route: "directory", sessionId: null, agentId: null };
}

/** Builds the canonical SPA pathname for either the root session or a descendant subagent. */
export function buildTrajectoryRoutePath(sessionId: string, agentId: string | null): string {
  const encodedSession = encodeURIComponent(sessionId);
  return agentId === null
    ? `/app/sessions/${encodedSession}/trajectory`
    : `/app/sessions/${encodedSession}/agents/${encodeURIComponent(agentId)}/trajectory`;
}

/** Builds the JSON snapshot API URL for root or a subagent. */
export function buildTrajectoryApiUrl(sessionId: string, agentId: string | null): string {
  const base = `/api/v1/sessions/${encodeURIComponent(sessionId)}`;
  return agentId === null
    ? `${base}/trajectory`
    : `${base}/agents/${encodeURIComponent(agentId)}/trajectory`;
}

/** Builds the SSE event stream API URL for root or a subagent. */
export function buildEventsApiUrl(sessionId: string, agentId: string | null): string {
  const base = `/api/v1/sessions/${encodeURIComponent(sessionId)}`;
  return agentId === null
    ? `${base}/events`
    : `${base}/agents/${encodeURIComponent(agentId)}/events`;
}

/** Builds the bounded tool output API URL (JSON or raw download) for root or a subagent. */
export function buildToolOutputApiUrl(
  sessionId: string,
  agentId: string | null,
  callId: string,
  download = false,
): string {
  const base = `/api/v1/sessions/${encodeURIComponent(sessionId)}`;
  const prefix = agentId === null ? base : `${base}/agents/${encodeURIComponent(agentId)}`;
  return `${prefix}/tool-calls/${encodeURIComponent(callId)}/output${download ? "?download=1" : ""}`;
}

/** Builds the hierarchical agent tree API URL for a session. */
export function buildAgentTreeApiUrl(sessionId: string): string {
  return `/api/v1/sessions/${encodeURIComponent(sessionId)}/agents`;
}

export interface CapabilitiesAndSessionsResult {
  readonly capabilities: Capabilities | null;
  readonly sessions: readonly SessionSummary[] | null;
  readonly sessionsError: string | null;
}

/** Fetches optional `/api/v1/capabilities` and `/api/v1/sessions` metadata. */
export async function fetchCapabilitiesAndSessions(): Promise<CapabilitiesAndSessionsResult> {
  let capResp: Response;
  try {
    capResp = await fetch("/api/v1/capabilities", { headers: { Accept: "application/json" } });
  } catch (error: unknown) {
    return {
      capabilities: null,
      sessions: null,
      sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
    };
  }
  if (capResp.status !== 200) {
    if (capResp.status === 404 || capResp.status === 501) {
      return { capabilities: null, sessions: null, sessionsError: null };
    }
    return {
      capabilities: null,
      sessions: null,
      sessionsError: `Failed to load sessions (HTTP ${capResp.status})`,
    };
  }
  let capabilities: Capabilities;
  try {
    capabilities = decodeCapabilities(await capResp.json());
  } catch (error: unknown) {
    return {
      capabilities: null,
      sessions: null,
      sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
    };
  }
  if (!capabilities.session_list) {
    return { capabilities, sessions: null, sessionsError: null };
  }
  let sessResp: Response;
  try {
    sessResp = await fetch("/api/v1/sessions", { headers: { Accept: "application/json" } });
  } catch (error: unknown) {
    return {
      capabilities,
      sessions: null,
      sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
    };
  }
  if (sessResp.status !== 200) {
    return {
      capabilities,
      sessions: null,
      sessionsError: `Failed to load sessions (HTTP ${sessResp.status})`,
    };
  }
  try {
    const sessions = decodeSessionList(await sessResp.json());
    return { capabilities, sessions, sessionsError: null };
  } catch (error: unknown) {
    return {
      capabilities,
      sessions: null,
      sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
    };
  }
}

/** Applies a `/api/v1/capabilities` and `/api/v1/sessions` fetch outcome to `ViewState`. */
export function applyCapabilitiesAndSessionsResult(
  state: ViewState,
  result: CapabilitiesAndSessionsResult,
): ViewState {
  if (result.sessionsError !== null) {
    return {
      ...state,
      ...(result.capabilities !== null ? { capabilities: result.capabilities } : {}),
      sessionsError: result.sessionsError,
      sessionsLoading: false,
    };
  }
  return {
    ...state,
    capabilities: result.capabilities,
    sessions: result.sessions ?? [],
    sessionsError: null,
    sessionsLoading: false,
  };
}

/** Creates a generation-guarded loader for `/api/v1/capabilities` and `/api/v1/sessions`. */
export function createCapabilitiesLoader(hooks: {
  readonly getState: () => ViewState;
  readonly setState: (next: ViewState) => void;
  readonly render: () => void;
  readonly fetchMetadata?: () => Promise<CapabilitiesAndSessionsResult>;
}): () => Promise<void> {
  let generation = 0;
  const load = hooks.fetchMetadata ?? fetchCapabilitiesAndSessions;

  return async (): Promise<void> => {
    const current = ++generation;
    hooks.setState({ ...hooks.getState(), sessionsLoading: true });
    hooks.render();
    try {
      const result = await load();
      if (current !== generation) {
        return;
      }
      hooks.setState(applyCapabilitiesAndSessionsResult(hooks.getState(), result));
    } catch (error: unknown) {
      if (current !== generation) {
        return;
      }
      hooks.setState(
        applyCapabilitiesAndSessionsResult(hooks.getState(), {
          capabilities: null,
          sessions: null,
          sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
        }),
      );
    }
    hooks.render();
  };
}

/** Fetches and strictly decodes the multi-level subagent tree for a session. */
export async function fetchAgentTree(sessionId: string): Promise<WebAgentTree> {
  const response = await fetch(buildAgentTreeApiUrl(sessionId), {
    headers: { Accept: "application/json" },
  });
  if (!response.ok) {
    throw new Error(`Agent tree request failed with HTTP ${response.status}`);
  }
  return decodeAgentTree(await response.json());
}

/** Fetches and strictly decodes a root or subagent trajectory snapshot. */
export async function fetchTrajectorySnapshot(
  sessionId: string,
  agentId: string | null,
): Promise<TrajectorySnapshot> {
  const response = await fetch(buildTrajectoryApiUrl(sessionId, agentId), {
    headers: { Accept: "application/json" },
  });
  if (!response.ok) {
    throw new Error(`Trajectory request failed with HTTP ${response.status}`);
  }
  return decodeSnapshot(await response.json());
}

/** Fetches and strictly decodes a bounded full tool output for root or a subagent. */
export async function fetchFullToolOutputPayload(
  sessionId: string,
  agentId: string | null,
  toolCallId: string,
): Promise<WebToolOutput> {
  const response = await fetch(buildToolOutputApiUrl(sessionId, agentId, toolCallId, false), {
    headers: { Accept: "application/json" },
  });
  if (!response.ok) {
    throw new Error(`Tool output request failed with HTTP ${response.status}`);
  }
  return decodeWebToolOutput(await response.json());
}

/**
 * Prefetches child/descendant snapshots with bounded concurrency and cap so
 * cross-level inter-agent communications populate without flooding the local server.
 */
export async function fetchChildSnapshotsBounded(
  sessionId: string,
  agentIds: readonly string[],
  options: PrefetchSnapshotsOptions = {},
): Promise<ReadonlyMap<string, TrajectorySnapshot>> {
  const maxAgents = Math.max(0, options.maxAgents ?? 24);
  const concurrency = Math.max(1, options.concurrency ?? 4);
  const queue = agentIds.slice(0, maxAgents);
  const loaded = new Map<string, TrajectorySnapshot>();
  let cursor = 0;

  const worker = async (): Promise<void> => {
    while (cursor < queue.length) {
      if (options.isStale?.() === true) {
        return;
      }
      const agentId = queue[cursor];
      cursor += 1;
      if (agentId === undefined) {
        return;
      }
      try {
        const snapshot = await fetchTrajectorySnapshot(sessionId, agentId);
        if (options.isStale?.() === true) {
          return;
        }
        loaded.set(agentId, snapshot);
        options.onSnapshot?.(agentId, snapshot);
      } catch {
        // Individual unavailable/cold-ephemeral agents should not block sibling snapshots.
      }
    }
  };

  await Promise.all(Array.from({ length: Math.min(concurrency, queue.length) }, () => worker()));
  return loaded;
}

/** Copies text via Clipboard API with a safe DOM fallback. Returns whether copying succeeded. */
export async function writeClipboardText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard !== undefined) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall through to execCommand fallback.
  }
  try {
    const textarea = document.createElement("textarea");
    textarea.value = text;
    textarea.setAttribute("readonly", "true");
    textarea.style.position = "fixed";
    textarea.style.opacity = "0";
    document.body.appendChild(textarea);
    textarea.select();
    document.execCommand("copy");
    textarea.remove();
    return true;
  } catch {
    return false;
  }
}

/** Triggers a client-side file download from an in-memory string payload. */
export function triggerFileDownload(content: string, filename: string, mimeType: string): void {
  const blob = new Blob([content], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.click();
  URL.revokeObjectURL(url);
}

/** Applies light/dark/system theme attribute to `<html>`. */
export function applyDocumentTheme(theme: ThemeMode): void {
  if (theme === "system") {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = theme;
  }
}

export function loadStoredTheme(): ThemeMode {
  const stored = readStorage(THEME_STORAGE_KEY);
  return stored === "light" || stored === "dark" || stored === "system" ? stored : "system";
}

export function saveStoredTheme(theme: ThemeMode): void {
  writeStorage(THEME_STORAGE_KEY, theme);
}

export function loadStoredSplitPercent(): number {
  const raw = readStorage(SPLIT_STORAGE_KEY);
  const parsed = raw === null ? Number.NaN : Number.parseInt(raw, 10);
  return Number.isFinite(parsed) ? Math.min(68, Math.max(26, parsed)) : 44;
}

export function saveStoredSplitPercent(percent: number): void {
  writeStorage(SPLIT_STORAGE_KEY, String(percent));
}

export function sanitizeFilename(raw: string): string {
  return raw.replace(/[^A-Za-z0-9._-]/g, "_") || "session";
}

export function errorMessageFor(error: unknown): string {
  const message = error instanceof Error ? error.message.trim() : "";
  return message.length > 0 ? message : "The local Web service returned an unknown error";
}

export function isResyncErrorPayload(value: unknown): boolean {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    && (value as { readonly code?: unknown }).code === "resync_required";
}

export function matchesViewport(query: string): boolean {
  return typeof window.matchMedia === "function" && window.matchMedia(query).matches;
}

/** Creates the initial application `ViewState` from the parsed route and URL patch. */
export function createInitialViewState(
  route: ParsedAppRoute,
  urlPatch: UrlStatePatch,
  initialVisibleLimit: number,
): ViewState {
  return {
    route: route.route,
    sessionId: route.sessionId,
    snapshot: null,
    sessions: [],
    sessionsError: null,
    sessionsLoading: false,
    capabilities: null,
    selectedRecordId: urlPatch.selectedRecordId ?? null,
    connection: "connecting",
    errorMessage: null,
    mode: urlPatch.mode ?? DEFAULT_URL_DEFAULTS.mode,
    density: urlPatch.density ?? DEFAULT_URL_DEFAULTS.density,
    theme: loadStoredTheme(),
    timelineScale: urlPatch.timelineScale ?? DEFAULT_URL_DEFAULTS.timelineScale,
    timelineCollapsed: false,
    inspectorTab: urlPatch.inspectorTab ?? DEFAULT_URL_DEFAULTS.inspectorTab,
    filter: { ...DEFAULT_FILTER, ...(urlPatch.filter ?? {}) },
    followLive: true,
    unreadCount: 0,
    collapsedTurns: new Set<string>(),
    inspectorWide: false,
    inspectorSplitPercent: loadStoredSplitPercent(),
    inspectorDrawerOpen: false,
    activeModal: null,
    promptQuery: "",
    toolCatalogQuery: "",
    renderModeByRecord: new Map(),
    jsonModeByRecord: new Map(),
    toolOutputs: new Map(),
    visibleLimit: initialVisibleLimit,
    toastMessage: null,
    activeAgentId: route.agentId,
    agentTree: null,
    agentTreeLoading: false,
    agentTreeError: null,
    agentSidebarCollapsed: false,
    agentDrawerOpen: false,
    agentTreeQuery: "",
    collapsedAgentIds: new Set<string>(),
    workspaceTab: "trajectory",
    commsSnapshots: new Map<string, TrajectorySnapshot>(),
    commsLoading: false,
    commsFilter: DEFAULT_AGENT_COMMS_FILTER,
    selectedCommEdgeId: null,
    commsViewMode: "split",
  };
}

/** Opens a typed SSE `EventSource` stream for root or subagent trajectory updates. */
export function openTrajectoryEventStream(
  sessionId: string,
  agentId: string | null,
  handlers: {
    readonly isStale: () => boolean;
    readonly onEvent: (event: TrajectoryEvent) => void;
    readonly onResync: () => void;
    readonly onError: (message: string) => void;
    readonly onOpen: () => void;
  },
): EventSource {
  const source = new EventSource(buildEventsApiUrl(sessionId, agentId));
  source.addEventListener("trajectory", (event: Event) => {
    if (handlers.isStale() || !(event instanceof MessageEvent)) {
      return;
    }
    try {
      handlers.onEvent(decodeEvent(JSON.parse(event.data)));
    } catch (error: unknown) {
      handlers.onError(errorMessageFor(error));
    }
  });
  source.addEventListener("error", (event: Event) => {
    if (handlers.isStale()) {
      return;
    }
    if (event instanceof MessageEvent) {
      try {
        if (isResyncErrorPayload(JSON.parse(event.data))) {
          handlers.onResync();
          return;
        }
      } catch {
        // Non-JSON or transport error falls through to reconnect banner.
      }
    }
    handlers.onError("Live event stream interrupted. Reconnect to resume updates.");
  });
  source.addEventListener("open", () => {
    if (!handlers.isStale()) {
      handlers.onOpen();
    }
  });
  return source;
}

/** Exports the active trajectory snapshot as a downloaded JSON or Markdown file. */
export function exportTrajectoryFile(
  snapshot: TrajectorySnapshot,
  activeAgentId: string | null,
  toolOutputs: ReadonlyMap<string, ToolOutputFetchState>,
  format: "json" | "markdown",
): string {
  const suffix = activeAgentId ? `-${sanitizeFilename(activeAgentId)}` : "";
  const stem = `merry-${sanitizeFilename(snapshot.session_id)}${suffix}`;
  if (format === "json") {
    triggerFileDownload(
      serializeSnapshotJson(snapshot, { pretty: true }),
      `${stem}.json`,
      "application/json;charset=utf-8",
    );
    return "Exported trajectory JSON";
  }
  const loadedOutputs = new Map<string, WebToolOutput>();
  for (const [callId, entry] of toolOutputs.entries()) {
    if (entry.status === "loaded") {
      loadedOutputs.set(callId, entry.output);
    }
  }
  triggerFileDownload(
    exportTrajectoryMarkdown(snapshot, { includePrompt: true, toolOutputs: loadedOutputs }),
    `${stem}.md`,
    "text/markdown;charset=utf-8",
  );
  return "Exported trajectory Markdown";
}

/** Picks the best initial record ID to select in a trajectory snapshot. */
export function firstTrajectoryRecordId(records: readonly TrajectoryRecord[]): string | null {
  const ordered = [...records].sort(compareRecords);
  return (ordered.find(isConversationMessage) ?? ordered[0])?.id ?? null;
}

/** Pure state patch for session-scoped agent/comms reset when switching sessions or directory. */
export function emptyAgentSessionPatch(): Partial<ViewState> {
  return {
    activeAgentId: null,
    agentTree: null,
    agentTreeError: null,
    agentTreeQuery: "",
    collapsedAgentIds: new Set<string>(),
    workspaceTab: "trajectory",
    commsSnapshots: new Map<string, TrajectorySnapshot>(),
    commsFilter: DEFAULT_AGENT_COMMS_FILTER,
    selectedCommEdgeId: null,
    selectedRecordId: null,
    activeModal: null,
    inspectorDrawerOpen: false,
    agentDrawerOpen: false,
    unreadCount: 0,
  };
}

/** Pure selection index resolution for relative stepping, boundaries, turn jumps, and error jumps. */
export function resolveAdjacentRecordId(
  records: readonly string[],
  currentId: string | null,
  delta: number,
  wrap: boolean,
): string | null {
  if (records.length === 0) {
    return null;
  }
  const currentIdx = currentId === null ? -1 : records.indexOf(currentId);
  const nextIdx = currentIdx === -1
    ? (delta >= 0 ? 0 : records.length - 1)
    : wrap
      ? ((currentIdx + delta) % records.length + records.length) % records.length
      : Math.min(records.length - 1, Math.max(0, currentIdx + delta));
  return records[nextIdx] ?? null;
}

/** Pure reducer applying a single `TrajectoryEvent` onto an active snapshot. */
export function reduceTrajectoryEvent(
  current: TrajectorySnapshot | null,
  event: TrajectoryEvent,
): {
  readonly nextSnapshot: TrajectorySnapshot | null;
  readonly closed: boolean;
  readonly insertedRecord: TrajectoryRecord | null;
  readonly upsertedRecord: TrajectoryRecord | null;
} {
  if (event.type === "snapshot") {
    return {
      nextSnapshot: event.snapshot,
      closed: event.snapshot.closed,
      insertedRecord: null,
      upsertedRecord: null,
    };
  }
  if (current === null) {
    return { nextSnapshot: null, closed: false, insertedRecord: null, upsertedRecord: null };
  }
  if (event.type === "session_closed") {
    return {
      nextSnapshot: { ...current, revision: event.revision, latest_sequence: event.latest_sequence, closed: true },
      closed: true,
      insertedRecord: null,
      upsertedRecord: null,
    };
  }
  if (event.revision <= current.revision) {
    return { nextSnapshot: null, closed: false, insertedRecord: null, upsertedRecord: null };
  }
  if (event.type === "prompt_updated") {
    return {
      nextSnapshot: { ...current, revision: event.revision, latest_sequence: event.latest_sequence, prompt: event.prompt },
      closed: false,
      insertedRecord: null,
      upsertedRecord: null,
    };
  }
  const existed = current.records.some((record) => record.id === event.record.id);
  const nextRecords = [
    ...current.records.filter((record) => record.id !== event.record.id),
    event.record,
  ].sort(compareRecords);
  return {
    nextSnapshot: { ...current, revision: event.revision, latest_sequence: event.latest_sequence, records: nextRecords },
    closed: false,
    insertedRecord: existed ? null : event.record,
    upsertedRecord: event.record,
  };
}

function readStorage(key: string): string | null {
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function writeStorage(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Ignore storage quota or private-mode restrictions.
  }
}

function safeDecodeSegment(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}
