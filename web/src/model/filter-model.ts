import type {
  ToolSpec,
  TrajectoryRecord,
  TrajectorySnapshot,
  WireInteger,
} from "../trajectory-contract.js";
import {
  buildBatchMap,
  buildChildrenMap,
  buildMessageGroups,
  buildTurnNumbersByTurnId,
  compareRecords,
  createMessageGroupFromRecords,
  isErrorRecord,
  maxInteger,
  type BatchMeta,
  type MessageGroup,
} from "../trajectory-message-model.js";
import { buildEnhancedTimeline, type TimelineScaleMode } from "../trajectory-timeline.js";
import type {
  DerivedTrajectory,
  FilterState,
  SessionStats,
  ViewMode,
} from "./types.js";

export const DEFAULT_FILTER: FilterState = {
  query: "",
  lanes: [],
  statuses: [],
  kinds: [],
  toolName: null,
  errorsOnly: false,
};

export interface DeriveTrajectoryOptions {
  readonly mode: ViewMode;
  readonly filter: FilterState;
  readonly timelineScale: TimelineScaleMode;
  readonly selectedRecordId: string | null;
  readonly bucketThreshold?: number;
  readonly bucketCount?: number;
}

export interface DerivedTrajectoryCache {
  derive(snapshot: TrajectorySnapshot, options: DeriveTrajectoryOptions): DerivedTrajectory;
  clear(): void;
}

interface SnapshotIndex {
  readonly sessionId: string;
  readonly revision: WireInteger;
  readonly recordsRef: readonly TrajectoryRecord[];
  readonly sortedRecords: readonly TrajectoryRecord[];
  readonly recordById: ReadonlyMap<string, TrajectoryRecord>;
  readonly toolSpecByName: ReadonlyMap<string, ToolSpec>;
  readonly availableToolNames: readonly string[];
  readonly turnNumbers: ReadonlyMap<string, number>;
  readonly allGroups: readonly MessageGroup[];
  readonly batchMap: ReadonlyMap<string, BatchMeta>;
  readonly childrenMap: ReadonlyMap<string, readonly string[]>;
  readonly errorRecordIds: readonly string[];
  readonly searchCorpusById: ReadonlyMap<string, string>;
}

/** Returns whether any filter facet or search query is active. */
export function isFilterActive(filter: FilterState): boolean {
  return filter.query.trim().length > 0
    || filter.lanes.length > 0
    || filter.statuses.length > 0
    || filter.kinds.length > 0
    || filter.toolName !== null
    || filter.errorsOnly;
}

/**
 * Builds the canonical lowercase searchable corpus for one record, covering
 * identifiers, labels, summaries, messages, tool names/args/outputs, and diagnostics.
 */
export function buildSearchCorpus(record: TrajectoryRecord): string {
  const parts: string[] = [
    record.id,
    record.label,
    record.kind,
    record.kind.replaceAll("_", " "),
    record.lane,
    record.status,
  ];
  if (record.summary !== null) {
    parts.push(record.summary);
  }
  if (record.tool_call_id !== null) {
    parts.push(record.tool_call_id);
  }
  if (record.parent_id !== null) {
    parts.push(record.parent_id);
  }
  if (record.diagnostic !== null) {
    parts.push(record.diagnostic.code, record.diagnostic.message);
  }
  if (record.details.type === "message") {
    parts.push(record.details.content);
  } else if (record.details.type === "tool") {
    const tool = record.details.tool;
    if (tool.tool_name !== null) {
      parts.push(tool.tool_name);
    }
    if (tool.arguments_json.length > 0) {
      parts.push(tool.arguments_json);
    } else {
      parts.push(safeJsonString(tool.arguments));
    }
    if (tool.output !== null) {
      parts.push(tool.output.content);
    }
  }
  return parts.join(" ").toLocaleLowerCase();
}

/** Parses a query into lowercase search terms, preserving `"quoted phrases"`. */
export function parseQueryTerms(query: string): readonly string[] {
  const trimmed = query.trim().toLocaleLowerCase();
  if (trimmed.length === 0) {
    return [];
  }
  const terms: string[] = [];
  const pattern = /"([^"]+)"|(\S+)/g;
  let match: RegExpExecArray | null = pattern.exec(trimmed);
  while (match !== null) {
    const term = (match[1] ?? match[2] ?? "").trim();
    if (term.length > 0) {
      terms.push(term);
    }
    match = pattern.exec(trimmed);
  }
  return terms;
}

/** Evaluates whether one trajectory record matches every active filter facet and search term. */
export function matchesFilter(
  record: TrajectoryRecord,
  filter: FilterState,
  precomputedCorpus?: string,
): boolean {
  if (filter.lanes.length > 0 && !filter.lanes.includes(record.lane)) {
    return false;
  }
  if (filter.statuses.length > 0 && !filter.statuses.includes(record.status)) {
    return false;
  }
  if (filter.kinds.length > 0 && !filter.kinds.includes(record.kind)) {
    return false;
  }
  if (filter.errorsOnly && !isErrorRecord(record)) {
    return false;
  }
  if (filter.toolName !== null) {
    if (record.details.type !== "tool" || record.details.tool.tool_name !== filter.toolName) {
      return false;
    }
  }
  const terms = parseQueryTerms(filter.query);
  if (terms.length === 0) {
    return true;
  }
  const corpus = precomputedCorpus ?? buildSearchCorpus(record);
  return terms.every((term) => corpus.includes(term));
}

/** Extracts sorted unique tool names seen in tool specs and tool call records. */
export function extractToolNames(
  records: readonly TrajectoryRecord[],
  toolSpecs: readonly ToolSpec[],
): readonly string[] {
  const names = new Set<string>();
  for (const spec of toolSpecs) {
    names.add(spec.name);
  }
  for (const record of records) {
    if (record.details.type === "tool" && record.details.tool.tool_name !== null) {
      names.add(record.details.tool.tool_name);
    }
  }
  return [...names].sort((left, right) => left.localeCompare(right));
}

/** Computes aggregate session counters and wall-clock duration when timestamps exist. */
export function computeSessionStats(
  snapshot: TrajectorySnapshot,
  sortedRecords: readonly TrajectoryRecord[],
  allGroups: readonly MessageGroup[],
  visibleRecordsCount: number,
): SessionStats {
  let toolCallCount = 0;
  let toolSucceededCount = 0;
  let toolFailedCount = 0;
  let toolRunningCount = 0;
  let failedCount = 0;
  let cancelledCount = 0;
  let errorCount = 0;
  let runningCount = 0;
  let pendingCount = 0;
  let compactionCount = 0;
  let timedRecordCount = 0;
  let startedAtMs: WireInteger | null = null;
  let finishedAtMs: WireInteger | null = null;

  for (const record of sortedRecords) {
    if (record.kind === "tool_call" || record.lane === "tools") {
      toolCallCount += 1;
      if (record.status === "succeeded" || record.status === "completed") {
        toolSucceededCount += 1;
      } else if (record.status === "failed" || record.status === "cancelled") {
        toolFailedCount += 1;
      } else if (record.status === "running") {
        toolRunningCount += 1;
      }
    }
    if (record.kind === "compaction") {
      compactionCount += 1;
    }
    if (record.status === "failed") {
      failedCount += 1;
    } else if (record.status === "cancelled") {
      cancelledCount += 1;
    } else if (record.status === "running") {
      runningCount += 1;
    } else if (record.status === "pending") {
      pendingCount += 1;
    }
    if (isErrorRecord(record)) {
      errorCount += 1;
    }
    const start = record.started_at_ms ?? record.finished_at_ms;
    const end = record.finished_at_ms ?? record.started_at_ms;
    if (start !== null || end !== null) {
      timedRecordCount += 1;
      if (start !== null && (startedAtMs === null || start < startedAtMs)) {
        startedAtMs = start;
      }
      if (end !== null && (finishedAtMs === null || end > finishedAtMs)) {
        finishedAtMs = end;
      }
    }
  }

  return {
    totalRecords: sortedRecords.length,
    visibleRecords: visibleRecordsCount,
    turnCount: allGroups.filter((group) => group.number > 0).length,
    toolCallCount,
    toolSucceededCount,
    toolFailedCount,
    toolRunningCount,
    failedCount,
    cancelledCount,
    errorCount,
    runningCount,
    pendingCount,
    compactionCount,
    promptBlockCount: snapshot.prompt.stable_blocks.length,
    toolSpecCount: snapshot.tool_specs.length,
    timedRecordCount,
    startedAtMs,
    finishedAtMs,
    totalDurationMs: startedAtMs !== null && finishedAtMs !== null
      ? maxInteger(finishedAtMs - startedAtMs, 0n)
      : null,
  };
}

/** Pure derivation pipeline for one trajectory snapshot and view configuration. */
export function deriveTrajectoryView(
  snapshot: TrajectorySnapshot,
  options: DeriveTrajectoryOptions,
): DerivedTrajectory {
  const index = buildSnapshotIndex(snapshot);
  return deriveFromIndex(snapshot, index, options);
}

/** Creates a revision-memoized cache avoiding redundant sorting/indexing between UI interactions. */
export function createDerivedTrajectoryCache(): DerivedTrajectoryCache {
  let cachedIndex: SnapshotIndex | null = null;
  return {
    derive(snapshot: TrajectorySnapshot, options: DeriveTrajectoryOptions): DerivedTrajectory {
      if (
        cachedIndex === null
        || cachedIndex.sessionId !== snapshot.session_id
        || cachedIndex.revision !== snapshot.revision
        || cachedIndex.recordsRef !== snapshot.records
      ) {
        cachedIndex = buildSnapshotIndex(snapshot);
      }
      return deriveFromIndex(snapshot, cachedIndex, options);
    },
    clear(): void {
      cachedIndex = null;
    },
  };
}

function buildSnapshotIndex(snapshot: TrajectorySnapshot): SnapshotIndex {
  const sortedRecords = [...snapshot.records].sort(compareRecords);
  const recordById = new Map<string, TrajectoryRecord>();
  const searchCorpusById = new Map<string, string>();
  const errorRecordIds: string[] = [];

  for (const record of sortedRecords) {
    recordById.set(record.id, record);
    searchCorpusById.set(record.id, buildSearchCorpus(record));
    if (isErrorRecord(record)) {
      errorRecordIds.push(record.id);
    }
  }

  const toolSpecByName = new Map<string, ToolSpec>();
  for (const spec of snapshot.tool_specs) {
    toolSpecByName.set(spec.name, spec);
  }

  const allGroups = buildMessageGroups(sortedRecords);
  const turnNumbers = buildTurnNumbersByTurnId(sortedRecords);
  const batchMap = buildBatchMap(sortedRecords);
  const childrenMap = buildChildrenMap(sortedRecords);
  const availableToolNames = extractToolNames(sortedRecords, snapshot.tool_specs);

  return {
    sessionId: snapshot.session_id,
    revision: snapshot.revision,
    recordsRef: snapshot.records,
    sortedRecords,
    recordById,
    toolSpecByName,
    availableToolNames,
    turnNumbers,
    allGroups,
    batchMap,
    childrenMap,
    errorRecordIds,
    searchCorpusById,
  };
}

function deriveFromIndex(
  snapshot: TrajectorySnapshot,
  index: SnapshotIndex,
  options: DeriveTrajectoryOptions,
): DerivedTrajectory {
  const modeRecords = options.mode === "calls"
    ? index.sortedRecords.filter((record) => record.lane === "tools")
    : index.sortedRecords;

  const visibleRecords: TrajectoryRecord[] = [];
  const visibleRecordIds = new Set<string>();
  const visibleErrorRecordIds: string[] = [];

  for (const record of modeRecords) {
    const corpus = index.searchCorpusById.get(record.id);
    if (!matchesFilter(record, options.filter, corpus)) {
      continue;
    }
    visibleRecords.push(record);
    visibleRecordIds.add(record.id);
    if (isErrorRecord(record)) {
      visibleErrorRecordIds.push(record.id);
    }
  }

  const visibleGroups: MessageGroup[] = [];
  for (const group of index.allGroups) {
    const matched = group.records.filter((record) => visibleRecordIds.has(record.id));
    if (matched.length === 0) {
      continue;
    }
    visibleGroups.push(
      matched.length === group.records.length
        ? group
        : createMessageGroupFromRecords(group.key, group.number, group.turnId, matched),
    );
  }

  const stats = computeSessionStats(
    snapshot,
    index.sortedRecords,
    index.allGroups,
    visibleRecords.length,
  );

  const timeline = buildEnhancedTimeline(modeRecords, {
    fallbackLatestSequence: snapshot.latest_sequence,
    scaleMode: options.timelineScale,
    selectedRecordId: options.selectedRecordId,
    turnNumbers: index.turnNumbers,
    ...(options.bucketThreshold === undefined ? {} : { bucketThreshold: options.bucketThreshold }),
    ...(options.bucketCount === undefined ? {} : { bucketCount: options.bucketCount }),
  });

  return {
    revision: snapshot.revision,
    sortedRecords: index.sortedRecords,
    recordById: index.recordById,
    toolSpecByName: index.toolSpecByName,
    availableToolNames: index.availableToolNames,
    turnNumbers: index.turnNumbers,
    allGroups: index.allGroups,
    visibleGroups,
    modeRecords,
    visibleRecords,
    visibleRecordIds,
    batchMap: index.batchMap,
    childrenMap: index.childrenMap,
    errorRecordIds: index.errorRecordIds,
    visibleErrorRecordIds,
    stats,
    timeline,
  };
}

function safeJsonString(value: unknown): string {
  try {
    return JSON.stringify(value) ?? "";
  } catch {
    return "";
  }
}
