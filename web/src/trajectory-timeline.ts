import type {
  TrajectoryLane,
  TrajectoryRecord,
  TrajectoryRecordKind,
  TrajectoryRecordStatus,
  WireInteger,
} from "./trajectory-contract.js";
import {
  buildTurnNumbersByTurnId,
  compareRecords,
  isErrorRecord,
  maxInteger,
} from "./trajectory-message-model.js";

export type TimelineScaleMode = "sequence" | "time";

export interface TimelineTick {
  readonly sequence: WireInteger;
  readonly position: number;
}

export interface TimelineRecordPosition {
  readonly left: number;
  readonly width: number;
}

export interface TimelineScale {
  readonly ticks: readonly TimelineTick[];
  readonly positions: ReadonlyMap<string, TimelineRecordPosition>;
}

export interface EnhancedTimelineTick {
  readonly label: string;
  readonly position: number;
  readonly sequence?: WireInteger;
  readonly offsetMs?: WireInteger;
}

export interface TimelineTurnBand {
  readonly key: string;
  readonly turnNumber: number;
  readonly label: string;
  readonly left: number;
  readonly width: number;
  readonly startSequence: WireInteger;
  readonly endSequence: WireInteger;
}

export interface TimelineSpan {
  readonly recordId: string;
  readonly lane: TrajectoryLane;
  readonly kind: TrajectoryRecordKind;
  readonly status: TrajectoryRecordStatus;
  readonly left: number;
  readonly width: number;
  readonly startSequence: WireInteger;
  readonly endSequence: WireInteger;
  readonly durationMs: WireInteger | null;
  readonly isError: boolean;
  readonly isRunning: boolean;
}

export interface TimelineBucket {
  readonly id: string;
  readonly lane: TrajectoryLane;
  readonly left: number;
  readonly width: number;
  readonly count: number;
  readonly recordIds: readonly string[];
  readonly representativeRecordId: string;
  readonly startSequence: WireInteger;
  readonly endSequence: WireInteger;
  readonly failedCount: number;
  readonly runningCount: number;
  readonly containsSelected: boolean;
}

export interface EnhancedTimelineOptions {
  readonly fallbackLatestSequence: WireInteger;
  readonly scaleMode?: TimelineScaleMode;
  readonly bucketThreshold?: number;
  readonly bucketCount?: number;
  readonly selectedRecordId?: string | null;
  readonly turnNumbers?: ReadonlyMap<string, number>;
}

export interface EnhancedTimeline {
  readonly requestedMode: TimelineScaleMode;
  readonly effectiveMode: TimelineScaleMode;
  readonly hasTimingData: boolean;
  readonly canUseTimeScale: boolean;
  readonly timedRecordCount: number;
  readonly minTimestampMs: WireInteger | null;
  readonly maxTimestampMs: WireInteger | null;
  readonly totalDurationMs: WireInteger | null;
  readonly bucketed: boolean;
  readonly ticks: readonly EnhancedTimelineTick[];
  readonly turnBands: readonly TimelineTurnBand[];
  readonly spans: readonly TimelineSpan[];
  readonly spansByLane: Readonly<Record<TrajectoryLane, readonly TimelineSpan[]>>;
  readonly bucketsByLane: Readonly<Record<TrajectoryLane, readonly TimelineBucket[]>>;
  readonly positions: ReadonlyMap<string, TimelineRecordPosition>;
}

interface TimelineSequenceGroup {
  readonly sequence: WireInteger;
  readonly records: TrajectoryRecord[];
}

const DEFAULT_BUCKET_THRESHOLD = 250;
const DEFAULT_BUCKET_COUNT = 48;
const MIN_SPAN_WIDTH = 0.4;

/** Builds a dense visual scale while retaining each record's journal sequence. */
export function buildTimelineScale(
  records: readonly TrajectoryRecord[],
  fallbackLatestSequence: WireInteger,
): TimelineScale {
  const ordered = [...records].sort(compareRecords);
  const groups = groupBySequence(ordered);
  if (groups.length === 0) {
    return {
      ticks: fallbackLatestSequence === 0n
        ? [{ sequence: 0n, position: 0 }]
        : [{ sequence: 0n, position: 0 }, { sequence: fallbackLatestSequence, position: 100 }],
      positions: new Map(),
    };
  }

  const positions = new Map<string, TimelineRecordPosition>();
  const groupWidth = 100 / groups.length;
  groups.forEach((group, groupIndex) => {
    const itemWidth = groupWidth / group.records.length;
    group.records.forEach((record, recordIndex) => {
      const left = groupIndex * groupWidth + itemWidth * recordIndex;
      positions.set(record.id, {
        left,
        width: itemWidth,
      });
    });
  });

  return { ticks: buildTicks(groups), positions };
}

/**
 * Builds the full timeline model supporting sequence and wall-clock time scales,
 * turn boundary bands, status highlights, and density bucketing for large sessions.
 */
export function buildEnhancedTimeline(
  records: readonly TrajectoryRecord[],
  options: EnhancedTimelineOptions,
): EnhancedTimeline {
  const ordered = [...records].sort(compareRecords);
  const requestedMode: TimelineScaleMode = options.scaleMode ?? "sequence";
  const bucketThreshold = Math.max(options.bucketThreshold ?? DEFAULT_BUCKET_THRESHOLD, 1);
  const bucketCount = Math.max(options.bucketCount ?? DEFAULT_BUCKET_COUNT, 1);
  const selectedRecordId = options.selectedRecordId ?? null;
  const turnNumbers = options.turnNumbers ?? buildTurnNumbersByTurnId(ordered);

  const timing = analyzeTiming(ordered);
  const canUseTimeScale = timing.minTimestampMs !== null
    && timing.maxTimestampMs !== null
    && timing.maxTimestampMs > timing.minTimestampMs;
  const effectiveMode: TimelineScaleMode = requestedMode === "time" && canUseTimeScale
    ? "time"
    : "sequence";

  const { positions, ticks } = effectiveMode === "time"
    && timing.minTimestampMs !== null
    && timing.maxTimestampMs !== null
    ? computeTimePositionsAndTicks(ordered, timing.minTimestampMs, timing.maxTimestampMs)
    : computeSequencePositionsAndTicks(ordered, options.fallbackLatestSequence);

  const spans: TimelineSpan[] = [];
  const spansByLaneMutable: Record<TrajectoryLane, TimelineSpan[]> = {
    input: [],
    model: [],
    tools: [],
    system: [],
  };

  for (const record of ordered) {
    const position = positions.get(record.id);
    if (position === undefined) {
      continue;
    }
    const durationMs = record.started_at_ms !== null && record.finished_at_ms !== null
      ? maxInteger(record.finished_at_ms - record.started_at_ms, 0n)
      : null;
    const span: TimelineSpan = {
      recordId: record.id,
      lane: record.lane,
      kind: record.kind,
      status: record.status,
      left: position.left,
      width: position.width,
      startSequence: record.start_sequence,
      endSequence: record.end_sequence ?? record.start_sequence,
      durationMs,
      isError: isErrorRecord(record),
      isRunning: record.status === "running",
    };
    spans.push(span);
    spansByLaneMutable[record.lane].push(span);
  }

  const turnBands = buildTurnBands(ordered, positions, turnNumbers);
  const bucketed = spans.length > bucketThreshold;
  const bucketsByLane: Record<TrajectoryLane, readonly TimelineBucket[]> = {
    input: bucketed ? bucketLaneSpans("input", spansByLaneMutable.input, bucketCount, selectedRecordId) : [],
    model: bucketed ? bucketLaneSpans("model", spansByLaneMutable.model, bucketCount, selectedRecordId) : [],
    tools: bucketed ? bucketLaneSpans("tools", spansByLaneMutable.tools, bucketCount, selectedRecordId) : [],
    system: bucketed ? bucketLaneSpans("system", spansByLaneMutable.system, bucketCount, selectedRecordId) : [],
  };

  return {
    requestedMode,
    effectiveMode,
    hasTimingData: timing.timedRecordCount > 0,
    canUseTimeScale,
    timedRecordCount: timing.timedRecordCount,
    minTimestampMs: timing.minTimestampMs,
    maxTimestampMs: timing.maxTimestampMs,
    totalDurationMs: timing.totalDurationMs,
    bucketed,
    ticks,
    turnBands,
    spans,
    spansByLane: spansByLaneMutable,
    bucketsByLane,
    positions,
  };
}

interface TimingSummary {
  readonly timedRecordCount: number;
  readonly minTimestampMs: WireInteger | null;
  readonly maxTimestampMs: WireInteger | null;
  readonly totalDurationMs: WireInteger | null;
}

function analyzeTiming(records: readonly TrajectoryRecord[]): TimingSummary {
  let timedRecordCount = 0;
  let minTimestampMs: WireInteger | null = null;
  let maxTimestampMs: WireInteger | null = null;

  for (const record of records) {
    const start = record.started_at_ms ?? record.finished_at_ms;
    const end = record.finished_at_ms ?? record.started_at_ms;
    if (start === null && end === null) {
      continue;
    }
    timedRecordCount += 1;
    if (start !== null && (minTimestampMs === null || start < minTimestampMs)) {
      minTimestampMs = start;
    }
    if (end !== null && (maxTimestampMs === null || end > maxTimestampMs)) {
      maxTimestampMs = end;
    }
  }

  return {
    timedRecordCount,
    minTimestampMs,
    maxTimestampMs,
    totalDurationMs: minTimestampMs !== null && maxTimestampMs !== null
      ? maxInteger(maxTimestampMs - minTimestampMs, 0n)
      : null,
  };
}

function computeSequencePositionsAndTicks(
  ordered: readonly TrajectoryRecord[],
  fallbackLatestSequence: WireInteger,
): {
  readonly positions: ReadonlyMap<string, TimelineRecordPosition>;
  readonly ticks: readonly EnhancedTimelineTick[];
} {
  const groups = groupBySequence(ordered);
  if (groups.length === 0) {
    const ticks: EnhancedTimelineTick[] = fallbackLatestSequence === 0n
      ? [{ label: "#0", position: 0, sequence: 0n }]
      : [
          { label: "#0", position: 0, sequence: 0n },
          { label: `#${fallbackLatestSequence}`, position: 100, sequence: fallbackLatestSequence },
        ];
    return { positions: new Map(), ticks };
  }

  const positions = new Map<string, TimelineRecordPosition>();
  const groupWidth = 100 / groups.length;
  const groupRightByIndex = groups.map((_, index) => (index + 1) * groupWidth);

  groups.forEach((group, groupIndex) => {
    const itemWidth = groupWidth / group.records.length;
    group.records.forEach((record, recordIndex) => {
      const left = groupIndex * groupWidth + itemWidth * recordIndex;
      let width = itemWidth;
      if (record.end_sequence !== null && record.end_sequence > record.start_sequence) {
        const endGroupIndex = findLastGroupIndexAtOrBefore(groups, record.end_sequence, groupIndex);
        const endRight = groupRightByIndex[endGroupIndex] ?? left + itemWidth;
        width = Math.max(itemWidth, Math.min(100 - left, endRight - left));
      }
      positions.set(record.id, { left, width });
    });
  });

  const rawTicks = buildTicks(groups).map((tick) => ({
    label: `#${tick.sequence}`,
    position: tick.position,
    sequence: tick.sequence,
  }));
  const ticks = rawTicks.length >= 2
    && rawTicks[0]?.sequence === 0n
    && (rawTicks[1]?.position ?? 100) < 6
    ? rawTicks.slice(1)
    : rawTicks;
  return { positions, ticks };
}

function findLastGroupIndexAtOrBefore(
  groups: readonly TimelineSequenceGroup[],
  targetSequence: WireInteger,
  startIndex: number,
): number {
  let matched = startIndex;
  for (let index = startIndex + 1; index < groups.length; index += 1) {
    const group = groups[index];
    if (group === undefined || group.sequence > targetSequence) {
      break;
    }
    matched = index;
  }
  return matched;
}

function computeTimePositionsAndTicks(
  ordered: readonly TrajectoryRecord[],
  minTimestampMs: WireInteger,
  maxTimestampMs: WireInteger,
): {
  readonly positions: ReadonlyMap<string, TimelineRecordPosition>;
  readonly ticks: readonly EnhancedTimelineTick[];
} {
  const totalSpan = Number(maxTimestampMs - minTimestampMs);
  const positions = new Map<string, TimelineRecordPosition>();

  ordered.forEach((record, index) => {
    const startMs = record.started_at_ms ?? record.finished_at_ms;
    const endMs = record.finished_at_ms ?? record.started_at_ms;
    if (startMs === null || endMs === null || !Number.isFinite(totalSpan) || totalSpan <= 0) {
      const fallbackLeft = ordered.length <= 1 ? 0 : (index / (ordered.length - 1)) * (100 - MIN_SPAN_WIDTH);
      positions.set(record.id, { left: fallbackLeft, width: MIN_SPAN_WIDTH });
      return;
    }
    const rawLeft = (Number(startMs - minTimestampMs) / totalSpan) * 100;
    const rawDuration = (Number(maxInteger(endMs - startMs, 0n)) / totalSpan) * 100;
    const left = clamp(rawLeft, 0, 100 - MIN_SPAN_WIDTH);
    const width = clamp(Math.max(rawDuration, MIN_SPAN_WIDTH), MIN_SPAN_WIDTH, 100 - left);
    positions.set(record.id, { left, width });
  });

  const tickCount = 5;
  const ticks: EnhancedTimelineTick[] = [];
  for (let index = 0; index < tickCount; index += 1) {
    const ratio = index / (tickCount - 1);
    const offsetMs = BigInt(Math.round(totalSpan * ratio));
    ticks.push({
      label: formatRelativeOffsetMs(offsetMs),
      position: ratio * 100,
      offsetMs,
    });
  }
  return { positions, ticks };
}

function buildTurnBands(
  ordered: readonly TrajectoryRecord[],
  positions: ReadonlyMap<string, TimelineRecordPosition>,
  turnNumbers: ReadonlyMap<string, number>,
): readonly TimelineTurnBand[] {
  interface MutableBand {
    readonly turnNumber: number;
    left: number;
    right: number;
    startSequence: WireInteger;
    endSequence: WireInteger;
  }

  const byTurn = new Map<number, MutableBand>();
  for (const record of ordered) {
    const turnNumber = turnNumbers.get(record.id) ?? 0;
    if (turnNumber <= 0) {
      continue;
    }
    const pos = positions.get(record.id);
    if (pos === undefined) {
      continue;
    }
    const right = Math.min(100, pos.left + pos.width);
    const recordEnd = record.end_sequence ?? record.start_sequence;
    const existing = byTurn.get(turnNumber);
    if (existing === undefined) {
      byTurn.set(turnNumber, {
        turnNumber,
        left: pos.left,
        right,
        startSequence: record.start_sequence,
        endSequence: recordEnd,
      });
    } else {
      existing.left = Math.min(existing.left, pos.left);
      existing.right = Math.max(existing.right, right);
      if (record.start_sequence < existing.startSequence) {
        existing.startSequence = record.start_sequence;
      }
      if (recordEnd > existing.endSequence) {
        existing.endSequence = recordEnd;
      }
    }
  }

  return [...byTurn.values()]
    .sort((left, right) => left.turnNumber - right.turnNumber)
    .map((band) => ({
      key: `turn-band-${band.turnNumber}`,
      turnNumber: band.turnNumber,
      label: `T${band.turnNumber.toString().padStart(2, "0")}`,
      left: band.left,
      width: Math.max(band.right - band.left, MIN_SPAN_WIDTH),
      startSequence: band.startSequence,
      endSequence: band.endSequence,
    }));
}

function bucketLaneSpans(
  lane: TrajectoryLane,
  spans: readonly TimelineSpan[],
  bucketCount: number,
  selectedRecordId: string | null,
): readonly TimelineBucket[] {
  if (spans.length === 0) {
    return [];
  }
  const bins = new Map<number, TimelineSpan[]>();
  for (const span of spans) {
    const binIndex = Math.min(
      bucketCount - 1,
      Math.max(0, Math.floor((span.left / 100) * bucketCount)),
    );
    const bucket = bins.get(binIndex);
    if (bucket === undefined) {
      bins.set(binIndex, [span]);
    } else {
      bucket.push(span);
    }
  }

  const binWidth = 100 / bucketCount;
  const binGap = Math.min(0.35, binWidth * 0.14);
  const buckets: TimelineBucket[] = [];
  const sortedIndices = [...bins.keys()].sort((left, right) => left - right);

  for (const binIndex of sortedIndices) {
    const members = bins.get(binIndex);
    if (members === undefined || members.length === 0) {
      continue;
    }
    const first = members[0];
    if (first === undefined) {
      continue;
    }
    let startSequence = first.startSequence;
    let endSequence = first.endSequence;
    let failedCount = 0;
    let runningCount = 0;
    let selectedHit: string | null = null;
    let firstErrorId: string | null = null;
    let firstRunningId: string | null = null;

    for (const member of members) {
      if (member.startSequence < startSequence) {
        startSequence = member.startSequence;
      }
      if (member.endSequence > endSequence) {
        endSequence = member.endSequence;
      }
      if (member.isError) {
        failedCount += 1;
        firstErrorId ??= member.recordId;
      }
      if (member.isRunning) {
        runningCount += 1;
        firstRunningId ??= member.recordId;
      }
      if (selectedRecordId !== null && member.recordId === selectedRecordId) {
        selectedHit = member.recordId;
      }
    }

    const left = binIndex * binWidth;
    const maxRight = binIndex === bucketCount - 1 ? 100 : (binIndex + 1) * binWidth - binGap;
    const width = Math.max(maxRight - left, 0.4);
    buckets.push({
      id: `bucket-${lane}-${binIndex}`,
      lane,
      left,
      width,
      count: members.length,
      recordIds: members.map((member) => member.recordId),
      representativeRecordId: selectedHit ?? firstErrorId ?? firstRunningId ?? first.recordId,
      startSequence,
      endSequence,
      failedCount,
      runningCount,
      containsSelected: selectedHit !== null,
    });
  }

  return buckets;
}

function groupBySequence(records: readonly TrajectoryRecord[]): readonly TimelineSequenceGroup[] {
  const groups: TimelineSequenceGroup[] = [];
  for (const record of records) {
    const current = groups.at(-1);
    if (current === undefined || current.sequence !== record.start_sequence) {
      groups.push({ sequence: record.start_sequence, records: [record] });
      continue;
    }
    current.records.push(record);
  }
  return groups;
}

function buildTicks(groups: readonly TimelineSequenceGroup[]): readonly TimelineTick[] {
  const tickCount = Math.min(groups.length, 5);
  const ticks: TimelineTick[] = [];
  for (let index = 0; index < tickCount; index += 1) {
    const groupIndex = tickCount === 1
      ? 0
      : Math.round((index * (groups.length - 1)) / (tickCount - 1));
    const group = groups[groupIndex];
    if (group === undefined) {
      continue;
    }
    const position = groupIndex === groups.length - 1
      ? 100
      : ((groupIndex + 0.5) / groups.length) * 100;
    ticks.push({ sequence: group.sequence, position });
  }

  const firstGroup = groups[0];
  if (firstGroup !== undefined && firstGroup.sequence > 0n) {
    ticks.unshift({ sequence: 0n, position: 0 });
  }
  return ticks;
}

function formatRelativeOffsetMs(offsetMs: WireInteger): string {
  if (offsetMs === 0n) {
    return "+0s";
  }
  if (offsetMs < 1000n) {
    return `+${offsetMs}ms`;
  }
  const seconds = Number(offsetMs) / 1000;
  if (seconds < 60) {
    return `+${seconds.toFixed(seconds < 10 ? 2 : 1)}s`;
  }
  const wholeMinutes = Math.floor(seconds / 60);
  const remSeconds = Math.round(seconds % 60);
  return `+${wholeMinutes}m${remSeconds.toString().padStart(2, "0")}s`;
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}
