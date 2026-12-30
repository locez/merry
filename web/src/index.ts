import {
  exportTrajectoryMarkdown,
  serializeSnapshotJson,
} from "./model/export-model.js";
import {
  DEFAULT_FILTER,
  createDerivedTrajectoryCache,
} from "./model/filter-model.js";
import {
  THEME_MODES,
  type AppRoute,
  type DerivedTrajectory,
  type FilterState,
  type ThemeMode,
  type ViewAction,
  type ViewState,
  type WebToolOutput,
} from "./model/types.js";
import {
  DEFAULT_URL_DEFAULTS,
  buildRecordPermalink,
  parseUrlState,
  serializeUrlState,
} from "./model/url-state.js";
import {
  decodeCapabilities,
  decodeEvent,
  decodeSessionList,
  decodeSnapshot,
  decodeWebToolOutput,
  type TrajectoryEvent,
  type TrajectoryRecord,
} from "./trajectory-contract.js";
import { compareRecords, isConversationMessage } from "./trajectory-message-model.js";
import { createTrajectoryView } from "./trajectory-view.js";
import { fromDomKeyboardEvent, resolveKeyboardAction } from "./views/keyboard.js";

const THEME_STORAGE_KEY = "merry.web.theme";
const SPLIT_STORAGE_KEY = "merry.web.inspectorSplit";
const INITIAL_VISIBLE_LIMIT = 120;
const LOAD_MORE_STEP = 160;
const TOAST_DURATION_MS = 2400;

const appRootElement = document.querySelector<HTMLElement>("#app");
if (appRootElement === null) {
  throw new Error("Merry Web root is missing");
}

const initialRoute = parseRoute(window.location.pathname);
const initialUrlPatch = parseUrlState(window.location.search, window.location.hash);

let state: ViewState = {
  route: initialRoute.route,
  sessionId: initialRoute.sessionId,
  snapshot: null,
  sessions: [],
  capabilities: null,
  selectedRecordId: initialUrlPatch.selectedRecordId ?? null,
  connection: "connecting",
  errorMessage: null,
  mode: initialUrlPatch.mode ?? DEFAULT_URL_DEFAULTS.mode,
  density: initialUrlPatch.density ?? DEFAULT_URL_DEFAULTS.density,
  theme: loadStoredTheme(),
  timelineScale: initialUrlPatch.timelineScale ?? DEFAULT_URL_DEFAULTS.timelineScale,
  timelineCollapsed: false,
  inspectorTab: initialUrlPatch.inspectorTab ?? DEFAULT_URL_DEFAULTS.inspectorTab,
  filter: { ...DEFAULT_FILTER, ...(initialUrlPatch.filter ?? {}) },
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
  visibleLimit: INITIAL_VISIBLE_LIMIT,
  toastMessage: null,
};

let eventSource: EventSource | null = null;
let loadGeneration = 0;
let toastTimer: number | null = null;
let latestDerived: DerivedTrajectory | null = null;
let pendingInitialScrollId: string | null = initialUrlPatch.selectedRecordId ?? null;

const derivedCache = createDerivedTrajectoryCache();
const view = createTrajectoryView(appRootElement, dispatch);

applyTheme(state.theme);
bindGlobalListeners();
render();
void bootstrap();

async function bootstrap(): Promise<void> {
  await loadCapabilitiesAndSessions();
  if (state.route === "session" && state.sessionId !== null) {
    await loadTrajectory({ background: false });
  } else {
    render();
  }
}

async function loadCapabilitiesAndSessions(): Promise<void> {
  try {
    const capResp = await fetch("/api/v1/capabilities", { headers: { Accept: "application/json" } });
    if (capResp.ok) {
      const capabilities = decodeCapabilities(await capResp.json());
      state = { ...state, capabilities };
      if (capabilities.session_list) {
        const sessResp = await fetch("/api/v1/sessions", { headers: { Accept: "application/json" } });
        if (sessResp.ok) {
          state = { ...state, sessions: decodeSessionList(await sessResp.json()) };
        }
      }
    }
  } catch {
    // Capabilities and session directory are optional progressive enhancements.
  }
  render();
}

async function loadTrajectory(options: { readonly background: boolean }): Promise<void> {
  const sessionId = state.sessionId;
  if (sessionId === null) {
    return;
  }
  const generation = ++loadGeneration;
  closeEventSource();

  state = options.background && state.snapshot !== null
    ? { ...state, connection: "resyncing", errorMessage: null }
    : {
        ...state,
        connection: "connecting",
        errorMessage: null,
        snapshot: null,
        unreadCount: 0,
        toolOutputs: new Map(),
        visibleLimit: INITIAL_VISIBLE_LIMIT,
      };
  render();

  try {
    const response = await fetch(
      `/api/v1/sessions/${encodeURIComponent(sessionId)}/trajectory`,
      { headers: { Accept: "application/json" } },
    );
    if (generation !== loadGeneration) {
      return;
    }
    if (!response.ok) {
      throw new Error(`Trajectory request failed with HTTP ${response.status}`);
    }
    const snapshot = decodeSnapshot(await response.json());
    const validSelected = state.selectedRecordId !== null
      && snapshot.records.some((record) => record.id === state.selectedRecordId)
      ? state.selectedRecordId
      : firstRecordId(snapshot.records);

    state = {
      ...state,
      snapshot,
      selectedRecordId: validSelected,
      connection: snapshot.closed ? "closed" : "live",
      errorMessage: null,
      followLive: !snapshot.closed && state.followLive,
      unreadCount: 0,
    };
    if (validSelected !== null) {
      ensureRecordVisible(validSelected);
    }
    syncUrl();
    render();

    if (pendingInitialScrollId !== null && pendingInitialScrollId === validSelected) {
      const targetId = pendingInitialScrollId;
      pendingInitialScrollId = null;
      window.requestAnimationFrame(() => view.scrollRecordIntoView(targetId));
    }
    if (!snapshot.closed) {
      subscribe(sessionId, generation);
    }
  } catch (error: unknown) {
    if (generation === loadGeneration) {
      state = { ...state, connection: "error", errorMessage: messageFor(error) };
      render();
    }
  }
}

function subscribe(sessionId: string, generation: number): void {
  closeEventSource();
  const source = new EventSource(`/api/v1/sessions/${encodeURIComponent(sessionId)}/events`);
  eventSource = source;

  source.addEventListener("trajectory", (event: Event) => {
    if (generation !== loadGeneration || !(event instanceof MessageEvent)) {
      return;
    }
    try {
      applyEvent(decodeEvent(JSON.parse(event.data)));
    } catch (error: unknown) {
      closeEventSource();
      state = { ...state, connection: "error", errorMessage: messageFor(error) };
      render();
    }
  });

  source.addEventListener("error", (event: Event) => {
    if (generation !== loadGeneration) {
      return;
    }
    if (event instanceof MessageEvent) {
      try {
        if (isResyncError(JSON.parse(event.data))) {
          closeEventSource();
          void loadTrajectory({ background: true });
          return;
        }
      } catch {
        // Non-JSON or transport error falls through to reconnect banner.
      }
    }
    if (state.connection !== "closed" && state.connection !== "resyncing") {
      state = {
        ...state,
        connection: "error",
        errorMessage: "Live event stream interrupted. Reconnect to resume updates.",
      };
      render();
    }
  });

  source.addEventListener("open", () => {
    if (generation === loadGeneration && state.connection !== "closed") {
      state = { ...state, connection: "live", errorMessage: null };
      render();
    }
  });
}

function applyEvent(event: TrajectoryEvent): void {
  if (event.type === "snapshot") {
    const selected = state.selectedRecordId !== null
      && event.snapshot.records.some((record) => record.id === state.selectedRecordId)
      ? state.selectedRecordId
      : firstRecordId(event.snapshot.records);
    state = {
      ...state,
      snapshot: event.snapshot,
      selectedRecordId: selected,
      connection: event.snapshot.closed ? "closed" : "live",
      errorMessage: null,
    };
    if (event.snapshot.closed) {
      closeEventSource();
    }
    render();
    return;
  }

  if (state.snapshot === null) {
    return;
  }

  if (event.type === "session_closed") {
    closeEventSource();
    state = {
      ...state,
      connection: "closed",
      followLive: false,
      snapshot: {
        ...state.snapshot,
        revision: event.revision,
        latest_sequence: event.latest_sequence,
        closed: true,
      },
    };
    render();
    view.announce("Session closed.");
    return;
  }

  if (event.revision <= state.snapshot.revision) {
    return;
  }

  if (event.type === "prompt_updated") {
    state = {
      ...state,
      snapshot: {
        ...state.snapshot,
        revision: event.revision,
        latest_sequence: event.latest_sequence,
        prompt: event.prompt,
      },
    };
    render();
    return;
  }

  const existed = state.snapshot.records.some((record) => record.id === event.record.id);
  const nextRecords = [
    ...state.snapshot.records.filter((record) => record.id !== event.record.id),
    event.record,
  ].sort(compareRecords);
  const shouldFollow = state.followLive && view.isNearBottom();

  state = {
    ...state,
    snapshot: {
      ...state.snapshot,
      revision: event.revision,
      latest_sequence: event.latest_sequence,
      records: nextRecords,
    },
    selectedRecordId: state.selectedRecordId ?? event.record.id,
    followLive: shouldFollow,
    unreadCount: shouldFollow ? 0 : existed ? state.unreadCount : state.unreadCount + 1,
    visibleLimit: shouldFollow ? Math.max(state.visibleLimit, nextRecords.length) : state.visibleLimit,
  };
  render();

  if (shouldFollow && !existed) {
    window.requestAnimationFrame(() => view.scrollLedgerToBottom());
  }
}

function updateState(patch: Partial<ViewState>, sync = false): void {
  state = { ...state, ...patch };
  if (sync) {
    syncUrl();
  }
  render();
}

function updateFilter(patch: Partial<FilterState>): void {
  updateState({ filter: { ...state.filter, ...patch } }, true);
}

function dispatch(action: ViewAction): void {
  switch (action.type) {
    case "refresh":
      void loadCapabilitiesAndSessions();
      if (state.route === "session") {
        void loadTrajectory({ background: state.snapshot !== null });
      }
      return;
    case "navigate_directory":
      closeEventSource();
      window.history.pushState({}, "", "/app");
      updateState({
        route: "directory",
        sessionId: null,
        snapshot: null,
        selectedRecordId: null,
        activeModal: null,
        inspectorDrawerOpen: false,
        unreadCount: 0,
      });
      void loadCapabilitiesAndSessions();
      return;
    case "navigate_session": {
      const targetId = action.sessionId.trim();
      if (targetId.length === 0) {
        return;
      }
      const nextPath = `/app/sessions/${encodeURIComponent(targetId)}/trajectory`;
      if (window.location.pathname !== nextPath) {
        window.history.pushState({}, "", nextPath);
      }
      state = {
        ...state,
        route: "session",
        sessionId: targetId,
        selectedRecordId: null,
        activeModal: null,
        inspectorDrawerOpen: false,
        filter: DEFAULT_FILTER,
        collapsedTurns: new Set<string>(),
        unreadCount: 0,
        followLive: true,
      };
      void loadTrajectory({ background: false });
      return;
    }
    case "select":
      selectRecord(action.recordId, action.focusLedger, action.openDrawer ?? false);
      return;
    case "select_relative":
      stepSelection(action.delta);
      return;
    case "select_boundary":
      selectBoundary(action.edge);
      return;
    case "jump_turn":
      jumpTurn(action.direction);
      return;
    case "jump_error":
      jumpError(action.direction);
      return;
    case "clear_selection":
      updateState({ selectedRecordId: null, inspectorDrawerOpen: false }, true);
      return;
    case "set_mode":
      updateState({ mode: action.mode }, true);
      return;
    case "set_density":
      updateState({ density: action.density }, true);
      return;
    case "set_theme":
      applyTheme(action.theme);
      storeValue(THEME_STORAGE_KEY, action.theme);
      updateState({ theme: action.theme });
      return;
    case "cycle_theme": {
      const nextTheme = THEME_MODES[(THEME_MODES.indexOf(state.theme) + 1) % THEME_MODES.length] ?? "system";
      dispatch({ type: "set_theme", theme: nextTheme });
      showToast(`Theme: ${nextTheme}`);
      return;
    }
    case "set_timeline_scale":
      updateState({ timelineScale: action.scale }, true);
      return;
    case "toggle_timeline":
      updateState({ timelineCollapsed: !state.timelineCollapsed });
      return;
    case "set_tab":
      updateState({ inspectorTab: action.tab }, true);
      return;
    case "set_query":
      updateFilter({ query: action.query });
      return;
    case "toggle_lane":
      updateFilter({ lanes: toggleArrayItem(state.filter.lanes, action.lane) });
      return;
    case "toggle_status":
      updateFilter({ statuses: toggleArrayItem(state.filter.statuses, action.status) });
      return;
    case "toggle_kind":
      updateFilter({ kinds: toggleArrayItem(state.filter.kinds, action.kind) });
      return;
    case "set_tool_filter":
      updateFilter({ toolName: action.toolName });
      return;
    case "toggle_errors_only":
      updateFilter({ errorsOnly: !state.filter.errorsOnly });
      return;
    case "reset_filters":
      updateState({ filter: DEFAULT_FILTER }, true);
      return;
    case "toggle_turn_collapsed": {
      const next = new Set(state.collapsedTurns);
      if (next.has(action.turnKey)) {
        next.delete(action.turnKey);
      } else {
        next.add(action.turnKey);
      }
      updateState({ collapsedTurns: next });
      return;
    }
    case "set_all_turns_collapsed": {
      const next = new Set<string>();
      if (action.collapsed && latestDerived !== null) {
        for (const group of latestDerived.allGroups) {
          next.add(group.key);
        }
      }
      updateState({ collapsedTurns: next });
      return;
    }
    case "set_follow_live":
      updateState({ followLive: action.follow, unreadCount: action.follow ? 0 : state.unreadCount });
      if (action.follow) {
        window.requestAnimationFrame(() => view.scrollLedgerToBottom());
      }
      return;
    case "toggle_follow_live":
      if (!state.snapshot?.closed) {
        dispatch({ type: "set_follow_live", follow: !state.followLive });
      }
      return;
    case "jump_latest": {
      const latestRecord = latestDerived?.visibleRecords.at(-1);
      state = {
        ...state,
        followLive: !(state.snapshot?.closed ?? true),
        unreadCount: 0,
        visibleLimit: Math.max(state.visibleLimit, latestDerived?.visibleRecords.length ?? state.visibleLimit),
      };
      if (latestRecord !== undefined) {
        uncollapseTurnForRecord(latestRecord.id);
        state = { ...state, selectedRecordId: latestRecord.id };
      }
      render();
      window.requestAnimationFrame(() => view.scrollLedgerToBottom());
      return;
    }
    case "toggle_inspector_wide":
      updateState({ inspectorWide: !state.inspectorWide });
      return;
    case "set_inspector_split": {
      const clamped = Math.round(Math.min(68, Math.max(26, action.percent)));
      storeValue(SPLIT_STORAGE_KEY, String(clamped));
      updateState({ inspectorSplitPercent: clamped });
      return;
    }
    case "set_inspector_drawer":
      updateState({ inspectorDrawerOpen: action.open });
      return;
    case "open_modal":
      updateState({ activeModal: action.modal });
      return;
    case "close_modal":
      updateState({ activeModal: null });
      return;
    case "set_prompt_query":
      updateState({ promptQuery: action.query });
      return;
    case "set_tool_catalog_query":
      updateState({ toolCatalogQuery: action.query });
      return;
    case "set_record_render_mode": {
      const next = new Map(state.renderModeByRecord);
      next.set(action.recordId, action.mode);
      updateState({ renderModeByRecord: next });
      return;
    }
    case "set_record_json_mode": {
      const next = new Map(state.jsonModeByRecord);
      next.set(action.recordId, action.mode);
      updateState({ jsonModeByRecord: next });
      return;
    }
    case "load_tool_output":
      void fetchFullToolOutput(action.toolCallId);
      return;
    case "copy_text":
      void copyTextToClipboard(action.text, action.label);
      return;
    case "copy_permalink": {
      const permalink = buildRecordPermalink(
        `${window.location.origin}${window.location.pathname}`,
        {
          mode: state.mode,
          density: state.density,
          timelineScale: state.timelineScale,
          filter: state.filter,
          selectedRecordId: action.recordId,
          inspectorTab: state.inspectorTab,
        },
        action.recordId,
        state.inspectorTab,
      );
      void copyTextToClipboard(permalink, "deep link");
      return;
    }
    case "export_json":
      exportCurrentJson();
      return;
    case "export_markdown":
      exportCurrentMarkdown();
      return;
    case "load_more_records":
      updateState({ visibleLimit: state.visibleLimit + LOAD_MORE_STEP });
      return;
    case "focus_search":
      view.focusSearch();
      return;
    case "dismiss_toast":
      updateState({ toastMessage: null });
      return;
  }
}

function selectRecord(recordId: string, focusLedger: boolean, openDrawer: boolean): void {
  ensureRecordVisible(recordId);
  uncollapseTurnForRecord(recordId);
  const mobile = isMobileDrawerViewport();
  updateState({
    selectedRecordId: recordId,
    inspectorDrawerOpen: mobile ? (openDrawer ? true : state.inspectorDrawerOpen) : false,
  }, true);
  if (focusLedger) {
    window.requestAnimationFrame(() => view.scrollRecordIntoView(recordId));
  }
}

function stepSelection(delta: number): void {
  const visible = latestDerived?.visibleRecords ?? [];
  if (visible.length === 0) {
    return;
  }
  const currentIdx = state.selectedRecordId === null
    ? -1
    : visible.findIndex((record) => record.id === state.selectedRecordId);
  const nextIdx = currentIdx === -1
    ? (delta >= 0 ? 0 : visible.length - 1)
    : Math.min(visible.length - 1, Math.max(0, currentIdx + delta));
  const target = visible[nextIdx];
  if (target !== undefined) {
    selectRecord(target.id, true, false);
  }
}

function selectBoundary(edge: "first" | "last"): void {
  const visible = latestDerived?.visibleRecords ?? [];
  const target = edge === "first" ? visible[0] : visible.at(-1);
  if (target !== undefined) {
    selectRecord(target.id, true, false);
  }
}

function jumpTurn(direction: -1 | 1): void {
  const groups = latestDerived?.visibleGroups ?? [];
  if (groups.length === 0) {
    return;
  }
  const currentIdx = state.selectedRecordId === null
    ? -1
    : groups.findIndex((group) => group.records.some((record) => record.id === state.selectedRecordId));
  const nextIdx = currentIdx === -1
    ? (direction > 0 ? 0 : groups.length - 1)
    : (currentIdx + direction + groups.length) % groups.length;
  const target = groups[nextIdx]?.records[0];
  if (target !== undefined) {
    selectRecord(target.id, true, false);
  }
}

function jumpError(direction: -1 | 1): void {
  const errors = latestDerived?.visibleErrorRecordIds ?? [];
  if (errors.length === 0) {
    showToast("No visible error events");
    return;
  }
  const currentIdx = state.selectedRecordId === null ? -1 : errors.indexOf(state.selectedRecordId);
  const nextIdx = currentIdx === -1
    ? (direction > 0 ? 0 : errors.length - 1)
    : (currentIdx + direction + errors.length) % errors.length;
  const targetId = errors[nextIdx];
  if (targetId !== undefined) {
    selectRecord(targetId, true, false);
  }
}

function ensureRecordVisible(recordId: string): void {
  const derived = computeDerived();
  const idx = derived?.visibleRecords.findIndex((record) => record.id === recordId) ?? -1;
  if (idx >= state.visibleLimit) {
    state = { ...state, visibleLimit: idx + 40 };
  }
}

function uncollapseTurnForRecord(recordId: string): void {
  const derived = latestDerived ?? computeDerived();
  if (derived === null || state.collapsedTurns.size === 0) {
    return;
  }
  const group = derived.allGroups.find((candidate) => candidate.records.some((item) => item.id === recordId));
  if (group !== undefined && state.collapsedTurns.has(group.key)) {
    const next = new Set(state.collapsedTurns);
    next.delete(group.key);
    state = { ...state, collapsedTurns: next };
  }
}

async function fetchFullToolOutput(toolCallId: string): Promise<void> {
  const sessionId = state.sessionId;
  if (sessionId === null) {
    return;
  }
  const existing = state.toolOutputs.get(toolCallId);
  if (existing?.status === "loading" || existing?.status === "loaded") {
    return;
  }
  const loadingMap = new Map(state.toolOutputs);
  loadingMap.set(toolCallId, { status: "loading" });
  updateState({ toolOutputs: loadingMap });

  try {
    const response = await fetch(
      `/api/v1/sessions/${encodeURIComponent(sessionId)}/tool-calls/${encodeURIComponent(toolCallId)}/output`,
      { headers: { Accept: "application/json" } },
    );
    if (!response.ok) {
      throw new Error(`Tool output request failed with HTTP ${response.status}`);
    }
    const output = decodeWebToolOutput(await response.json());
    if (state.sessionId !== sessionId) {
      return;
    }
    const loadedMap = new Map(state.toolOutputs);
    loadedMap.set(toolCallId, { status: "loaded", output });
    updateState({ toolOutputs: loadedMap });
    showToast("Loaded full tool output");
  } catch (error: unknown) {
    if (state.sessionId === sessionId) {
      const errorMap = new Map(state.toolOutputs);
      errorMap.set(toolCallId, { status: "error", message: messageFor(error) });
      updateState({ toolOutputs: errorMap });
    }
  }
}

function exportCurrentJson(): void {
  if (state.snapshot === null) {
    return;
  }
  triggerFileDownload(
    serializeSnapshotJson(state.snapshot, { pretty: true }),
    `merry-${sanitizeFilename(state.snapshot.session_id)}.json`,
    "application/json;charset=utf-8",
  );
  showToast("Exported trajectory JSON");
}

function exportCurrentMarkdown(): void {
  if (state.snapshot === null) {
    return;
  }
  const loadedOutputs = new Map<string, WebToolOutput>();
  for (const [callId, entry] of state.toolOutputs.entries()) {
    if (entry.status === "loaded") {
      loadedOutputs.set(callId, entry.output);
    }
  }
  triggerFileDownload(
    exportTrajectoryMarkdown(state.snapshot, { includePrompt: true, toolOutputs: loadedOutputs }),
    `merry-${sanitizeFilename(state.snapshot.session_id)}.md`,
    "text/markdown;charset=utf-8",
  );
  showToast("Exported trajectory Markdown");
}

function bindGlobalListeners(): void {
  window.addEventListener("keydown", (event: KeyboardEvent) => {
    const action = resolveKeyboardAction(fromDomKeyboardEvent(event), state, latestDerived);
    if (action !== null) {
      event.preventDefault();
      dispatch(action);
    }
  });

  window.addEventListener("scroll", () => {
    if (state.route !== "session" || state.snapshot === null || state.snapshot.closed) {
      return;
    }
    const nearBottom = view.isNearBottom();
    if (!nearBottom && state.followLive) {
      updateState({ followLive: false });
    } else if (nearBottom && state.unreadCount > 0) {
      updateState({ unreadCount: 0, followLive: true });
    }
  }, { passive: true });

  const handleHistoryChange = (): void => {
    const parsedRoute = parseRoute(window.location.pathname);
    const patch = parseUrlState(window.location.search, window.location.hash);
    const routeChanged = parsedRoute.route !== state.route || parsedRoute.sessionId !== state.sessionId;
    state = {
      ...state,
      route: parsedRoute.route,
      sessionId: parsedRoute.sessionId,
      mode: patch.mode ?? DEFAULT_URL_DEFAULTS.mode,
      density: patch.density ?? DEFAULT_URL_DEFAULTS.density,
      timelineScale: patch.timelineScale ?? DEFAULT_URL_DEFAULTS.timelineScale,
      inspectorTab: patch.inspectorTab ?? DEFAULT_URL_DEFAULTS.inspectorTab,
      filter: { ...DEFAULT_FILTER, ...(patch.filter ?? {}) },
      selectedRecordId: patch.selectedRecordId ?? state.selectedRecordId,
    };
    if (routeChanged) {
      if (state.route === "session") {
        pendingInitialScrollId = patch.selectedRecordId ?? null;
        void loadTrajectory({ background: false });
      } else {
        closeEventSource();
        render();
        void loadCapabilitiesAndSessions();
      }
      return;
    }
    render();
    if (patch.selectedRecordId !== undefined && patch.selectedRecordId !== null) {
      view.scrollRecordIntoView(patch.selectedRecordId);
    }
  };

  window.addEventListener("popstate", handleHistoryChange);
  window.addEventListener("hashchange", handleHistoryChange);
  if (typeof window.matchMedia === "function") {
    const mobileQuery = window.matchMedia("(max-width: 960px)");
    const onViewportChange = (): void => {
      if (!mobileQuery.matches && state.inspectorDrawerOpen) {
        updateState({ inspectorDrawerOpen: false });
      }
    };
    mobileQuery.addEventListener("change", onViewportChange);
  }
}

function computeDerived(): DerivedTrajectory | null {
  if (state.snapshot === null) {
    return null;
  }
  return derivedCache.derive(state.snapshot, {
    mode: state.mode,
    filter: state.filter,
    timelineScale: state.timelineScale,
    selectedRecordId: state.selectedRecordId,
  });
}

function render(): void {
  latestDerived = computeDerived();
  view.render(state, latestDerived);
}

function syncUrl(): void {
  if (state.route !== "session" || state.sessionId === null) {
    return;
  }
  const serialized = serializeUrlState({
    mode: state.mode,
    density: state.density,
    timelineScale: state.timelineScale,
    filter: state.filter,
    selectedRecordId: state.selectedRecordId,
    inspectorTab: state.inspectorTab,
  });
  const target = `${window.location.pathname}${serialized.search}${serialized.hash}`;
  const current = `${window.location.pathname}${window.location.search}${window.location.hash}`;
  if (target !== current) {
    window.history.replaceState({}, "", target);
  }
}

async function copyTextToClipboard(text: string, label: string): Promise<void> {
  try {
    if (navigator.clipboard !== undefined) {
      await navigator.clipboard.writeText(text);
    } else {
      fallbackCopy(text);
    }
    showToast(`Copied ${label}`);
  } catch {
    try {
      fallbackCopy(text);
      showToast(`Copied ${label}`);
    } catch {
      showToast(`Could not copy ${label}`);
    }
  }
}

function fallbackCopy(text: string): void {
  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.setAttribute("readonly", "true");
  textarea.style.position = "fixed";
  textarea.style.opacity = "0";
  document.body.appendChild(textarea);
  textarea.select();
  document.execCommand("copy");
  textarea.remove();
}

function showToast(message: string): void {
  if (toastTimer !== null) {
    window.clearTimeout(toastTimer);
  }
  updateState({ toastMessage: message });
  view.announce(message);
  toastTimer = window.setTimeout(() => {
    toastTimer = null;
    updateState({ toastMessage: null });
  }, TOAST_DURATION_MS);
}

function triggerFileDownload(content: string, filename: string, mimeType: string): void {
  const blob = new Blob([content], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.click();
  URL.revokeObjectURL(url);
}

function closeEventSource(): void {
  eventSource?.close();
  eventSource = null;
}

function applyTheme(theme: ThemeMode): void {
  if (theme === "system") {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = theme;
  }
}

function loadStoredTheme(): ThemeMode {
  const stored = readStoredValue(THEME_STORAGE_KEY);
  return stored === "light" || stored === "dark" || stored === "system" ? stored : "system";
}

function loadStoredSplitPercent(): number {
  const raw = readStoredValue(SPLIT_STORAGE_KEY);
  const parsed = raw === null ? Number.NaN : Number.parseInt(raw, 10);
  return Number.isFinite(parsed) ? Math.min(68, Math.max(26, parsed)) : 44;
}

function readStoredValue(key: string): string | null {
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function storeValue(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Ignore storage quota or private-mode restrictions.
  }
}

function parseRoute(pathname: string): { readonly route: AppRoute; readonly sessionId: string | null } {
  const match = /^\/app\/sessions\/([^/]+)\/trajectory\/?$/.exec(pathname);
  if (match?.[1] !== undefined) {
    try {
      return { route: "session", sessionId: decodeURIComponent(match[1]) };
    } catch {
      return { route: "session", sessionId: match[1] };
    }
  }
  return { route: "directory", sessionId: null };
}

function firstRecordId(records: readonly TrajectoryRecord[]): string | null {
  const ordered = [...records].sort(compareRecords);
  return (ordered.find(isConversationMessage) ?? ordered[0])?.id ?? null;
}

function toggleArrayItem<T>(items: readonly T[], value: T): readonly T[] {
  return items.includes(value) ? items.filter((item) => item !== value) : [...items, value];
}

function sanitizeFilename(raw: string): string {
  return raw.replace(/[^A-Za-z0-9._-]/g, "_") || "session";
}

function messageFor(error: unknown): string {
  return error instanceof Error ? error.message : "The local Web service returned an unknown error";
}

function isMobileDrawerViewport(): boolean {
  return typeof window.matchMedia === "function"
    && window.matchMedia("(max-width: 960px)").matches;
}

function isResyncError(value: unknown): boolean {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    && (value as { readonly code?: unknown }).code === "resync_required";
}
