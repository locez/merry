import type { AgentCommsGraph } from "./model/agent-comms-model.js";
import {
  AGENT_COMM_KINDS,
  COMMS_VIEW_MODES,
  type AgentCommKind,
  type CommsViewMode,
  type DerivedTrajectory,
  type InspectorTab,
  type ModalKind,
  type ViewAction,
  type ViewMode,
  type ViewState,
} from "./model/types.js";
import {
  TRAJECTORY_LANE_VALUES,
  TRAJECTORY_RECORD_KIND_VALUES,
  TRAJECTORY_RECORD_STATUS_VALUES,
  type TrajectoryLane,
  type TrajectoryRecordKind,
  type TrajectoryRecordStatus,
} from "./trajectory-contract.js";
import { escapeHtml } from "./trajectory-format.js";
import {
  renderCommsSummaryStripHtml,
  renderCommsToolbarControlsHtml,
  renderCommsWorkspaceBodyHtml,
} from "./views/agent-comms-view.js";
import {
  renderAgentContextBarHtml,
  renderAgentSidebarMetaHtml,
  renderAgentTreeListHtml,
  renderChildOriginBannerHtml,
} from "./views/agent-tree-view.js";
import { renderHeaderHtml, renderReconnectBannerHtml } from "./views/header-view.js";
import { renderInspectorHtml } from "./views/inspector-view.js";
import {
  renderFilterControlsHtml,
  renderLedgerListHtml,
  renderUnreadPillHtml,
} from "./views/ledger-view.js";
import {
  renderFatalErrorHtml,
  renderLoadingHtml,
  renderModalBodyHtml,
  renderModalFrameHtml,
  renderSessionDirectoryBodyHtml,
  renderSessionDirectoryHtml,
  renderToastHtml,
} from "./views/overlays-view.js";
import { renderSummaryHtml } from "./views/summary-view.js";
import { renderTimelineHtml } from "./views/timeline-view.js";

export type { ViewAction, ViewState } from "./model/types.js";

export interface TrajectoryViewController {
  render(state: ViewState, derived: DerivedTrajectory | null, commsGraph?: AgentCommsGraph | null): void;
  focusSearch(): void;
  scrollRecordIntoView(recordId: string): void;
  scrollLedgerToBottom(): void;
  isNearBottom(): boolean;
  announce(message: string): void;
}

type SurfaceMode = "none" | "loading" | "error" | "directory" | "session";

const SIMPLE_CLICK_ACTIONS: Readonly<Record<string, ViewAction>> = {
  refresh: { type: "refresh" },
  "cycle-theme": { type: "cycle_theme" },
  "toggle-follow": { type: "toggle_follow_live" },
  "jump-latest": { type: "jump_latest" },
  "export-json": { type: "export_json" },
  "export-markdown": { type: "export_markdown" },
  "close-modal": { type: "close_modal" },
  "toggle-timeline": { type: "toggle_timeline" },
  "toggle-errors": { type: "toggle_errors_only" },
  "reset-filters": { type: "reset_filters" },
  "clear-selection": { type: "clear_selection" },
  "close-drawer": { type: "set_inspector_drawer", open: false },
  "toggle-inspector-wide": { type: "toggle_inspector_wide" },
  "load-more": { type: "load_more_records" },
  "toggle-agent-sidebar": { type: "toggle_agent_sidebar" },
  "close-agent-drawer": { type: "set_agent_drawer", open: false },
  "reset-comms-filter": { type: "reset_comms_filter" },
};

const SESSION_CACHE_KEYS = [
  "surface",
  "agent-context-bar",
  "agent-sidebar-meta",
  "agent-tree-list",
  "child-origin-banner",
  "comms-summary",
  "comms-toolbar-controls",
  "comms-workspace-body",
  "summary",
  "timeline",
  "filter-controls",
  "ledger-list",
  "unread-pill",
  "inspector",
] as const;

const SESSION_SURFACE_HTML = `
  <div data-region="agent-context-bar"></div>
  <div class="app-body-shell" data-region="body-shell">
    <aside class="agent-sidebar" aria-label="Agent hierarchy" data-region="agent-sidebar">
      <div class="agent-sidebar-header">
        <div data-region="agent-sidebar-meta"></div>
        <input type="search" class="agent-tree-search" data-action="agent-tree-search" placeholder="Filter agents, roles, paths..." aria-label="Filter agents" />
      </div>
      <div class="agent-tree-list" role="tree" aria-label="Session agents" data-region="agent-tree-list"></div>
    </aside>
    <div class="app-main-pane">
      <div data-region="child-origin-banner"></div>
      <div class="trajectory-workspace" data-region="trajectory-workspace">
        <div data-region="summary"></div>
        <div data-region="timeline"></div>
        <div class="workspace-grid" data-region="workspace-grid">
          <section class="ledger-panel" id="ledger-main" aria-label="Trajectory ledger">
            <div class="filter-bar">
              <div class="filter-bar-row">
                <div class="search-box">
                  <input type="search" class="search-input" data-action="search" placeholder="Search events, tools, args, errors... (/)" aria-label="Search trajectory events" />
                  <span class="search-count" data-slot="search-count">0 / 0</span>
                  <button type="button" class="search-clear" data-action="clear-search" aria-label="Clear search" title="Clear search" hidden>&times;</button>
                </div>
              </div>
              <div data-region="filter-controls"></div>
            </div>
            <div class="ledger-list" role="listbox" aria-label="Trajectory events" data-region="ledger-list"></div>
            <div data-region="unread-pill"></div>
          </section>
          <div class="split-handle" role="separator" aria-orientation="vertical" aria-label="Resize inspector panel" tabindex="0" data-action="split-handle"></div>
          <aside class="inspector-panel" aria-label="Record inspector" data-region="inspector"></aside>
        </div>
        <div class="drawer-backdrop" data-action="close-drawer"></div>
      </div>
      <div class="comms-surface" data-region="comms-workspace-shell" hidden>
        <div data-region="comms-summary"></div>
        <div class="comms-toolbar">
          <div class="comms-toolbar-row">
            <div class="search-box">
              <input type="search" class="search-input comms-search-input" data-action="comms-search" placeholder="Search spawns, messages, conclusions, paths..." aria-label="Search inter-agent communications" />
              <button type="button" class="search-clear" data-action="clear-comms-search" aria-label="Clear communications search" title="Clear communications search" hidden>&times;</button>
            </div>
          </div>
          <div data-region="comms-toolbar-controls"></div>
        </div>
        <div data-region="comms-workspace-body"></div>
      </div>
    </div>
  </div>
  <div class="agent-drawer-backdrop" data-action="close-agent-drawer"></div>`;

interface SessionRegions {
  readonly agentContextBar: HTMLElement;
  readonly bodyShell: HTMLElement;
  readonly agentSidebar: HTMLElement;
  readonly agentSidebarMeta: HTMLElement;
  readonly agentTreeSearch: HTMLInputElement | null;
  readonly agentTreeList: HTMLElement;
  readonly agentDrawerBackdrop: HTMLElement | null;
  readonly childOriginBanner: HTMLElement;
  readonly trajectoryWorkspace: HTMLElement;
  readonly commsWorkspaceShell: HTMLElement;
  readonly commsSummary: HTMLElement;
  readonly commsSearchInput: HTMLInputElement | null;
  readonly commsSearchClearBtn: HTMLButtonElement | null;
  readonly commsToolbarControls: HTMLElement;
  readonly commsWorkspaceBody: HTMLElement;
  readonly summary: HTMLElement;
  readonly timeline: HTMLElement;
  readonly workspaceGrid: HTMLElement;
  readonly filterControls: HTMLElement;
  readonly searchInput: HTMLInputElement | null;
  readonly searchCount: HTMLElement | null;
  readonly searchClearBtn: HTMLButtonElement | null;
  readonly ledgerList: HTMLElement;
  readonly unreadPill: HTMLElement;
  readonly inspector: HTMLElement;
  readonly drawerBackdrop: HTMLElement | null;
}

interface DirectoryRegions {
  readonly refreshButton: HTMLButtonElement | null;
  readonly body: HTMLElement;
  readonly manualInput: HTMLInputElement | null;
}

/**
 * Mounts the persistent application shell once and incrementally patches only
 * dirty regions on subsequent renders, preserving input focus, IME composition,
 * text selection, and inspector scroll positions across live updates.
 */
export function createTrajectoryView(
  root: HTMLElement,
  dispatch: (action: ViewAction) => void,
): TrajectoryViewController {
  root.innerHTML = `
    <div class="app-shell">
      <div data-region="topbar"></div>
      <div data-region="reconnect"></div>
      <main data-region="surface"></main>
    </div>
    <div data-region="overlays"></div>
    <div class="toast-region" data-region="toast"></div>
    <div class="timeline-tooltip" data-region="tooltip" hidden></div>
    <div class="sr-only" aria-live="polite" aria-atomic="true" data-region="announcer"></div>`;

  const topbarSlot = requireRegion(root, "topbar");
  const reconnectSlot = requireRegion(root, "reconnect");
  const surfaceSlot = requireRegion(root, "surface");
  const overlaysSlot = requireRegion(root, "overlays");
  const toastSlot = requireRegion(root, "toast");
  const tooltipEl = requireRegion(root, "tooltip");
  const announcerEl = requireRegion(root, "announcer");

  let currentSurface: SurfaceMode = "none";
  let currentModal: ModalKind | null = null;
  let lastFocusBeforeModal: HTMLElement | null = null;
  let latestState: ViewState | null = null;
  let lastInspectorRecordId: string | null = null;
  let lastInspectorTab: InspectorTab | null = null;
  let regions: SessionRegions | null = null;
  let directoryRegions: DirectoryRegions | null = null;
  let pendingDirectoryFocus: "retry" | "refresh" | null = null;
  const composingActions = new Set<string>();
  const htmlCache = new Map<string, string>();

  bindDelegatedEvents();

  function patchHtml(key: string, element: HTMLElement, nextHtml: string): boolean {
    if (htmlCache.get(key) === nextHtml) {
      return false;
    }
    htmlCache.set(key, nextHtml);
    element.innerHTML = nextHtml;
    return true;
  }

  function ensureDirectorySurface(state: ViewState): DirectoryRegions {
    if (currentSurface === "directory" && directoryRegions !== null) {
      return directoryRegions;
    }
    currentSurface = "directory";
    regions = null;
    for (const key of SESSION_CACHE_KEYS) {
      htmlCache.delete(key);
    }
    htmlCache.delete("directory-body");
    const bodyHtml = renderSessionDirectoryBodyHtml(state);
    surfaceSlot.innerHTML = renderSessionDirectoryHtml(state);
    directoryRegions = {
      refreshButton: surfaceSlot.querySelector<HTMLButtonElement>(".overview-header [data-action='refresh']"),
      body: requireRegion(surfaceSlot, "directory-body"),
      manualInput: surfaceSlot.querySelector<HTMLInputElement>("#merry-open-session-input"),
    };
    htmlCache.set("directory-body", bodyHtml);
    return directoryRegions;
  }

  function ensureSessionSurface(): SessionRegions {
    if (currentSurface === "session" && regions !== null) {
      return regions;
    }
    currentSurface = "session";
    directoryRegions = null;
    pendingDirectoryFocus = null;
    htmlCache.delete("directory-body");
    for (const key of SESSION_CACHE_KEYS) {
      htmlCache.delete(key);
    }
    surfaceSlot.innerHTML = SESSION_SURFACE_HTML;
    regions = {
      agentContextBar: requireRegion(surfaceSlot, "agent-context-bar"),
      bodyShell: requireRegion(surfaceSlot, "body-shell"),
      agentSidebar: requireRegion(surfaceSlot, "agent-sidebar"),
      agentSidebarMeta: requireRegion(surfaceSlot, "agent-sidebar-meta"),
      agentTreeSearch: surfaceSlot.querySelector<HTMLInputElement>("[data-action='agent-tree-search']"),
      agentTreeList: requireRegion(surfaceSlot, "agent-tree-list"),
      agentDrawerBackdrop: surfaceSlot.querySelector<HTMLElement>(".agent-drawer-backdrop"),
      childOriginBanner: requireRegion(surfaceSlot, "child-origin-banner"),
      trajectoryWorkspace: requireRegion(surfaceSlot, "trajectory-workspace"),
      commsWorkspaceShell: requireRegion(surfaceSlot, "comms-workspace-shell"),
      commsSummary: requireRegion(surfaceSlot, "comms-summary"),
      commsSearchInput: surfaceSlot.querySelector<HTMLInputElement>("[data-action='comms-search']"),
      commsSearchClearBtn: surfaceSlot.querySelector<HTMLButtonElement>("[data-action='clear-comms-search']"),
      commsToolbarControls: requireRegion(surfaceSlot, "comms-toolbar-controls"),
      commsWorkspaceBody: requireRegion(surfaceSlot, "comms-workspace-body"),
      summary: requireRegion(surfaceSlot, "summary"),
      timeline: requireRegion(surfaceSlot, "timeline"),
      workspaceGrid: requireRegion(surfaceSlot, "workspace-grid"),
      filterControls: requireRegion(surfaceSlot, "filter-controls"),
      searchInput: surfaceSlot.querySelector<HTMLInputElement>("[data-action='search']"),
      searchCount: surfaceSlot.querySelector<HTMLElement>("[data-slot='search-count']"),
      searchClearBtn: surfaceSlot.querySelector<HTMLButtonElement>("[data-action='clear-search']"),
      ledgerList: requireRegion(surfaceSlot, "ledger-list"),
      unreadPill: requireRegion(surfaceSlot, "unread-pill"),
      inspector: requireRegion(surfaceSlot, "inspector"),
      drawerBackdrop: surfaceSlot.querySelector<HTMLElement>(".drawer-backdrop"),
    };
    return regions;
  }

  function render(
    state: ViewState,
    derived: DerivedTrajectory | null,
    commsGraph: AgentCommsGraph | null = null,
  ): void {
    latestState = state;
    patchHtml("topbar", topbarSlot, renderHeaderHtml(state));
    patchHtml("reconnect", reconnectSlot, renderReconnectBannerHtml(state));
    patchHtml("toast", toastSlot, renderToastHtml(state.toastMessage));
    renderModalRegion(state);

    if (state.route === "directory") {
      const dirSlot = ensureDirectorySurface(state);
      const activeBefore = document.activeElement;
      const loading = Boolean(state.sessionsLoading);
      if (loading && activeBefore !== null && activeBefore === dirSlot.refreshButton) {
        pendingDirectoryFocus = "refresh";
      }
      const nextBodyHtml = renderSessionDirectoryBodyHtml(state);
      const bodyWillPatch = htmlCache.get("directory-body") !== nextBodyHtml;
      if (bodyWillPatch && activeBefore instanceof Element && dirSlot.body.contains(activeBefore)) {
        pendingDirectoryFocus = "retry";
      }
      if (dirSlot.refreshButton !== null) {
        dirSlot.refreshButton.disabled = loading;
      }
      patchHtml("directory-body", dirSlot.body, nextBodyHtml);
      if (!loading && pendingDirectoryFocus !== null) {
        const activeAfter = document.activeElement;
        const focusStranded =
          activeAfter === null
          || activeAfter === document.body
          || !(activeAfter instanceof HTMLElement)
          || !activeAfter.isConnected;
        if (focusStranded) {
          const retryCandidate = pendingDirectoryFocus === "retry"
            ? dirSlot.body.querySelector<HTMLButtonElement>("[role='alert'] [data-action='refresh']")
            : null;
          const retryTarget = retryCandidate !== null && !retryCandidate.disabled ? retryCandidate : null;
          const refreshTarget = dirSlot.refreshButton !== null && !dirSlot.refreshButton.disabled
            ? dirSlot.refreshButton
            : null;
          const fallbackTarget = retryTarget ?? refreshTarget ?? dirSlot.manualInput;
          fallbackTarget?.focus();
        }
        pendingDirectoryFocus = null;
      }
      return;
    }

    if (state.snapshot === null) {
      regions = null;
      directoryRegions = null;
      pendingDirectoryFocus = null;
      htmlCache.delete("directory-body");
      currentSurface = state.connection === "error" && state.errorMessage !== null ? "error" : "loading";
      patchHtml(
        "surface",
        surfaceSlot,
        currentSurface === "error" && state.errorMessage !== null
          ? renderFatalErrorHtml(state.sessionId, state.errorMessage)
          : renderLoadingHtml(state.sessionId),
      );
      return;
    }

    if (derived === null) {
      return;
    }

    const slot = ensureSessionSurface();
    const tree = state.agentTree ?? null;
    const hasAgentSidebar = tree !== null && tree.total_agents > 0;
    const isCommsTab = (state.workspaceTab ?? "trajectory") === "comms";

    patchHtml("agent-context-bar", slot.agentContextBar, renderAgentContextBarHtml(state, tree, commsGraph));
    slot.bodyShell.classList.toggle("has-agent-sidebar", hasAgentSidebar);
    slot.bodyShell.classList.toggle("is-sidebar-collapsed", Boolean(state.agentSidebarCollapsed));
    slot.agentSidebar.classList.toggle("is-open", hasAgentSidebar && Boolean(state.agentDrawerOpen));
    slot.agentDrawerBackdrop?.classList.toggle("is-open", hasAgentSidebar && Boolean(state.agentDrawerOpen));

    if (hasAgentSidebar) {
      patchHtml("agent-sidebar-meta", slot.agentSidebarMeta, renderAgentSidebarMetaHtml(tree, state));
      syncInputValue(slot.agentTreeSearch, "agent-tree-search", state.agentTreeQuery ?? "");
      patchHtml("agent-tree-list", slot.agentTreeList, renderAgentTreeListHtml(state, tree, commsGraph));
    }

    patchHtml(
      "child-origin-banner",
      slot.childOriginBanner,
      isCommsTab ? "" : renderChildOriginBannerHtml(state.activeAgentId ?? null, tree, commsGraph),
    );
    slot.trajectoryWorkspace.hidden = isCommsTab;
    slot.commsWorkspaceShell.hidden = !isCommsTab;

    if (isCommsTab && commsGraph !== null) {
      const commsQuery = state.commsFilter?.query ?? "";
      patchHtml("comms-summary", slot.commsSummary, renderCommsSummaryStripHtml(commsGraph, state));
      syncInputValue(slot.commsSearchInput, "comms-search", commsQuery);
      if (slot.commsSearchClearBtn !== null) {
        slot.commsSearchClearBtn.hidden = commsQuery.length === 0;
      }
      patchHtml("comms-toolbar-controls", slot.commsToolbarControls, renderCommsToolbarControlsHtml(commsGraph, state));
      patchHtml("comms-workspace-body", slot.commsWorkspaceBody, renderCommsWorkspaceBodyHtml(state, tree, commsGraph));
      return;
    }

    patchHtml("summary", slot.summary, renderSummaryHtml(state.snapshot, derived, state));
    patchHtml("timeline", slot.timeline, renderTimelineHtml(derived, state));
    slot.workspaceGrid.classList.toggle("is-wide", state.inspectorWide);
    slot.workspaceGrid.style.setProperty("--inspector-width", `${state.inspectorSplitPercent}%`);
    syncInputValue(slot.searchInput, "search", state.filter.query);
    if (slot.searchCount !== null) {
      const countText = `${derived.visibleRecords.length} / ${derived.modeRecords.length}`;
      if (slot.searchCount.textContent !== countText) {
        slot.searchCount.textContent = countText;
      }
    }
    if (slot.searchClearBtn !== null) {
      slot.searchClearBtn.hidden = state.filter.query.length === 0;
    }
    patchHtml("filter-controls", slot.filterControls, renderFilterControlsHtml(derived, state));
    patchHtml("ledger-list", slot.ledgerList, renderLedgerListHtml(derived, state, commsGraph));
    patchHtml("unread-pill", slot.unreadPill, renderUnreadPillHtml(state));

    slot.inspector.classList.toggle("is-open", state.inspectorDrawerOpen);
    const sameTarget = lastInspectorRecordId === state.selectedRecordId && lastInspectorTab === state.inspectorTab;
    const savedScrollTop = sameTarget
      ? (slot.inspector.querySelector<HTMLElement>(".inspector-body")?.scrollTop ?? 0)
      : 0;
    if (patchHtml("inspector", slot.inspector, renderInspectorHtml(derived, state, commsGraph)) && sameTarget && savedScrollTop > 0) {
      const nextBody = slot.inspector.querySelector<HTMLElement>(".inspector-body");
      if (nextBody !== null) {
        nextBody.scrollTop = savedScrollTop;
      }
    }
    lastInspectorRecordId = state.selectedRecordId;
    lastInspectorTab = state.inspectorTab;
    slot.drawerBackdrop?.classList.toggle("is-open", state.inspectorDrawerOpen);
  }

  function syncInputValue(input: HTMLInputElement | null, action: string, value: string): void {
    if (input !== null && !composingActions.has(action) && input.value !== value) {
      input.value = value;
    }
  }

  function renderModalRegion(state: ViewState): void {
    const nextModal = state.activeModal;
    if (nextModal === null) {
      if (currentModal !== null) {
        currentModal = null;
        htmlCache.delete("modal-results");
        overlaysSlot.innerHTML = "";
        const target = lastFocusBeforeModal;
        lastFocusBeforeModal = null;
        if (target !== null && target.isConnected) {
          target.focus();
        }
      }
      return;
    }

    if (currentModal !== nextModal) {
      if (currentModal === null && document.activeElement instanceof HTMLElement) {
        lastFocusBeforeModal = document.activeElement;
      }
      currentModal = nextModal;
      htmlCache.delete("modal-results");
      overlaysSlot.innerHTML = renderModalFrameHtml(nextModal, state);
      overlaysSlot.querySelector<HTMLElement>("input, button")?.focus();
      return;
    }

    const resultsSlot = overlaysSlot.querySelector<HTMLElement>("[data-slot='modal-results']");
    if (resultsSlot !== null) {
      patchHtml("modal-results", resultsSlot, renderModalBodyHtml(nextModal, state));
    }
  }

  function dispatchInputAction(action: string | undefined, value: string): void {
    if (action === "search") {
      dispatch({ type: "set_query", query: value });
    } else if (action === "agent-tree-search") {
      dispatch({ type: "set_agent_tree_query", query: value });
    } else if (action === "comms-search") {
      dispatch({ type: "set_comms_query", query: value });
    } else if (action === "prompt-search") {
      dispatch({ type: "set_prompt_query", query: value });
    } else if (action === "tools-search") {
      dispatch({ type: "set_tool_catalog_query", query: value });
    }
  }

  function bindDelegatedEvents(): void {
    root.addEventListener("click", (event: MouseEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) {
        return;
      }
      const actionEl = target.closest<HTMLElement | SVGElement>("[data-action]");
      if (actionEl !== null) {
        handleClickAction(actionEl, event);
      }
    });

    root.addEventListener("keydown", (event: KeyboardEvent) => {
      if (event.key !== "Enter" && event.key !== " ") {
        return;
      }
      const target = event.target;
      if (!(target instanceof HTMLElement || target instanceof SVGElement) || target.dataset.action === undefined) {
        return;
      }
      const tag = target.tagName.toUpperCase();
      if (tag === "BUTTON" || tag === "A" || tag === "INPUT" || tag === "SELECT" || tag === "TEXTAREA") {
        return;
      }
      event.preventDefault();
      handleClickAction(target, event);
    });

    root.addEventListener("compositionstart", (event: CompositionEvent) => {
      if (event.target instanceof HTMLInputElement && event.target.dataset.action !== undefined) {
        composingActions.add(event.target.dataset.action);
      }
    });

    root.addEventListener("compositionend", (event: CompositionEvent) => {
      if (event.target instanceof HTMLInputElement && event.target.dataset.action !== undefined) {
        composingActions.delete(event.target.dataset.action);
        dispatchInputAction(event.target.dataset.action, event.target.value);
      }
    });

    root.addEventListener("input", (event: Event) => {
      const target = event.target;
      if (target instanceof HTMLInputElement && target.dataset.action !== undefined && !composingActions.has(target.dataset.action)) {
        dispatchInputAction(target.dataset.action, target.value);
      }
    });

    root.addEventListener("change", (event: Event) => {
      const target = event.target;
      if (!(target instanceof HTMLSelectElement)) {
        return;
      }
      const action = target.dataset.action;
      if (action === "switch-session" && target.value.length > 0) {
        dispatch({ type: "navigate_session", sessionId: target.value });
      } else if (action === "select-tool") {
        dispatch({ type: "set_tool_filter", toolName: target.value.length > 0 ? target.value : null });
      } else if (action === "select-kind") {
        handleKindSelectChange(target.value);
      } else if (action === "comms-agent-filter") {
        dispatch({ type: "set_comms_agent_filter", agentId: target.value.length > 0 ? target.value : null });
      }
    });

    root.addEventListener("submit", (event: SubmitEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLFormElement) || target.dataset.action !== "open-session-form") {
        return;
      }
      event.preventDefault();
      const rawId = target.querySelector<HTMLInputElement>("input[name='sessionId']")?.value.trim() ?? "";
      if (rawId.length > 0) {
        dispatch({ type: "navigate_session", sessionId: rawId });
      }
    });

    bindSplitHandleEvents();
    bindTooltipEvents();
  }

  function handleKindSelectChange(selectedValue: string): void {
    const activeKinds = latestState?.filter.kinds ?? [];
    for (const active of activeKinds) {
      if (active !== selectedValue) {
        dispatch({ type: "toggle_kind", kind: active });
      }
    }
    if (isTrajectoryKind(selectedValue) && !activeKinds.includes(selectedValue)) {
      dispatch({ type: "toggle_kind", kind: selectedValue });
    }
  }

  function handleClickAction(el: HTMLElement | SVGElement, event: Event): void {
    const action = el.dataset.action;
    if (action === undefined) {
      return;
    }
    const simple = SIMPLE_CLICK_ACTIONS[action];
    if (simple !== undefined) {
      dispatch(simple);
      return;
    }

    switch (action) {
      case "navigate-directory":
        event.preventDefault();
        dispatch({ type: "navigate_directory" });
        return;
      case "navigate-session":
        if (el.dataset.sessionId) {
          dispatch({ type: "navigate_session", sessionId: el.dataset.sessionId });
        }
        return;
      case "navigate-agent": {
        const agentId = el.dataset.agentId && el.dataset.agentId.length > 0 ? el.dataset.agentId : null;
        const selectRecordId = el.dataset.recordId;
        dispatch(selectRecordId ? { type: "navigate_agent", agentId, selectRecordId } : { type: "navigate_agent", agentId });
        return;
      }
      case "toggle-agent-node":
        if (el.dataset.agentId) {
          dispatch({ type: "toggle_agent_node_collapsed", agentId: el.dataset.agentId });
        }
        return;
      case "set-workspace-tab":
        if (el.dataset.workspaceTab === "trajectory" || el.dataset.workspaceTab === "comms") {
          dispatch({ type: "set_workspace_tab", tab: el.dataset.workspaceTab });
        }
        return;
      case "set-comms-view-mode":
        if (isCommsViewMode(el.dataset.commsViewMode)) {
          dispatch({ type: "set_comms_view_mode", mode: el.dataset.commsViewMode });
        }
        return;
      case "toggle-comms-kind":
        if (isAgentCommKind(el.dataset.commKind)) {
          dispatch({ type: "toggle_comms_kind", kind: el.dataset.commKind });
        }
        return;
      case "clear-comms-search":
        dispatch({ type: "set_comms_query", query: "" });
        regions?.commsSearchInput?.focus();
        return;
      case "select-comm-edge":
        if (el.dataset.edgeId) {
          dispatch({ type: "select_comm_edge", edgeId: el.dataset.edgeId });
        }
        return;
      case "jump-to-comm-source":
        if (el.dataset.edgeId) {
          dispatch({ type: "jump_to_comm_source", edgeId: el.dataset.edgeId });
        }
        return;
      case "jump-to-comm-agent":
        dispatch({
          type: "jump_to_comm_agent",
          agentId: el.dataset.agentId && el.dataset.agentId.length > 0 ? el.dataset.agentId : null,
        });
        return;
      case "open-comm-for-record":
        if (el.dataset.edgeId) {
          dispatch({ type: "select_comm_edge", edgeId: el.dataset.edgeId });
          dispatch({ type: "set_workspace_tab", tab: "comms" });
        }
        return;
      case "open-modal":
        if (el.dataset.modal === "prompt" || el.dataset.modal === "tools" || el.dataset.modal === "shortcuts") {
          dispatch({ type: "open_modal", modal: el.dataset.modal });
        }
        return;
      case "close-modal-backdrop":
        if (event.target === el) {
          dispatch({ type: "close_modal" });
        }
        return;
      case "set-timeline-scale":
        if (el.dataset.scale === "sequence" || el.dataset.scale === "time") {
          dispatch({ type: "set_timeline_scale", scale: el.dataset.scale });
        }
        return;
      case "set-mode":
        if (isViewMode(el.dataset.mode)) {
          dispatch({ type: "set_mode", mode: el.dataset.mode });
        }
        return;
      case "set-density":
        if (el.dataset.density === "compact" || el.dataset.density === "comfortable") {
          dispatch({ type: "set_density", density: el.dataset.density });
        }
        return;
      case "toggle-lane":
        if (isTrajectoryLane(el.dataset.lane)) {
          dispatch({ type: "toggle_lane", lane: el.dataset.lane });
        }
        return;
      case "toggle-status":
        if (isTrajectoryStatus(el.dataset.status)) {
          dispatch({ type: "toggle_status", status: el.dataset.status });
        }
        return;
      case "clear-search":
        dispatch({ type: "set_query", query: "" });
        regions?.searchInput?.focus();
        return;
      case "toggle-turn":
        if (el.dataset.turnKey !== undefined) {
          dispatch({ type: "toggle_turn_collapsed", turnKey: el.dataset.turnKey });
        }
        return;
      case "toggle-all-turns":
        dispatch({ type: "set_all_turns_collapsed", collapsed: el.dataset.collapseAll === "true" });
        return;
      case "select-ledger":
      case "select-timeline":
      case "select-record":
        if (el.dataset.recordId !== undefined) {
          dispatch({
            type: "select",
            recordId: el.dataset.recordId,
            focusLedger: action !== "select-ledger",
            openDrawer: true,
          });
        }
        return;
      case "set-tab":
        if (isInspectorTab(el.dataset.tab)) {
          dispatch({ type: "set_tab", tab: el.dataset.tab });
        }
        return;
      case "set-render-mode":
        if (el.dataset.recordId !== undefined && (el.dataset.renderMode === "rendered" || el.dataset.renderMode === "raw")) {
          dispatch({ type: "set_record_render_mode", recordId: el.dataset.recordId, mode: el.dataset.renderMode });
        }
        return;
      case "set-json-mode":
        if (el.dataset.recordId !== undefined && (el.dataset.jsonMode === "tree" || el.dataset.jsonMode === "raw")) {
          dispatch({ type: "set_record_render_mode", recordId: el.dataset.recordId, mode: "raw" });
          dispatch({ type: "set_record_json_mode", recordId: el.dataset.recordId, mode: el.dataset.jsonMode });
        }
        return;
      case "load-tool-output":
        if (el.dataset.toolCallId !== undefined) {
          dispatch({ type: "load_tool_output", toolCallId: el.dataset.toolCallId });
        }
        return;
      case "download-tool-output":
        if (el.dataset.toolCallId !== undefined) {
          triggerClientToolOutputDownload(el.dataset.toolCallId, el.dataset.outputKind === "json" ? "json" : "text");
        }
        return;
      case "copy-permalink":
        if (el.dataset.recordId !== undefined) {
          dispatch({ type: "copy_permalink", recordId: el.dataset.recordId });
        }
        return;
      case "copy-text":
      case "copy-prompt-block":
        if (el.dataset.copyText !== undefined) {
          dispatch({
            type: "copy_text",
            text: el.dataset.copyText,
            label: action === "copy-prompt-block" ? "prompt block" : (el.dataset.copyLabel ?? "text"),
          });
        }
        return;
      case "copy-code": {
        const text = el.closest(".md-code-block")?.querySelector("pre code")?.textContent ?? "";
        if (text.length > 0) {
          dispatch({ type: "copy_text", text, label: "code snippet" });
        }
        return;
      }
    }
  }

  function triggerClientToolOutputDownload(toolCallId: string, kind: "text" | "json"): void {
    const loaded = latestState?.toolOutputs.get(toolCallId);
    let content = loaded?.status === "loaded" ? loaded.output.content : null;
    if (content === null && latestState?.snapshot !== null && latestState !== null) {
      const record = latestState.snapshot.records.find((item) => item.tool_call_id === toolCallId);
      if (record?.details.type === "tool" && record.details.tool.output !== null) {
        content = record.details.tool.output.content;
      }
    }
    if (content === null) {
      return;
    }
    const blob = new Blob([content], {
      type: kind === "json" ? "application/json;charset=utf-8" : "text/plain;charset=utf-8",
    });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `${toolCallId.replace(/[^A-Za-z0-9._-]/g, "_")}.${kind === "json" ? "json" : "txt"}`;
    link.click();
    URL.revokeObjectURL(url);
  }

  function bindSplitHandleEvents(): void {
    let dragging = false;
    let currentPercent = 44;

    root.addEventListener("pointerdown", (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLElement) || target.dataset.action !== "split-handle" || regions === null) {
        return;
      }
      dragging = true;
      target.classList.add("is-dragging");
      target.setPointerCapture(event.pointerId);
      event.preventDefault();
    });

    root.addEventListener("pointermove", (event: PointerEvent) => {
      if (!dragging || regions === null) {
        return;
      }
      const rect = regions.workspaceGrid.getBoundingClientRect();
      if (rect.width <= 0) {
        return;
      }
      currentPercent = Math.round(Math.min(68, Math.max(26, ((rect.right - event.clientX) / rect.width) * 100)));
      regions.workspaceGrid.style.setProperty("--inspector-width", `${currentPercent}%`);
    });

    const endDrag = (event: PointerEvent): void => {
      if (!dragging) {
        return;
      }
      dragging = false;
      const handle = root.querySelector<HTMLElement>("[data-action='split-handle']");
      handle?.classList.remove("is-dragging");
      if (handle !== null && handle.hasPointerCapture(event.pointerId)) {
        handle.releasePointerCapture(event.pointerId);
      }
      dispatch({ type: "set_inspector_split", percent: currentPercent });
    };

    root.addEventListener("pointerup", endDrag);
    root.addEventListener("pointercancel", endDrag);
    root.addEventListener("keydown", (event: KeyboardEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLElement) || target.dataset.action !== "split-handle") {
        return;
      }
      if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
        event.preventDefault();
        const base = latestState?.inspectorSplitPercent ?? 44;
        dispatch({ type: "set_inspector_split", percent: Math.min(68, Math.max(26, base + (event.key === "ArrowLeft" ? 4 : -4))) });
      }
    });
  }

  function bindTooltipEvents(): void {
    const show = (target: Element): void => {
      const host = target.closest<HTMLElement | SVGElement>("[data-tooltip-title]");
      if (host === null) {
        return;
      }
      const title = host.dataset.tooltipTitle ?? "";
      const meta = host.dataset.tooltipMeta ?? "";
      const body = host.dataset.tooltipBody ?? "";
      tooltipEl.innerHTML = `
        <strong>${escapeHtml(title)}</strong>
        ${meta.length > 0 ? `<span class="muted">${escapeHtml(meta)}</span>` : ""}
        ${body.length > 0 ? `<span>${escapeHtml(body)}</span>` : ""}`;
      tooltipEl.hidden = false;
      const rect = host.getBoundingClientRect();
      const tipRect = tooltipEl.getBoundingClientRect();
      const left = Math.min(window.innerWidth - tipRect.width - 12, Math.max(12, rect.left + rect.width / 2 - tipRect.width / 2));
      const top = rect.top - tipRect.height - 10 >= 8
        ? rect.top - tipRect.height - 10
        : Math.min(window.innerHeight - tipRect.height - 12, rect.bottom + 10);
      tooltipEl.style.left = `${left}px`;
      tooltipEl.style.top = `${top}px`;
    };
    const hide = (): void => {
      tooltipEl.hidden = true;
    };

    root.addEventListener("mouseover", (event: MouseEvent) => {
      if (event.target instanceof Element) {
        if (event.target.closest("[data-tooltip-title]") !== null) {
          show(event.target);
        } else {
          hide();
        }
      }
    });
    root.addEventListener("focusin", (event: FocusEvent) => {
      if (event.target instanceof Element && event.target.closest("[data-tooltip-title]") !== null) {
        show(event.target);
      }
    });
    root.addEventListener("focusout", hide);
    root.addEventListener("mouseleave", hide);
  }

  return {
    render,
    focusSearch(): void {
      const target = latestState?.workspaceTab === "comms" ? regions?.commsSearchInput : regions?.searchInput;
      target?.focus();
      target?.select();
    },
    scrollRecordIntoView(recordId: string): void {
      if (regions === null) {
        return;
      }
      const row = Array.from(regions.ledgerList.querySelectorAll<HTMLElement>("[data-record-id]")).find(
        (element) => element.dataset.recordId === recordId,
      );
      if (row === undefined) {
        return;
      }
      const bounds = row.getBoundingClientRect();
      window.scrollTo({
        left: window.scrollX,
        top: Math.max(window.scrollY + bounds.top - (window.innerHeight - bounds.height) / 2, 0),
        behavior: "smooth",
      });
    },
    scrollLedgerToBottom(): void {
      window.scrollTo({
        left: window.scrollX,
        top: Math.max(document.documentElement.scrollHeight - window.innerHeight, 0),
        behavior: "smooth",
      });
    },
    isNearBottom(): boolean {
      return document.documentElement.scrollHeight - (window.scrollY + window.innerHeight) <= 160;
    },
    announce(message: string): void {
      announcerEl.textContent = "";
      window.requestAnimationFrame(() => {
        announcerEl.textContent = message;
      });
    },
  };
}

function requireRegion(container: ParentNode, region: string): HTMLElement {
  const element = container.querySelector<HTMLElement>(`[data-region='${region}']`);
  if (element === null) {
    throw new Error(`Missing view region: ${region}`);
  }
  return element;
}

function isViewMode(value: string | undefined): value is ViewMode {
  return value === "turns" || value === "sequence" || value === "calls";
}

function isInspectorTab(value: string | undefined): value is InspectorTab {
  return value === "summary" || value === "payload" || value === "result" || value === "schema" || value === "timing";
}

function isTrajectoryLane(value: string | undefined): value is TrajectoryLane {
  return value !== undefined && (TRAJECTORY_LANE_VALUES as readonly string[]).includes(value);
}

function isTrajectoryStatus(value: string | undefined): value is TrajectoryRecordStatus {
  return value !== undefined && (TRAJECTORY_RECORD_STATUS_VALUES as readonly string[]).includes(value);
}

function isTrajectoryKind(value: string | undefined): value is TrajectoryRecordKind {
  return value !== undefined && (TRAJECTORY_RECORD_KIND_VALUES as readonly string[]).includes(value);
}

function isAgentCommKind(value: string | undefined): value is AgentCommKind {
  return value !== undefined && (AGENT_COMM_KINDS as readonly string[]).includes(value);
}

function isCommsViewMode(value: string | undefined): value is CommsViewMode {
  return value !== undefined && (COMMS_VIEW_MODES as readonly string[]).includes(value);
}
