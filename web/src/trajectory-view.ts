import type {
  DerivedTrajectory,
  InspectorTab,
  ModalKind,
  ViewAction,
  ViewMode,
  ViewState,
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
  renderSessionDirectoryHtml,
  renderToastHtml,
} from "./views/overlays-view.js";
import { renderSummaryHtml } from "./views/summary-view.js";
import { renderTimelineHtml } from "./views/timeline-view.js";

export type { ViewAction, ViewState } from "./model/types.js";

export interface TrajectoryViewController {
  render(state: ViewState, derived: DerivedTrajectory | null): void;
  focusSearch(): void;
  scrollRecordIntoView(recordId: string): void;
  scrollLedgerToBottom(): void;
  isNearBottom(): boolean;
  announce(message: string): void;
}

type SurfaceMode = "none" | "loading" | "error" | "directory" | "session";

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
  let searchComposing = false;
  let lastInspectorRecordId: string | null = null;
  let lastInspectorTab: InspectorTab | null = null;

  const htmlCache = new Map<string, string>();

  // Persistent session sub-region refs (mounted once per session surface)
  let summarySlot: HTMLElement | null = null;
  let timelineSlot: HTMLElement | null = null;
  let workspaceGridEl: HTMLElement | null = null;
  let filterControlsSlot: HTMLElement | null = null;
  let searchInputEl: HTMLInputElement | null = null;
  let searchCountSlot: HTMLElement | null = null;
  let searchClearBtn: HTMLButtonElement | null = null;
  let ledgerListSlot: HTMLElement | null = null;
  let unreadPillSlot: HTMLElement | null = null;
  let inspectorSlot: HTMLElement | null = null;
  let drawerBackdropEl: HTMLElement | null = null;

  bindDelegatedEvents();

  function patchHtml(key: string, element: HTMLElement, nextHtml: string): boolean {
    if (htmlCache.get(key) === nextHtml) {
      return false;
    }
    htmlCache.set(key, nextHtml);
    element.innerHTML = nextHtml;
    return true;
  }

  function ensureSessionSurface(): void {
    if (currentSurface === "session") {
      return;
    }
    currentSurface = "session";
    htmlCache.delete("surface");
    htmlCache.delete("summary");
    htmlCache.delete("timeline");
    htmlCache.delete("filter-controls");
    htmlCache.delete("ledger-list");
    htmlCache.delete("unread-pill");
    htmlCache.delete("inspector");

    surfaceSlot.innerHTML = `
      <div data-region="summary"></div>
      <div data-region="timeline"></div>
      <div class="workspace-grid" data-region="workspace-grid">
        <section class="ledger-panel" id="ledger-main" aria-label="Trajectory ledger">
          <div class="filter-bar">
            <div class="filter-bar-row">
              <div class="search-box">
                <input
                  type="search"
                  class="search-input"
                  data-action="search"
                  placeholder="Search events, tools, args, errors... (/)"
                  aria-label="Search trajectory events"
                />
                <span class="search-count" data-slot="search-count">0 / 0</span>
                <button
                  type="button"
                  class="search-clear"
                  data-action="clear-search"
                  aria-label="Clear search"
                  title="Clear search"
                  hidden
                >&times;</button>
              </div>
            </div>
            <div data-region="filter-controls"></div>
          </div>
          <div class="ledger-list" role="listbox" aria-label="Trajectory events" data-region="ledger-list"></div>
          <div data-region="unread-pill"></div>
        </section>
        <div
          class="split-handle"
          role="separator"
          aria-orientation="vertical"
          aria-label="Resize inspector panel"
          tabindex="0"
          data-action="split-handle"
        ></div>
        <aside class="inspector-panel" aria-label="Record inspector" data-region="inspector"></aside>
      </div>
      <div class="drawer-backdrop" data-action="close-drawer"></div>`;

    summarySlot = requireRegion(surfaceSlot, "summary");
    timelineSlot = requireRegion(surfaceSlot, "timeline");
    workspaceGridEl = requireRegion(surfaceSlot, "workspace-grid");
    filterControlsSlot = requireRegion(surfaceSlot, "filter-controls");
    searchInputEl = surfaceSlot.querySelector<HTMLInputElement>("[data-action='search']");
    searchCountSlot = surfaceSlot.querySelector<HTMLElement>("[data-slot='search-count']");
    searchClearBtn = surfaceSlot.querySelector<HTMLButtonElement>("[data-action='clear-search']");
    ledgerListSlot = requireRegion(surfaceSlot, "ledger-list");
    unreadPillSlot = requireRegion(surfaceSlot, "unread-pill");
    inspectorSlot = requireRegion(surfaceSlot, "inspector");
    drawerBackdropEl = surfaceSlot.querySelector<HTMLElement>(".drawer-backdrop");
  }

  function render(state: ViewState, derived: DerivedTrajectory | null): void {
    latestState = state;
    patchHtml("topbar", topbarSlot, renderHeaderHtml(state));
    patchHtml("reconnect", reconnectSlot, renderReconnectBannerHtml(state));
    patchHtml("toast", toastSlot, renderToastHtml(state.toastMessage));

    renderModalRegion(state);

    if (state.route === "directory") {
      currentSurface = "directory";
      patchHtml("surface", surfaceSlot, renderSessionDirectoryHtml(state));
      return;
    }

    if (state.snapshot === null) {
      if (state.connection === "error" && state.errorMessage !== null) {
        currentSurface = "error";
        patchHtml("surface", surfaceSlot, renderFatalErrorHtml(state.sessionId, state.errorMessage));
      } else {
        currentSurface = "loading";
        patchHtml("surface", surfaceSlot, renderLoadingHtml(state.sessionId));
      }
      return;
    }

    if (derived === null) {
      return;
    }

    ensureSessionSurface();

    if (summarySlot !== null) {
      patchHtml("summary", summarySlot, renderSummaryHtml(state.snapshot, derived, state));
    }
    if (timelineSlot !== null) {
      patchHtml("timeline", timelineSlot, renderTimelineHtml(derived, state));
    }
    if (workspaceGridEl !== null) {
      workspaceGridEl.classList.toggle("is-wide", state.inspectorWide);
      workspaceGridEl.style.setProperty("--inspector-width", `${state.inspectorSplitPercent}%`);
    }
    if (searchInputEl !== null && !searchComposing && searchInputEl.value !== state.filter.query) {
      searchInputEl.value = state.filter.query;
    }
    if (searchCountSlot !== null) {
      const countText = `${derived.visibleRecords.length} / ${derived.modeRecords.length}`;
      if (searchCountSlot.textContent !== countText) {
        searchCountSlot.textContent = countText;
      }
    }
    if (searchClearBtn !== null) {
      searchClearBtn.hidden = state.filter.query.length === 0;
    }
    if (filterControlsSlot !== null) {
      patchHtml("filter-controls", filterControlsSlot, renderFilterControlsHtml(derived, state));
    }
    if (ledgerListSlot !== null) {
      patchHtml("ledger-list", ledgerListSlot, renderLedgerListHtml(derived, state));
    }
    if (unreadPillSlot !== null) {
      patchHtml("unread-pill", unreadPillSlot, renderUnreadPillHtml(state));
    }
    if (inspectorSlot !== null) {
      inspectorSlot.classList.toggle("is-open", state.inspectorDrawerOpen);
      const nextInspectorHtml = renderInspectorHtml(derived, state);
      const sameTarget = lastInspectorRecordId === state.selectedRecordId
        && lastInspectorTab === state.inspectorTab;
      const previousBody = inspectorSlot.querySelector<HTMLElement>(".inspector-body");
      const savedScrollTop = sameTarget && previousBody !== null ? previousBody.scrollTop : 0;

      const changed = patchHtml("inspector", inspectorSlot, nextInspectorHtml);
      if (changed && sameTarget && savedScrollTop > 0) {
        const nextBody = inspectorSlot.querySelector<HTMLElement>(".inspector-body");
        if (nextBody !== null) {
          nextBody.scrollTop = savedScrollTop;
        }
      }
      lastInspectorRecordId = state.selectedRecordId;
      lastInspectorTab = state.inspectorTab;
    }
    if (drawerBackdropEl !== null) {
      drawerBackdropEl.classList.toggle("is-open", state.inspectorDrawerOpen);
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
      const focusTarget = overlaysSlot.querySelector<HTMLElement>("input, button");
      focusTarget?.focus();
      return;
    }

    const resultsSlot = overlaysSlot.querySelector<HTMLElement>("[data-slot='modal-results']");
    if (resultsSlot !== null) {
      patchHtml("modal-results", resultsSlot, renderModalBodyHtml(nextModal, state));
    }
  }

  function bindDelegatedEvents(): void {
    root.addEventListener("click", (event: MouseEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) {
        return;
      }
      const actionEl = target.closest<HTMLElement>("[data-action]");
      if (actionEl === null) {
        return;
      }
      handleClickAction(actionEl, event);
    });

    root.addEventListener("compositionstart", (event: CompositionEvent) => {
      if (event.target instanceof HTMLInputElement && event.target.dataset.action === "search") {
        searchComposing = true;
      }
    });

    root.addEventListener("compositionend", (event: CompositionEvent) => {
      if (event.target instanceof HTMLInputElement && event.target.dataset.action === "search") {
        searchComposing = false;
        dispatch({ type: "set_query", query: event.target.value });
      }
    });

    root.addEventListener("input", (event: Event) => {
      const target = event.target;
      if (!(target instanceof HTMLInputElement)) {
        return;
      }
      const action = target.dataset.action;
      if (action === "search") {
        if (!searchComposing) {
          dispatch({ type: "set_query", query: target.value });
        }
      } else if (action === "prompt-search") {
        dispatch({ type: "set_prompt_query", query: target.value });
      } else if (action === "tools-search") {
        dispatch({ type: "set_tool_catalog_query", query: target.value });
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
      }
    });

    root.addEventListener("submit", (event: SubmitEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLFormElement) || target.dataset.action !== "open-session-form") {
        return;
      }
      event.preventDefault();
      const input = target.querySelector<HTMLInputElement>("input[name='sessionId']");
      const rawId = input?.value.trim() ?? "";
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

  function handleClickAction(el: HTMLElement, event: MouseEvent): void {
    const action = el.dataset.action;
    if (action === undefined) {
      return;
    }

    switch (action) {
      case "navigate-directory":
        event.preventDefault();
        dispatch({ type: "navigate_directory" });
        return;
      case "navigate-session": {
        const sessionId = el.dataset.sessionId;
        if (sessionId !== undefined && sessionId.length > 0) {
          dispatch({ type: "navigate_session", sessionId });
        }
        return;
      }
      case "refresh":
        dispatch({ type: "refresh" });
        return;
      case "cycle-theme":
        dispatch({ type: "cycle_theme" });
        return;
      case "toggle-follow":
        dispatch({ type: "toggle_follow_live" });
        return;
      case "jump-latest":
        dispatch({ type: "jump_latest" });
        return;
      case "export-json":
        dispatch({ type: "export_json" });
        return;
      case "export-markdown":
        dispatch({ type: "export_markdown" });
        return;
      case "open-modal": {
        const modal = el.dataset.modal;
        if (modal === "prompt" || modal === "tools" || modal === "shortcuts") {
          dispatch({ type: "open_modal", modal });
        }
        return;
      }
      case "close-modal":
        dispatch({ type: "close_modal" });
        return;
      case "close-modal-backdrop":
        if (event.target === el) {
          dispatch({ type: "close_modal" });
        }
        return;
      case "toggle-timeline":
        dispatch({ type: "toggle_timeline" });
        return;
      case "set-timeline-scale": {
        const scale = el.dataset.scale;
        if (scale === "sequence" || scale === "time") {
          dispatch({ type: "set_timeline_scale", scale });
        }
        return;
      }
      case "set-mode": {
        const mode = el.dataset.mode;
        if (isViewMode(mode)) {
          dispatch({ type: "set_mode", mode });
        }
        return;
      }
      case "set-density": {
        const density = el.dataset.density;
        if (density === "compact" || density === "comfortable") {
          dispatch({ type: "set_density", density });
        }
        return;
      }
      case "toggle-lane": {
        const lane = el.dataset.lane;
        if (isTrajectoryLane(lane)) {
          dispatch({ type: "toggle_lane", lane });
        }
        return;
      }
      case "toggle-status": {
        const status = el.dataset.status;
        if (isTrajectoryStatus(status)) {
          dispatch({ type: "toggle_status", status });
        }
        return;
      }
      case "toggle-errors":
        dispatch({ type: "toggle_errors_only" });
        return;
      case "reset-filters":
        dispatch({ type: "reset_filters" });
        return;
      case "clear-search":
        dispatch({ type: "set_query", query: "" });
        searchInputEl?.focus();
        return;
      case "toggle-turn": {
        const turnKey = el.dataset.turnKey;
        if (turnKey !== undefined) {
          dispatch({ type: "toggle_turn_collapsed", turnKey });
        }
        return;
      }
      case "toggle-all-turns":
        dispatch({ type: "set_all_turns_collapsed", collapsed: el.dataset.collapseAll === "true" });
        return;
      case "select-ledger": {
        const recordId = el.dataset.recordId;
        if (recordId !== undefined) {
          dispatch({ type: "select", recordId, focusLedger: false, openDrawer: true });
        }
        return;
      }
      case "select-timeline": {
        const recordId = el.dataset.recordId;
        if (recordId !== undefined) {
          dispatch({ type: "select", recordId, focusLedger: true, openDrawer: true });
        }
        return;
      }
      case "select-record": {
        const recordId = el.dataset.recordId;
        if (recordId !== undefined) {
          dispatch({ type: "select", recordId, focusLedger: true, openDrawer: true });
        }
        return;
      }
      case "clear-selection":
        dispatch({ type: "clear_selection" });
        return;
      case "close-drawer":
        dispatch({ type: "set_inspector_drawer", open: false });
        return;
      case "toggle-inspector-wide":
        dispatch({ type: "toggle_inspector_wide" });
        return;
      case "set-tab": {
        const tab = el.dataset.tab;
        if (isInspectorTab(tab)) {
          dispatch({ type: "set_tab", tab });
        }
        return;
      }
      case "set-render-mode": {
        const recordId = el.dataset.recordId;
        const mode = el.dataset.renderMode;
        if (recordId !== undefined && (mode === "rendered" || mode === "raw")) {
          dispatch({ type: "set_record_render_mode", recordId, mode });
        }
        return;
      }
      case "set-json-mode": {
        const recordId = el.dataset.recordId;
        const mode = el.dataset.jsonMode;
        if (recordId !== undefined && (mode === "tree" || mode === "raw")) {
          dispatch({ type: "set_record_render_mode", recordId, mode: "raw" });
          dispatch({ type: "set_record_json_mode", recordId, mode });
        }
        return;
      }
      case "load-tool-output": {
        const toolCallId = el.dataset.toolCallId;
        if (toolCallId !== undefined) {
          dispatch({ type: "load_tool_output", toolCallId });
        }
        return;
      }
      case "download-tool-output": {
        const toolCallId = el.dataset.toolCallId;
        const kind = el.dataset.outputKind === "json" ? "json" : "text";
        if (toolCallId !== undefined) {
          triggerClientToolOutputDownload(toolCallId, kind);
        }
        return;
      }
      case "load-more":
        dispatch({ type: "load_more_records" });
        return;
      case "copy-permalink": {
        const recordId = el.dataset.recordId;
        if (recordId !== undefined) {
          dispatch({ type: "copy_permalink", recordId });
        }
        return;
      }
      case "copy-text": {
        const text = el.dataset.copyText;
        const label = el.dataset.copyLabel ?? "text";
        if (text !== undefined) {
          dispatch({ type: "copy_text", text, label });
        }
        return;
      }
      case "copy-prompt-block": {
        const text = el.dataset.copyText;
        if (text !== undefined) {
          dispatch({ type: "copy_text", text, label: "prompt block" });
        }
        return;
      }
      case "copy-code": {
        const codeEl = el.closest(".md-code-block")?.querySelector("pre code");
        const text = codeEl?.textContent ?? "";
        if (text.length > 0) {
          dispatch({ type: "copy_text", text, label: "code snippet" });
        }
        return;
      }
      default:
        return;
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
    const ext = kind === "json" ? "json" : "txt";
    const mime = kind === "json" ? "application/json;charset=utf-8" : "text/plain;charset=utf-8";
    const blob = new Blob([content], { type: mime });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `${toolCallId.replace(/[^A-Za-z0-9._-]/g, "_")}.${ext}`;
    link.click();
    URL.revokeObjectURL(url);
  }

  function bindSplitHandleEvents(): void {
    let dragging = false;
    let currentPercent = 44;

    root.addEventListener("pointerdown", (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLElement) || target.dataset.action !== "split-handle") {
        return;
      }
      if (workspaceGridEl === null) {
        return;
      }
      dragging = true;
      target.classList.add("is-dragging");
      target.setPointerCapture(event.pointerId);
      event.preventDefault();
    });

    root.addEventListener("pointermove", (event: PointerEvent) => {
      if (!dragging || workspaceGridEl === null) {
        return;
      }
      const rect = workspaceGridEl.getBoundingClientRect();
      if (rect.width <= 0) {
        return;
      }
      const fromRight = rect.right - event.clientX;
      currentPercent = Math.round(Math.min(68, Math.max(26, (fromRight / rect.width) * 100)));
      workspaceGridEl.style.setProperty("--inspector-width", `${currentPercent}%`);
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
        const next = Math.min(68, Math.max(26, base + (event.key === "ArrowLeft" ? 4 : -4)));
        dispatch({ type: "set_inspector_split", percent: next });
      }
    });
  }

  function bindTooltipEvents(): void {
    const show = (target: Element): void => {
      const host = target.closest<HTMLElement>("[data-tooltip-title]");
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
      const left = Math.min(
        window.innerWidth - tipRect.width - 12,
        Math.max(12, rect.left + rect.width / 2 - tipRect.width / 2),
      );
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
      searchInputEl?.focus();
      searchInputEl?.select();
    },
    scrollRecordIntoView(recordId: string): void {
      if (ledgerListSlot === null) {
        return;
      }
      const row = Array.from(ledgerListSlot.querySelectorAll<HTMLElement>("[data-record-id]")).find(
        (element) => element.dataset.recordId === recordId,
      );
      if (row === undefined) {
        return;
      }
      const bounds = row.getBoundingClientRect();
      const targetTop = window.scrollY + bounds.top - (window.innerHeight - bounds.height) / 2;
      window.scrollTo({
        left: window.scrollX,
        top: Math.max(targetTop, 0),
        behavior: "smooth",
      });
    },
    scrollLedgerToBottom(): void {
      const targetTop = document.documentElement.scrollHeight - window.innerHeight;
      window.scrollTo({
        left: window.scrollX,
        top: Math.max(targetTop, 0),
        behavior: "smooth",
      });
    },
    isNearBottom(): boolean {
      const remaining = document.documentElement.scrollHeight - (window.scrollY + window.innerHeight);
      return remaining <= 160;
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
  return value === "summary"
    || value === "payload"
    || value === "result"
    || value === "schema"
    || value === "timing";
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
