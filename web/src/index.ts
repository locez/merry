import {
  DEFAULT_AGENT_COMMS_FILTER,
  buildAgentCommsGraph,
  isSubagentNotificationRecord,
  type AgentCommsGraph,
} from "./model/agent-comms-model.js";
import { ROOT_AGENT_KEY, flattenAgentTree } from "./model/agent-tree-model.js";
import {
  applyCapabilitiesAndSessionsResult,
  applyDocumentTheme,
  buildTrajectoryRoutePath,
  createInitialViewState,
  emptyAgentSessionPatch,
  errorMessageFor,
  exportTrajectoryFile,
  fetchAgentTree,
  fetchCapabilitiesAndSessions,
  fetchChildSnapshotsBounded,
  fetchFullToolOutputPayload,
  fetchTrajectorySnapshot,
  firstTrajectoryRecordId,
  matchesViewport,
  openTrajectoryEventStream,
  parseAppRoute,
  reduceTrajectoryEvent,
  resolveAdjacentRecordId,
  saveStoredSplitPercent,
  saveStoredTheme,
  writeClipboardText,
} from "./model/api-client.js";
import { DEFAULT_FILTER, createDerivedTrajectoryCache } from "./model/filter-model.js";
import {
  THEME_MODES,
  type AgentCommsFilter,
  type DerivedTrajectory,
  type FilterState,
  type ViewAction,
  type ViewState,
  type WebAgentTree,
} from "./model/types.js";
import {
  DEFAULT_URL_DEFAULTS,
  buildRecordPermalink,
  parseUrlState,
  serializeUrlState,
} from "./model/url-state.js";
import type {
  TrajectoryEvent,
  TrajectoryRecord,
  TrajectorySnapshot,
} from "./trajectory-contract.js";
import { createTrajectoryView } from "./trajectory-view.js";
import { fromDomKeyboardEvent, resolveKeyboardAction } from "./views/keyboard.js";

const INITIAL_VISIBLE_LIMIT = 120;
const LOAD_MORE_STEP = 160;
const TOAST_DURATION_MS = 2400;
const TREE_REFRESH_DEBOUNCE_MS = 600;
const SUBAGENT_TOOL_NAMES = new Set([
  "spawn_subagents",
  "send_subagent_message",
  "wait_subagents",
  "cancel_subagents",
]);

const appRootElement = document.querySelector<HTMLElement>("#app");
if (appRootElement === null) {
  throw new Error("Merry Web root is missing");
}

const initialRoute = parseAppRoute(window.location.pathname);
const initialUrlPatch = parseUrlState(window.location.search, window.location.hash);
let state: ViewState = createInitialViewState(initialRoute, initialUrlPatch, INITIAL_VISIBLE_LIMIT);

let eventSource: EventSource | null = null;
let capabilitiesGeneration = 0;
let loadGeneration = 0;
let treeGeneration = 0;
let prefetchGeneration = 0;
let toastTimer: number | null = null;
let treeRefreshTimer: number | null = null;
let latestDerived: DerivedTrajectory | null = null;
let latestCommsGraph: AgentCommsGraph | null = null;
let cachedGraphKey: {
  readonly tree: WebAgentTree | null;
  readonly snapshots: ReadonlyMap<string, TrajectorySnapshot>;
  readonly filter: AgentCommsFilter;
} | null = null;
let pendingInitialScrollId: string | null = initialUrlPatch.selectedRecordId ?? null;

const derivedCache = createDerivedTrajectoryCache();
const view = createTrajectoryView(appRootElement, dispatch);

applyDocumentTheme(state.theme);
bindGlobalListeners();
render();
void bootstrap();

async function bootstrap(): Promise<void> {
  await loadCapabilities();
  if (state.route === "session" && state.sessionId !== null) {
    await Promise.all([
      loadTrajectory({ background: false }),
      loadAgentTree(state.sessionId, { prefetch: true }),
    ]);
  } else {
    render();
  }
}

async function loadCapabilities(): Promise<void> {
  const generation = ++capabilitiesGeneration;
  state = { ...state, sessionsLoading: true };
  render();
  try {
    const result = await fetchCapabilitiesAndSessions();
    if (generation !== capabilitiesGeneration) {
      return;
    }
    state = applyCapabilitiesAndSessionsResult(state, result);
  } catch (error: unknown) {
    if (generation !== capabilitiesGeneration) {
      return;
    }
    state = applyCapabilitiesAndSessionsResult(state, {
      capabilities: null,
      sessions: null,
      sessionsError: `Failed to load sessions (${errorMessageFor(error)})`,
    });
  }
  render();
}

async function loadAgentTree(sessionId: string, options: { readonly prefetch: boolean }): Promise<void> {
  if (!(state.capabilities?.agent_tree ?? false) && (state.activeAgentId ?? null) === null) {
    return;
  }
  const generation = ++treeGeneration;
  state = { ...state, agentTreeLoading: true, agentTreeError: null };
  render();

  try {
    const tree = await fetchAgentTree(sessionId);
    if (generation !== treeGeneration || state.sessionId !== sessionId) {
      return;
    }
    state = { ...state, agentTree: tree, agentTreeLoading: false, agentTreeError: null };
    render();
    if (options.prefetch && tree.total_agents > 0) {
      void prefetchMissingCommsSnapshots(sessionId, tree);
    }
  } catch (error: unknown) {
    if (generation === treeGeneration && state.sessionId === sessionId) {
      state = {
        ...state,
        agentTreeLoading: false,
        agentTreeError: (state.activeAgentId ?? null) !== null ? errorMessageFor(error) : null,
      };
      render();
    }
  }
}

async function prefetchMissingCommsSnapshots(sessionId: string, tree: WebAgentTree): Promise<void> {
  const existing = state.commsSnapshots ?? new Map<string, TrajectorySnapshot>();
  const missingIds = flattenAgentTree(tree).map((e) => e.node.agent_id).filter((id) => !existing.has(id));
  const needsRoot = !existing.has(ROOT_AGENT_KEY);
  if (!needsRoot && missingIds.length === 0) {
    return;
  }

  const generation = ++prefetchGeneration;
  state = { ...state, commsLoading: true };
  render();

  if (needsRoot) {
    try {
      const rootSnap = await fetchTrajectorySnapshot(sessionId, null);
      if (generation !== prefetchGeneration || state.sessionId !== sessionId) {
        return;
      }
      storeCommsSnapshot(ROOT_AGENT_KEY, rootSnap);
    } catch {
      // Continue loading child snapshots even if root snapshot temporarily fails.
    }
  }

  await fetchChildSnapshotsBounded(sessionId, missingIds, {
    concurrency: 4,
    maxAgents: 24,
    isStale: () => generation !== prefetchGeneration || state.sessionId !== sessionId,
    onSnapshot: (agentId, snapshot) => {
      storeCommsSnapshot(agentId, snapshot);
      render();
    },
  });

  if (generation === prefetchGeneration && state.sessionId === sessionId) {
    state = { ...state, commsLoading: false };
    render();
  }
}

async function loadTrajectory(options: {
  readonly background: boolean;
  readonly selectRecordId?: string | null;
}): Promise<void> {
  const sessionId = state.sessionId;
  if (sessionId === null) {
    return;
  }
  const activeAgentId = state.activeAgentId ?? null;
  const snapshotKey = activeAgentId ?? ROOT_AGENT_KEY;
  const generation = ++loadGeneration;
  closeEventSource();

  const cached = state.commsSnapshots?.get(snapshotKey) ?? null;
  state = options.background && state.snapshot !== null
    ? { ...state, connection: "resyncing", errorMessage: null }
    : {
        ...state,
        connection: "connecting",
        errorMessage: null,
        snapshot: cached,
        selectedRecordId: options.selectRecordId ?? state.selectedRecordId,
        unreadCount: 0,
        toolOutputs: new Map(),
        visibleLimit: INITIAL_VISIBLE_LIMIT,
      };
  render();

  try {
    const snapshot = await fetchTrajectorySnapshot(sessionId, activeAgentId);
    if (generation !== loadGeneration) {
      return;
    }
    storeCommsSnapshot(snapshotKey, snapshot);
    const desiredId = options.selectRecordId ?? state.selectedRecordId;
    const validSelected = desiredId !== null && snapshot.records.some((r) => r.id === desiredId)
      ? desiredId
      : firstTrajectoryRecordId(snapshot.records);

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
      uncollapseTurnForRecord(validSelected);
    }
    syncUrl();
    render();

    const scrollTarget = options.selectRecordId
      ?? (pendingInitialScrollId === validSelected ? pendingInitialScrollId : null);
    if (scrollTarget !== null && scrollTarget === validSelected) {
      pendingInitialScrollId = null;
      window.requestAnimationFrame(() => view.scrollRecordIntoView(scrollTarget));
    }
    if (!snapshot.closed) {
      subscribe(sessionId, activeAgentId, generation);
    }
    if (activeAgentId !== null && !(state.commsSnapshots?.has(ROOT_AGENT_KEY) ?? false)) {
      void fetchTrajectorySnapshot(sessionId, null)
        .then((rootSnap) => {
          if (state.sessionId === sessionId) {
            storeCommsSnapshot(ROOT_AGENT_KEY, rootSnap);
            render();
          }
        })
        .catch(() => {});
    }
  } catch (error: unknown) {
    if (generation === loadGeneration) {
      state = { ...state, connection: "error", errorMessage: errorMessageFor(error) };
      render();
    }
  }
}

function subscribe(sessionId: string, agentId: string | null, generation: number): void {
  closeEventSource();
  eventSource = openTrajectoryEventStream(sessionId, agentId, {
    isStale: () => generation !== loadGeneration,
    onEvent: applyEvent,
    onResync: () => {
      closeEventSource();
      void loadTrajectory({ background: true });
    },
    onError: (message) => {
      if (state.connection !== "closed" && state.connection !== "resyncing") {
        state = { ...state, connection: "error", errorMessage: message };
        render();
      }
    },
    onOpen: () => {
      if (state.connection !== "closed") {
        state = { ...state, connection: "live", errorMessage: null };
        render();
      }
    },
  });
}

function applyEvent(event: TrajectoryEvent): void {
  const snapshotKey = state.activeAgentId ?? ROOT_AGENT_KEY;
  const reduced = reduceTrajectoryEvent(state.snapshot, event);
  if (reduced.nextSnapshot === null) {
    return;
  }
  storeCommsSnapshot(snapshotKey, reduced.nextSnapshot);

  if (event.type === "snapshot") {
    const selected = state.selectedRecordId !== null
      && reduced.nextSnapshot.records.some((record) => record.id === state.selectedRecordId)
      ? state.selectedRecordId
      : firstTrajectoryRecordId(reduced.nextSnapshot.records);
    state = {
      ...state,
      snapshot: reduced.nextSnapshot,
      selectedRecordId: selected,
      connection: reduced.closed ? "closed" : "live",
      errorMessage: null,
    };
    if (reduced.closed) {
      closeEventSource();
    }
    render();
    return;
  }

  if (event.type === "session_closed") {
    closeEventSource();
    state = { ...state, connection: "closed", followLive: false, snapshot: reduced.nextSnapshot };
    render();
    view.announce("Session closed.");
    if (state.sessionId !== null) {
      scheduleAgentTreeRefresh(state.sessionId);
    }
    return;
  }

  if (event.type === "prompt_updated") {
    state = { ...state, snapshot: reduced.nextSnapshot };
    render();
    return;
  }

  const shouldFollow = state.followLive && view.isNearBottom();
  state = {
    ...state,
    snapshot: reduced.nextSnapshot,
    selectedRecordId: state.selectedRecordId ?? reduced.upsertedRecord?.id ?? null,
    followLive: shouldFollow,
    unreadCount: shouldFollow ? 0 : reduced.insertedRecord === null ? state.unreadCount : state.unreadCount + 1,
    visibleLimit: shouldFollow ? Math.max(state.visibleLimit, reduced.nextSnapshot.records.length) : state.visibleLimit,
  };
  render();

  if (shouldFollow && reduced.insertedRecord !== null && (state.workspaceTab ?? "trajectory") === "trajectory") {
    window.requestAnimationFrame(() => view.scrollLedgerToBottom());
  }
  if (state.sessionId !== null && reduced.upsertedRecord !== null && isSubagentActivityRecord(reduced.upsertedRecord)) {
    scheduleAgentTreeRefresh(state.sessionId);
  }
}

function scheduleAgentTreeRefresh(sessionId: string): void {
  if (!(state.capabilities?.agent_tree ?? false)) {
    return;
  }
  if (treeRefreshTimer !== null) {
    window.clearTimeout(treeRefreshTimer);
  }
  treeRefreshTimer = window.setTimeout(() => {
    treeRefreshTimer = null;
    if (state.sessionId === sessionId) {
      void loadAgentTree(sessionId, { prefetch: (state.workspaceTab ?? "trajectory") === "comms" });
    }
  }, TREE_REFRESH_DEBOUNCE_MS);
}

function isSubagentActivityRecord(record: TrajectoryRecord): boolean {
  if (record.kind === "tool_call" && record.details.type === "tool") {
    return record.details.tool.tool_name !== null && SUBAGENT_TOOL_NAMES.has(record.details.tool.tool_name);
  }
  return isSubagentNotificationRecord(record);
}

function storeCommsSnapshot(agentKey: string, snapshot: TrajectorySnapshot): void {
  state = { ...state, commsSnapshots: new Map(state.commsSnapshots ?? []).set(agentKey, snapshot) };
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

function updateCommsFilter(patch: Partial<AgentCommsFilter>): void {
  updateState({ commsFilter: { ...(state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER), ...patch } });
}

function dispatch(action: ViewAction): void {
  switch (action.type) {
    case "refresh":
      void loadCapabilities();
      if (state.route === "session" && state.sessionId !== null) {
        void loadTrajectory({ background: state.snapshot !== null });
        void loadAgentTree(state.sessionId, { prefetch: true });
      }
      return;
    case "refresh_agent_tree":
      if (state.sessionId !== null) {
        void loadAgentTree(state.sessionId, { prefetch: true });
      }
      return;
    case "navigate_directory":
      closeEventSource();
      window.history.pushState({}, "", "/app");
      updateState({ ...emptyAgentSessionPatch(), route: "directory", sessionId: null, snapshot: null });
      void loadCapabilities();
      return;
    case "navigate_session": {
      const targetId = action.sessionId.trim();
      if (targetId.length === 0) {
        return;
      }
      const nextPath = buildTrajectoryRoutePath(targetId, null);
      if (window.location.pathname !== nextPath) {
        window.history.pushState({}, "", nextPath);
      }
      state = {
        ...state,
        ...emptyAgentSessionPatch(),
        route: "session",
        sessionId: targetId,
        filter: DEFAULT_FILTER,
        collapsedTurns: new Set<string>(),
        followLive: true,
      };
      void loadTrajectory({ background: false });
      void loadAgentTree(targetId, { prefetch: true });
      return;
    }
    case "navigate_agent":
      navigateToAgent(action.agentId, action.selectRecordId ?? null);
      return;
    case "toggle_agent_sidebar":
      updateState(
        matchesViewport("(max-width: 1180px)")
          ? { agentDrawerOpen: !(state.agentDrawerOpen ?? false) }
          : { agentSidebarCollapsed: !(state.agentSidebarCollapsed ?? false) },
      );
      return;
    case "set_agent_sidebar_collapsed": updateState({ agentSidebarCollapsed: action.collapsed }); return;
    case "set_agent_drawer": updateState({ agentDrawerOpen: action.open }); return;
    case "set_agent_tree_query": updateState({ agentTreeQuery: action.query }); return;
    case "toggle_agent_node_collapsed":
      updateState({ collapsedAgentIds: toggleSetItem(state.collapsedAgentIds ?? new Set<string>(), action.agentId) });
      return;
    case "set_workspace_tab":
      updateState({ workspaceTab: action.tab });
      if (action.tab === "comms" && state.sessionId !== null && state.agentTree != null) {
        void prefetchMissingCommsSnapshots(state.sessionId, state.agentTree);
      }
      return;
    case "set_comms_view_mode": updateState({ commsViewMode: action.mode }); return;
    case "set_comms_agent_filter": updateCommsFilter({ agentId: action.agentId }); return;
    case "toggle_comms_kind":
      updateCommsFilter({ kinds: toggleSetItem((state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER).kinds, action.kind) });
      return;
    case "set_comms_query": updateCommsFilter({ query: action.query }); return;
    case "reset_comms_filter": updateState({ commsFilter: DEFAULT_AGENT_COMMS_FILTER }); return;
    case "select_comm_edge": updateState({ selectedCommEdgeId: action.edgeId }); return;
    case "jump_to_comm_source": {
      const edge = latestCommsGraph?.allEdges.find((item) => item.id === action.edgeId);
      if (edge !== undefined) {
        navigateToAgent(edge.ownerAgentId, edge.sourceRecordId);
      }
      return;
    }
    case "jump_to_comm_agent": navigateToAgent(action.agentId, null); return;
    case "select": selectRecord(action.recordId, action.focusLedger, action.openDrawer ?? false); return;
    case "select_relative": stepSelection(action.delta); return;
    case "select_boundary": selectBoundary(action.edge); return;
    case "jump_turn": jumpTurn(action.direction); return;
    case "jump_error": jumpError(action.direction); return;
    case "clear_selection": updateState({ selectedRecordId: null, inspectorDrawerOpen: false }, true); return;
    case "set_mode": updateState({ mode: action.mode }, true); return;
    case "set_density": updateState({ density: action.density }, true); return;
    case "set_theme":
      applyDocumentTheme(action.theme);
      saveStoredTheme(action.theme);
      updateState({ theme: action.theme });
      return;
    case "cycle_theme": {
      const nextTheme = THEME_MODES[(THEME_MODES.indexOf(state.theme) + 1) % THEME_MODES.length] ?? "system";
      dispatch({ type: "set_theme", theme: nextTheme });
      showToast(`Theme: ${nextTheme}`);
      return;
    }
    case "set_timeline_scale": updateState({ timelineScale: action.scale }, true); return;
    case "toggle_timeline": updateState({ timelineCollapsed: !state.timelineCollapsed }); return;
    case "set_tab": updateState({ inspectorTab: action.tab }, true); return;
    case "set_query": updateFilter({ query: action.query }); return;
    case "toggle_lane": updateFilter({ lanes: toggleArrayItem(state.filter.lanes, action.lane) }); return;
    case "toggle_status": updateFilter({ statuses: toggleArrayItem(state.filter.statuses, action.status) }); return;
    case "toggle_kind": updateFilter({ kinds: toggleArrayItem(state.filter.kinds, action.kind) }); return;
    case "set_tool_filter": updateFilter({ toolName: action.toolName }); return;
    case "toggle_errors_only": updateFilter({ errorsOnly: !state.filter.errorsOnly }); return;
    case "reset_filters": updateState({ filter: DEFAULT_FILTER }, true); return;
    case "toggle_turn_collapsed": updateState({ collapsedTurns: toggleSetItem(state.collapsedTurns, action.turnKey) }); return;
    case "set_all_turns_collapsed":
      updateState({
        collapsedTurns: action.collapsed && latestDerived !== null
          ? new Set(latestDerived.allGroups.map((group) => group.key))
          : new Set<string>(),
      });
      return;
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
      saveStoredSplitPercent(clamped);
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
    case "set_record_render_mode":
      updateState({ renderModeByRecord: new Map(state.renderModeByRecord).set(action.recordId, action.mode) });
      return;
    case "set_record_json_mode":
      updateState({ jsonModeByRecord: new Map(state.jsonModeByRecord).set(action.recordId, action.mode) });
      return;
    case "load_tool_output":
      void loadFullToolOutput(action.toolCallId);
      return;
    case "copy_text":
      void copyWithToast(action.text, action.label);
      return;
    case "copy_permalink":
      void copyWithToast(
        buildRecordPermalink(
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
        ),
        "deep link",
      );
      return;
    case "export_json":
    case "export_markdown":
      if (state.snapshot !== null) {
        showToast(exportTrajectoryFile(
          state.snapshot,
          state.activeAgentId ?? null,
          state.toolOutputs,
          action.type === "export_json" ? "json" : "markdown",
        ));
      }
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

function navigateToAgent(targetAgentId: string | null, selectRecordId: string | null): void {
  const sessionId = state.sessionId;
  if (sessionId === null) {
    return;
  }
  const normalizedTarget = targetAgentId !== null && targetAgentId.trim().length > 0 ? targetAgentId.trim() : null;
  const nextPath = buildTrajectoryRoutePath(sessionId, normalizedTarget);

  if (normalizedTarget === (state.activeAgentId ?? null) && state.snapshot !== null) {
    state = { ...state, workspaceTab: "trajectory", agentDrawerOpen: false };
    if (selectRecordId !== null) {
      selectRecord(selectRecordId, true, false);
    } else {
      render();
    }
    return;
  }

  if (window.location.pathname !== nextPath) {
    window.history.pushState({}, "", nextPath);
  }
  state = {
    ...state,
    activeAgentId: normalizedTarget,
    workspaceTab: "trajectory",
    agentDrawerOpen: false,
    inspectorDrawerOpen: false,
    selectedRecordId: selectRecordId,
    filter: DEFAULT_FILTER,
    collapsedTurns: new Set<string>(),
    unreadCount: 0,
    followLive: true,
  };
  void loadTrajectory({ background: false, selectRecordId });
}

function selectRecord(recordId: string, focusLedger: boolean, openDrawer: boolean): void {
  ensureRecordVisible(recordId);
  uncollapseTurnForRecord(recordId);
  const mobile = matchesViewport("(max-width: 960px)");
  updateState({
    selectedRecordId: recordId,
    inspectorDrawerOpen: mobile ? (openDrawer ? true : state.inspectorDrawerOpen) : false,
  }, true);
  if (focusLedger) {
    window.requestAnimationFrame(() => view.scrollRecordIntoView(recordId));
  }
}

function stepSelection(delta: number): void {
  const visible = latestDerived?.visibleRecords.map((record) => record.id) ?? [];
  const targetId = resolveAdjacentRecordId(visible, state.selectedRecordId, delta, false);
  if (targetId !== null) {
    selectRecord(targetId, true, false);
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
  const targetId = resolveAdjacentRecordId(latestDerived?.visibleErrorRecordIds ?? [], state.selectedRecordId, direction, true);
  if (targetId === null) {
    showToast("No visible error events");
    return;
  }
  selectRecord(targetId, true, false);
}

function ensureRecordVisible(recordId: string): void {
  const idx = computeDerived()?.visibleRecords.findIndex((record) => record.id === recordId) ?? -1;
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

async function loadFullToolOutput(toolCallId: string): Promise<void> {
  const sessionId = state.sessionId;
  const activeAgentId = state.activeAgentId ?? null;
  if (sessionId === null) {
    return;
  }
  const existing = state.toolOutputs.get(toolCallId);
  if (existing?.status === "loading" || existing?.status === "loaded") {
    return;
  }
  updateState({ toolOutputs: new Map(state.toolOutputs).set(toolCallId, { status: "loading" }) });

  try {
    const output = await fetchFullToolOutputPayload(sessionId, activeAgentId, toolCallId);
    if (state.sessionId !== sessionId || (state.activeAgentId ?? null) !== activeAgentId) {
      return;
    }
    updateState({ toolOutputs: new Map(state.toolOutputs).set(toolCallId, { status: "loaded", output }) });
    showToast("Loaded full tool output");
  } catch (error: unknown) {
    if (state.sessionId === sessionId && (state.activeAgentId ?? null) === activeAgentId) {
      updateState({
        toolOutputs: new Map(state.toolOutputs).set(toolCallId, {
          status: "error",
          message: errorMessageFor(error),
        }),
      });
    }
  }
}

function bindGlobalListeners(): void {
  window.addEventListener("keydown", (event: KeyboardEvent) => {
    if (event.key === "Escape" && state.activeModal === null && state.agentDrawerOpen) {
      event.preventDefault();
      dispatch({ type: "set_agent_drawer", open: false });
      return;
    }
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
    const parsedRoute = parseAppRoute(window.location.pathname);
    const patch = parseUrlState(window.location.search, window.location.hash);
    const sessionChanged = parsedRoute.route !== state.route || parsedRoute.sessionId !== state.sessionId;
    const agentChanged = parsedRoute.agentId !== (state.activeAgentId ?? null);

    state = {
      ...state,
      route: parsedRoute.route,
      sessionId: parsedRoute.sessionId,
      activeAgentId: parsedRoute.agentId,
      mode: patch.mode ?? DEFAULT_URL_DEFAULTS.mode,
      density: patch.density ?? DEFAULT_URL_DEFAULTS.density,
      timelineScale: patch.timelineScale ?? DEFAULT_URL_DEFAULTS.timelineScale,
      inspectorTab: patch.inspectorTab ?? DEFAULT_URL_DEFAULTS.inspectorTab,
      filter: { ...DEFAULT_FILTER, ...(patch.filter ?? {}) },
      selectedRecordId: patch.selectedRecordId ?? (agentChanged || sessionChanged ? null : state.selectedRecordId),
      ...(sessionChanged
        ? { agentTree: null, commsSnapshots: new Map(), commsFilter: DEFAULT_AGENT_COMMS_FILTER, selectedCommEdgeId: null }
        : {}),
      ...(agentChanged ? { workspaceTab: "trajectory" as const } : {}),
    };

    if (sessionChanged) {
      if (state.route === "session" && state.sessionId !== null) {
        pendingInitialScrollId = patch.selectedRecordId ?? null;
        void loadTrajectory({ background: false });
        void loadAgentTree(state.sessionId, { prefetch: true });
      } else {
        closeEventSource();
        render();
        void loadCapabilities();
      }
      return;
    }
    if (agentChanged) {
      pendingInitialScrollId = patch.selectedRecordId ?? null;
      void loadTrajectory({ background: false });
      return;
    }
    render();
    if (patch.selectedRecordId != null) {
      view.scrollRecordIntoView(patch.selectedRecordId);
    }
  };

  window.addEventListener("popstate", handleHistoryChange);
  window.addEventListener("hashchange", handleHistoryChange);
  if (typeof window.matchMedia === "function") {
    const mobileQuery = window.matchMedia("(max-width: 960px)");
    mobileQuery.addEventListener("change", () => {
      if (!mobileQuery.matches && state.inspectorDrawerOpen) {
        updateState({ inspectorDrawerOpen: false });
      }
    });
    const drawerQuery = window.matchMedia("(max-width: 1180px)");
    drawerQuery.addEventListener("change", () => {
      if (!drawerQuery.matches && state.agentDrawerOpen) {
        updateState({ agentDrawerOpen: false });
      }
    });
  }
}

function computeDerived(): DerivedTrajectory | null {
  return state.snapshot === null
    ? null
    : derivedCache.derive(state.snapshot, {
        mode: state.mode,
        filter: state.filter,
        timelineScale: state.timelineScale,
        selectedRecordId: state.selectedRecordId,
      });
}

function computeCommsGraph(): AgentCommsGraph | null {
  const tree = state.agentTree ?? null;
  const snapshots = state.commsSnapshots ?? new Map<string, TrajectorySnapshot>();
  const filter = state.commsFilter ?? DEFAULT_AGENT_COMMS_FILTER;
  if (tree === null && snapshots.size === 0) {
    cachedGraphKey = null;
    return null;
  }
  if (
    cachedGraphKey !== null
    && cachedGraphKey.tree === tree
    && cachedGraphKey.snapshots === snapshots
    && cachedGraphKey.filter === filter
    && latestCommsGraph !== null
  ) {
    return latestCommsGraph;
  }
  cachedGraphKey = { tree, snapshots, filter };
  return buildAgentCommsGraph(tree, snapshots, filter);
}

function render(): void {
  latestDerived = computeDerived();
  latestCommsGraph = computeCommsGraph();
  view.render(state, latestDerived, latestCommsGraph);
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

async function copyWithToast(text: string, label: string): Promise<void> {
  showToast((await writeClipboardText(text)) ? `Copied ${label}` : `Could not copy ${label}`);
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

function closeEventSource(): void {
  eventSource?.close();
  eventSource = null;
}

function toggleArrayItem<T>(items: readonly T[], value: T): readonly T[] {
  return items.includes(value) ? items.filter((item) => item !== value) : [...items, value];
}

function toggleSetItem<T>(items: ReadonlySet<T>, value: T): ReadonlySet<T> {
  const next = new Set(items);
  if (next.has(value)) {
    next.delete(value);
  } else {
    next.add(value);
  }
  return next;
}
