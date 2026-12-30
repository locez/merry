import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_FILTER, deriveTrajectoryView } from "../dist/model/filter-model.js";
import { resolveKeyboardAction } from "../dist/views/keyboard.js";

function baseEvent(key, overrides = {}) {
  return {
    key,
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    isComposing: false,
    targetIsEditable: false,
    ...overrides,
  };
}

function baseState(overrides = {}) {
  const snapshot = {
    session_id: "sess-keys",
    revision: 2n,
    latest_sequence: 2n,
    closed: false,
    prompt: { stable_blocks: [], dynamic_context_count: 0n, latest_dynamic_sequence: null },
    tool_specs: [],
    records: [
      {
        id: "u-1",
        lane: "input",
        kind: "user_input",
        label: "User input",
        summary: "hello",
        status: "completed",
        start_sequence: 1n,
        sequence_order: 0,
        turn_id: 1n,
        end_sequence: 1n,
        parent_id: null,
        tool_call_id: null,
        diagnostic: null,
        started_at_ms: null,
        finished_at_ms: null,
        details: { type: "message", content: "hello world" },
      },
    ],
  };

  return {
    route: "session",
    sessionId: "sess-keys",
    snapshot,
    sessions: [],
    capabilities: null,
    selectedRecordId: "u-1",
    connection: "live",
    errorMessage: null,
    mode: "turns",
    density: "comfortable",
    theme: "system",
    timelineScale: "sequence",
    timelineCollapsed: false,
    inspectorTab: "summary",
    filter: DEFAULT_FILTER,
    followLive: true,
    unreadCount: 0,
    collapsedTurns: new Set(),
    inspectorWide: false,
    inspectorSplitPercent: 44,
    inspectorDrawerOpen: false,
    activeModal: null,
    promptQuery: "",
    toolCatalogQuery: "",
    renderModeByRecord: new Map(),
    jsonModeByRecord: new Map(),
    toolOutputs: new Map(),
    visibleLimit: 120,
    toastMessage: null,
    ...overrides,
  };
}

test("resolves navigation, tab, theme, follow, copy, and modal keyboard shortcuts", () => {
  const state = baseState();
  const derived = deriveTrajectoryView(state.snapshot, {
    mode: state.mode,
    filter: state.filter,
    timelineScale: state.timelineScale,
    selectedRecordId: state.selectedRecordId,
  });

  assert.deepEqual(resolveKeyboardAction(baseEvent("j"), state, derived), { type: "select_relative", delta: 1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("ArrowUp"), state, derived), { type: "select_relative", delta: -1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("Home"), state, derived), { type: "select_boundary", edge: "first" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("End"), state, derived), { type: "select_boundary", edge: "last" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("]"), state, derived), { type: "jump_turn", direction: 1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("["), state, derived), { type: "jump_turn", direction: -1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("e"), state, derived), { type: "jump_error", direction: 1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("E", { shiftKey: true }), state, derived), { type: "jump_error", direction: -1 });
  assert.deepEqual(resolveKeyboardAction(baseEvent("/"), state, derived), { type: "focus_search" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("k", { metaKey: true, targetIsEditable: true }), state, derived), { type: "focus_search" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("3"), state, derived), { type: "set_tab", tab: "result" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("f"), state, derived), { type: "toggle_follow_live" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("t"), state, derived), { type: "cycle_theme" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("?"), state, derived), { type: "open_modal", modal: "shortcuts" });
  assert.deepEqual(resolveKeyboardAction(baseEvent("c"), state, derived), {
    type: "copy_text",
    text: "hello world",
    label: "message",
  });
});

test("ignores single-key shortcuts during IME composition or while editing inputs", () => {
  const state = baseState();
  assert.equal(resolveKeyboardAction(baseEvent("j", { isComposing: true }), state, null), null);
  assert.equal(resolveKeyboardAction(baseEvent("Escape", { isComposing: true }), state, null), null);
  assert.equal(resolveKeyboardAction(baseEvent("j", { targetIsEditable: true }), state, null), null);
  assert.equal(resolveKeyboardAction(baseEvent("/", { targetIsEditable: true }), state, null), null);
  assert.equal(resolveKeyboardAction(baseEvent("c", { ctrlKey: true }), state, null), null);
});

test("Escape follows deterministic dismiss cascade (modal -> drawer -> search -> selection)", () => {
  const withModal = baseState({ activeModal: "prompt", inspectorDrawerOpen: true, filter: { ...DEFAULT_FILTER, query: "err" } });
  assert.deepEqual(resolveKeyboardAction(baseEvent("Escape"), withModal, null), { type: "close_modal" });

  const withDrawer = baseState({ inspectorDrawerOpen: true, filter: { ...DEFAULT_FILTER, query: "err" } });
  assert.deepEqual(resolveKeyboardAction(baseEvent("Escape"), withDrawer, null), { type: "set_inspector_drawer", open: false });

  const withQuery = baseState({ filter: { ...DEFAULT_FILTER, query: "err" } });
  assert.deepEqual(resolveKeyboardAction(baseEvent("Escape", { targetIsEditable: true }), withQuery, null), { type: "set_query", query: "" });

  const withSelection = baseState();
  assert.deepEqual(resolveKeyboardAction(baseEvent("Escape"), withSelection, null), { type: "clear_selection" });

  const cleared = baseState({ selectedRecordId: null });
  assert.equal(resolveKeyboardAction(baseEvent("Escape"), cleared, null), null);
});
