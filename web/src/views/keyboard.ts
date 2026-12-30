import {
  INSPECTOR_TABS,
  type DerivedTrajectory,
  type ViewAction,
  type ViewState,
} from "../model/types.js";
import type { TrajectoryRecord } from "../trajectory-contract.js";
import { formatJsonContent } from "../trajectory-format.js";

export interface KeyboardEventLike {
  readonly key: string;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly altKey: boolean;
  readonly shiftKey: boolean;
  readonly isComposing: boolean;
  readonly targetIsEditable: boolean;
}

/** Adapts a browser `KeyboardEvent` into a testable `KeyboardEventLike` snapshot. */
export function fromDomKeyboardEvent(event: KeyboardEvent): KeyboardEventLike {
  const target = event.target;
  let targetIsEditable = false;
  if (target instanceof HTMLElement) {
    const tag = target.tagName.toUpperCase();
    targetIsEditable = tag === "INPUT"
      || tag === "TEXTAREA"
      || tag === "SELECT"
      || target.isContentEditable;
  }
  return {
    key: event.key,
    ctrlKey: event.ctrlKey,
    metaKey: event.metaKey,
    altKey: event.altKey,
    shiftKey: event.shiftKey,
    isComposing: event.isComposing,
    targetIsEditable,
  };
}

/**
 * Resolves a global keyboard shortcut into a typed `ViewAction`, or `null` when
 * the key should be left to the browser (e.g. typing in an input or IME composition).
 */
export function resolveKeyboardAction(
  event: KeyboardEventLike,
  state: ViewState,
  derived: DerivedTrajectory | null,
): ViewAction | null {
  if (event.isComposing) {
    return null;
  }

  const lowerKey = event.key.toLocaleLowerCase();

  if ((event.metaKey || event.ctrlKey) && !event.altKey && lowerKey === "k") {
    return state.route === "session" ? { type: "focus_search" } : null;
  }

  if (event.key === "Escape") {
    if (state.activeModal !== null) {
      return { type: "close_modal" };
    }
    if (state.inspectorDrawerOpen) {
      return { type: "set_inspector_drawer", open: false };
    }
    if (state.filter.query.length > 0) {
      return { type: "set_query", query: "" };
    }
    if (state.selectedRecordId !== null) {
      return { type: "clear_selection" };
    }
    return null;
  }

  if (event.targetIsEditable || event.ctrlKey || event.metaKey || event.altKey) {
    return null;
  }

  if (state.activeModal !== null) {
    return null;
  }

  if (event.key === "?") {
    return { type: "open_modal", modal: "shortcuts" };
  }

  if (event.key === "t") {
    return { type: "cycle_theme" };
  }

  if (state.route !== "session") {
    return null;
  }

  if (event.key === "/") {
    return { type: "focus_search" };
  }
  if (event.key === "j" || event.key === "ArrowDown") {
    return { type: "select_relative", delta: 1 };
  }
  if (event.key === "k" || event.key === "ArrowUp") {
    return { type: "select_relative", delta: -1 };
  }
  if (event.key === "Home") {
    return { type: "select_boundary", edge: "first" };
  }
  if (event.key === "End") {
    return { type: "select_boundary", edge: "last" };
  }
  if (event.key === "]") {
    return { type: "jump_turn", direction: 1 };
  }
  if (event.key === "[") {
    return { type: "jump_turn", direction: -1 };
  }
  if (event.key === "e") {
    return { type: "jump_error", direction: 1 };
  }
  if (event.key === "E") {
    return { type: "jump_error", direction: -1 };
  }
  if (event.key === "f") {
    return { type: "toggle_follow_live" };
  }

  if (event.key >= "1" && event.key <= "5") {
    const tab = INSPECTOR_TABS[Number(event.key) - 1];
    return tab === undefined ? null : { type: "set_tab", tab };
  }

  if (event.key === "c") {
    return buildCopyActionForSelected(state, derived);
  }

  return null;
}

/** Extracts the highest-signal copyable text for the currently selected record and tab. */
export function extractCopyableRecordText(
  record: TrajectoryRecord,
  state: ViewState,
): { readonly text: string; readonly label: string } | null {
  if (record.details.type === "message") {
    return { text: record.details.content, label: "message" };
  }
  if (record.details.type === "tool") {
    if (state.inspectorTab === "result") {
      const loaded = record.tool_call_id === null
        ? undefined
        : state.toolOutputs.get(record.tool_call_id);
      if (loaded?.status === "loaded") {
        return { text: loaded.output.content, label: "tool output" };
      }
      if (record.details.tool.output !== null) {
        return { text: record.details.tool.output.content, label: "tool output" };
      }
    }
    const rawArgs = record.details.tool.arguments_json.length > 0
      ? formatJsonContent(record.details.tool.arguments_json)
      : JSON.stringify(record.details.tool.arguments, null, 2);
    return { text: rawArgs, label: "tool arguments" };
  }
  if (record.diagnostic !== null) {
    return {
      text: `${record.diagnostic.code}: ${record.diagnostic.message}`,
      label: "diagnostic",
    };
  }
  if (record.summary !== null) {
    return { text: record.summary, label: "event summary" };
  }
  return { text: record.id, label: "record ID" };
}

function buildCopyActionForSelected(
  state: ViewState,
  derived: DerivedTrajectory | null,
): ViewAction | null {
  if (derived === null || state.selectedRecordId === null) {
    return null;
  }
  const record = derived.recordById.get(state.selectedRecordId);
  if (record === undefined) {
    return null;
  }
  const copyable = extractCopyableRecordText(record, state);
  return copyable === null
    ? null
    : { type: "copy_text", text: copyable.text, label: copyable.label };
}
