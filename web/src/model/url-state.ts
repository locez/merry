import {
  TRAJECTORY_LANE_VALUES,
  TRAJECTORY_RECORD_KIND_VALUES,
  TRAJECTORY_RECORD_STATUS_VALUES,
  type TrajectoryLane,
  type TrajectoryRecordKind,
  type TrajectoryRecordStatus,
} from "../trajectory-contract.js";
import {
  DENSITY_MODES,
  INSPECTOR_TABS,
  TIMELINE_SCALE_MODES,
  VIEW_MODES,
  type DensityMode,
  type FilterState,
  type InspectorTab,
  type TimelineScaleMode,
  type ViewMode,
} from "./types.js";

export interface UrlViewState {
  readonly mode: ViewMode;
  readonly density: DensityMode;
  readonly timelineScale: TimelineScaleMode;
  readonly filter: FilterState;
  readonly selectedRecordId: string | null;
  readonly inspectorTab: InspectorTab;
}

export interface UrlStatePatch {
  readonly mode?: ViewMode;
  readonly density?: DensityMode;
  readonly timelineScale?: TimelineScaleMode;
  readonly filter?: Partial<FilterState>;
  readonly selectedRecordId?: string | null;
  readonly inspectorTab?: InspectorTab;
}

export interface SerializedUrlState {
  readonly search: string;
  readonly hash: string;
}

export const DEFAULT_URL_DEFAULTS = {
  mode: "turns" as ViewMode,
  density: "comfortable" as DensityMode,
  timelineScale: "sequence" as TimelineScaleMode,
  inspectorTab: "summary" as InspectorTab,
} as const;

/** Parses URL query and hash parameters into a validated partial view-state patch. */
export function parseUrlState(search: string, hash: string): UrlStatePatch {
  const params = new URLSearchParams(search.startsWith("?") ? search.slice(1) : search);

  const mode = parseChoice(params.get("mode"), VIEW_MODES);
  const density = parseChoice(params.get("density"), DENSITY_MODES);
  const timelineScale = parseChoice(params.get("scale"), TIMELINE_SCALE_MODES);

  const lanes = parseChoiceList(params.get("lane"), TRAJECTORY_LANE_VALUES);
  const statuses = parseChoiceList(params.get("status"), TRAJECTORY_RECORD_STATUS_VALUES);
  const kinds = parseChoiceList(params.get("kind"), TRAJECTORY_RECORD_KIND_VALUES);
  const rawTool = params.get("tool")?.trim() ?? "";
  const toolName = rawTool.length > 0 && /^[A-Za-z_][A-Za-z0-9_-]{0,63}$/.test(rawTool)
    ? rawTool
    : undefined;
  const rawErrors = params.get("errors");
  const errorsOnly = rawErrors === "1" || rawErrors === "true" ? true : undefined;
  const rawQuery = params.get("q");
  const query = rawQuery !== null && rawQuery.length > 0 ? rawQuery : undefined;

  const filterPatch: {
    lanes?: readonly TrajectoryLane[];
    statuses?: readonly TrajectoryRecordStatus[];
    kinds?: readonly TrajectoryRecordKind[];
    toolName?: string | null;
    errorsOnly?: boolean;
    query?: string;
  } = {};
  if (lanes !== undefined) {
    filterPatch.lanes = lanes;
  }
  if (statuses !== undefined) {
    filterPatch.statuses = statuses;
  }
  if (kinds !== undefined) {
    filterPatch.kinds = kinds;
  }
  if (toolName !== undefined) {
    filterPatch.toolName = toolName;
  }
  if (errorsOnly !== undefined) {
    filterPatch.errorsOnly = errorsOnly;
  }
  if (query !== undefined) {
    filterPatch.query = query;
  }

  const parsedHash = parseHashFragment(hash);

  const patch: {
    mode?: ViewMode;
    density?: DensityMode;
    timelineScale?: TimelineScaleMode;
    filter?: Partial<FilterState>;
    selectedRecordId?: string | null;
    inspectorTab?: InspectorTab;
  } = {};
  if (mode !== undefined) {
    patch.mode = mode;
  }
  if (density !== undefined) {
    patch.density = density;
  }
  if (timelineScale !== undefined) {
    patch.timelineScale = timelineScale;
  }
  if (Object.keys(filterPatch).length > 0) {
    patch.filter = filterPatch;
  }
  if (parsedHash.selectedRecordId !== undefined) {
    patch.selectedRecordId = parsedHash.selectedRecordId;
  }
  if (parsedHash.inspectorTab !== undefined) {
    patch.inspectorTab = parsedHash.inspectorTab;
  }
  return patch;
}

/** Serializes non-default view state into clean query and hash strings. */
export function serializeUrlState(state: UrlViewState): SerializedUrlState {
  const query = new URLSearchParams();
  if (state.mode !== DEFAULT_URL_DEFAULTS.mode) {
    query.set("mode", state.mode);
  }
  if (state.density !== DEFAULT_URL_DEFAULTS.density) {
    query.set("density", state.density);
  }
  if (state.timelineScale !== DEFAULT_URL_DEFAULTS.timelineScale) {
    query.set("scale", state.timelineScale);
  }
  if (state.filter.lanes.length > 0) {
    query.set("lane", canonicalJoin(state.filter.lanes, TRAJECTORY_LANE_VALUES));
  }
  if (state.filter.statuses.length > 0) {
    query.set("status", canonicalJoin(state.filter.statuses, TRAJECTORY_RECORD_STATUS_VALUES));
  }
  if (state.filter.kinds.length > 0) {
    query.set("kind", canonicalJoin(state.filter.kinds, TRAJECTORY_RECORD_KIND_VALUES));
  }
  if (state.filter.toolName !== null && state.filter.toolName.length > 0) {
    query.set("tool", state.filter.toolName);
  }
  if (state.filter.errorsOnly) {
    query.set("errors", "1");
  }
  if (state.filter.query.trim().length > 0) {
    query.set("q", state.filter.query);
  }

  const hashParams = new URLSearchParams();
  if (state.selectedRecordId !== null && state.selectedRecordId.length > 0) {
    hashParams.set("record", state.selectedRecordId);
    if (state.inspectorTab !== DEFAULT_URL_DEFAULTS.inspectorTab) {
      hashParams.set("tab", state.inspectorTab);
    }
  } else if (state.inspectorTab !== DEFAULT_URL_DEFAULTS.inspectorTab) {
    hashParams.set("tab", state.inspectorTab);
  }

  const searchText = query.toString();
  const hashText = hashParams.toString();
  return {
    search: searchText.length > 0 ? `?${searchText}` : "",
    hash: hashText.length > 0 ? `#${hashText}` : "",
  };
}

/** Builds a shareable deep-link URL targeting one specific record and optional tab. */
export function buildRecordPermalink(
  baseHrefWithoutQueryOrHash: string,
  state: UrlViewState,
  recordId: string,
  tab?: InspectorTab,
): string {
  const cleanBase = baseHrefWithoutQueryOrHash.split("#")[0]?.split("?")[0] ?? baseHrefWithoutQueryOrHash;
  const serialized = serializeUrlState({
    ...state,
    selectedRecordId: recordId,
    inspectorTab: tab ?? state.inspectorTab,
  });
  return `${cleanBase}${serialized.search}${serialized.hash}`;
}

function parseHashFragment(rawHash: string): {
  readonly selectedRecordId?: string;
  readonly inspectorTab?: InspectorTab;
} {
  const stripped = rawHash.startsWith("#") ? rawHash.slice(1) : rawHash;
  if (stripped.length === 0) {
    return {};
  }
  if (!stripped.includes("=")) {
    const decoded = safeDecode(stripped).trim();
    return decoded.length > 0 ? { selectedRecordId: decoded } : {};
  }
  const params = new URLSearchParams(stripped);
  const record = params.get("record")?.trim() ?? "";
  const tab = parseChoice(params.get("tab"), INSPECTOR_TABS);
  const result: { selectedRecordId?: string; inspectorTab?: InspectorTab } = {};
  if (record.length > 0) {
    result.selectedRecordId = record;
  }
  if (tab !== undefined) {
    result.inspectorTab = tab;
  }
  return result;
}

function parseChoice<T extends string>(raw: string | null, choices: readonly T[]): T | undefined {
  if (raw === null) {
    return undefined;
  }
  return choices.find((choice) => choice === raw);
}

function parseChoiceList<T extends string>(
  raw: string | null,
  choices: readonly T[],
): readonly T[] | undefined {
  if (raw === null || raw.trim().length === 0) {
    return undefined;
  }
  const unique = new Set<T>();
  for (const part of raw.split(",")) {
    const matched = choices.find((choice) => choice === part.trim());
    if (matched !== undefined) {
      unique.add(matched);
    }
  }
  if (unique.size === 0) {
    return undefined;
  }
  return choices.filter((choice) => unique.has(choice));
}

function canonicalJoin<T extends string>(values: readonly T[], order: readonly T[]): string {
  const selected = new Set(values);
  return order.filter((item) => selected.has(item)).join(",");
}

function safeDecode(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}
