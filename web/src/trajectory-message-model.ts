import type { TrajectoryRecord, WireInteger } from "./trajectory-contract.js";

/** Records that belong to the visible conversation message list. */
export function isConversationMessage(record: TrajectoryRecord): boolean {
  return record.kind === "user_input"
    || record.kind === "assistant_message"
    || record.kind === "tool_call";
}

/** Returns whether a record represents a failed, cancelled, or diagnostic error state. */
export function isErrorRecord(record: TrajectoryRecord): boolean {
  return record.status === "failed"
    || record.status === "cancelled"
    || record.diagnostic !== null;
}

/** Stable ordering for records that share a journal sequence. */
export function compareRecords(left: TrajectoryRecord, right: TrajectoryRecord): number {
  return compareIntegers(left.start_sequence, right.start_sequence)
    || left.sequence_order - right.sequence_order
    || left.id.localeCompare(right.id);
}

export interface MessageGroup {
  readonly key: string;
  readonly number: number;
  readonly turnId: WireInteger | null;
  readonly startSequence: WireInteger;
  readonly endSequence: WireInteger;
  readonly records: readonly TrajectoryRecord[];
  readonly messages: readonly TrajectoryRecord[];
  readonly tools: readonly TrajectoryRecord[];
  readonly lifecycle: readonly TrajectoryRecord[];
  readonly errorCount: number;
  readonly runningCount: number;
  readonly startedAtMs: WireInteger | null;
  readonly finishedAtMs: WireInteger | null;
  readonly durationMs: WireInteger | null;
  readonly preview: string | null;
}

export interface BatchMeta {
  readonly batchKey: string;
  readonly startSequence: WireInteger;
  readonly turnId: WireInteger | null;
  readonly recordIds: readonly string[];
  readonly index: number;
  readonly size: number;
}

interface MutableMessageGroup {
  readonly key: string;
  readonly number: number;
  readonly turnId: WireInteger | null;
  readonly startSequence: WireInteger;
  readonly records: TrajectoryRecord[];
}

interface TurnResolution {
  readonly allTurnIds: readonly WireInteger[];
  readonly userTurnStarts: readonly WireInteger[];
}

function collectTurnResolution(ordered: readonly TrajectoryRecord[]): TurnResolution {
  const userTurnSet = new Set<WireInteger>();
  const allTurnSet = new Set<WireInteger>();
  for (const record of ordered) {
    if (record.kind === "user_input") {
      const anchor = record.turn_id ?? record.start_sequence;
      userTurnSet.add(anchor);
      allTurnSet.add(anchor);
    }
    if (record.turn_id !== null) {
      allTurnSet.add(record.turn_id);
    }
  }
  return {
    allTurnIds: [...allTurnSet].sort(compareIntegers),
    userTurnStarts: [...userTurnSet].sort(compareIntegers),
  };
}

function resolveLogicalTurn(record: TrajectoryRecord, resolution: TurnResolution): WireInteger | null {
  if (record.turn_id !== null) {
    return record.turn_id;
  }
  return latestTurnStart(resolution.userTurnStarts, record.start_sequence);
}

/** Groups all records belonging to a logical conversation turn (or session prelude). */
export function buildMessageGroups(records: readonly TrajectoryRecord[]): readonly MessageGroup[] {
  const ordered = [...records].sort(compareRecords);
  const resolution = collectTurnResolution(ordered);
  const turnNumberById = new Map<WireInteger, number>();
  resolution.allTurnIds.forEach((turnId, index) => {
    turnNumberById.set(turnId, index + 1);
  });

  const groups = new Map<string, MutableMessageGroup>();
  const prelude = createGroup("prelude", 0, null, 0n);

  for (const record of ordered) {
    const logicalTurn = resolveLogicalTurn(record, resolution);
    if (logicalTurn === null) {
      prelude.records.push(record);
      continue;
    }
    const key = turnKey(logicalTurn);
    let group = groups.get(key);
    if (group === undefined) {
      group = createGroup(
        key,
        turnNumberById.get(logicalTurn) ?? 1,
        logicalTurn,
        record.start_sequence,
      );
      groups.set(key, group);
    }
    group.records.push(record);
  }

  return [...groups.values(), ...(prelude.records.length > 0 ? [prelude] : [])]
    .sort((left, right) => left.number - right.number || compareIntegers(left.startSequence, right.startSequence))
    .map(finalizeGroup);
}

/**
 * Maps each record ID to its logical turn number (`0` for prelude, `1..N` for turns),
 * matching `buildMessageGroups` even when records arrive out of sequence order.
 */
export function buildTurnNumbersByTurnId(
  records: readonly TrajectoryRecord[],
): ReadonlyMap<string, number> {
  const ordered = [...records].sort(compareRecords);
  const resolution = collectTurnResolution(ordered);
  const turnNumberById = new Map<WireInteger, number>();
  resolution.allTurnIds.forEach((turnId, index) => {
    turnNumberById.set(turnId, index + 1);
  });

  const turnNumbers = new Map<string, number>();
  for (const record of ordered) {
    const logicalTurn = resolveLogicalTurn(record, resolution);
    turnNumbers.set(record.id, logicalTurn === null ? 0 : (turnNumberById.get(logicalTurn) ?? 0));
  }
  return turnNumbers;
}

/**
 * Detects parallel tool-call batches (2+ `tool_call` records sharing `start_sequence` and `turn_id`)
 * and returns per-record batch metadata ordered by `sequence_order`.
 */
export function buildBatchMap(
  records: readonly TrajectoryRecord[],
): ReadonlyMap<string, BatchMeta> {
  const ordered = [...records].sort(compareRecords);
  const buckets = new Map<string, TrajectoryRecord[]>();

  for (const record of ordered) {
    if (record.kind !== "tool_call") {
      continue;
    }
    const key = `batch-${record.start_sequence.toString()}-${record.turn_id === null ? "none" : record.turn_id.toString()}`;
    const bucket = buckets.get(key);
    if (bucket === undefined) {
      buckets.set(key, [record]);
    } else {
      bucket.push(record);
    }
  }

  const batchMap = new Map<string, BatchMeta>();
  for (const [batchKey, members] of buckets.entries()) {
    if (members.length < 2) {
      continue;
    }
    const recordIds = members.map((member) => member.id);
    const first = members[0];
    if (first === undefined) {
      continue;
    }
    members.forEach((member, index) => {
      batchMap.set(member.id, {
        batchKey,
        startSequence: first.start_sequence,
        turnId: first.turn_id,
        recordIds,
        index,
        size: members.length,
      });
    });
  }
  return batchMap;
}

/** Maps each `parent_id` to the ordered list of child record IDs referencing it. */
export function buildChildrenMap(
  records: readonly TrajectoryRecord[],
): ReadonlyMap<string, readonly string[]> {
  const ordered = [...records].sort(compareRecords);
  const children = new Map<string, string[]>();
  for (const record of ordered) {
    if (record.parent_id === null) {
      continue;
    }
    const list = children.get(record.parent_id);
    if (list === undefined) {
      children.set(record.parent_id, [record.id]);
    } else {
      list.push(record.id);
    }
  }
  return children;
}

/** Computes a MessageGroup view from an already-ordered subset of records. */
export function createMessageGroupFromRecords(
  key: string,
  number: number,
  turnId: WireInteger | null,
  records: readonly TrajectoryRecord[],
): MessageGroup {
  const ordered = [...records].sort(compareRecords);
  const startSequence = ordered[0]?.start_sequence ?? 0n;
  return finalizeGroup({
    key,
    number,
    turnId,
    startSequence,
    records: ordered,
  });
}

function createGroup(
  key: string,
  number: number,
  turnId: WireInteger | null,
  startSequence: WireInteger,
): MutableMessageGroup {
  return { key, number, turnId, startSequence, records: [] };
}

function latestTurnStart(turnStarts: readonly WireInteger[], sequence: WireInteger): WireInteger | null {
  let latest: WireInteger | null = null;
  for (const start of turnStarts) {
    if (start > sequence) {
      break;
    }
    latest = start;
  }
  return latest;
}

function turnKey(sequence: WireInteger): string {
  return `turn-${sequence}`;
}

function finalizeGroup(group: MutableMessageGroup): MessageGroup {
  const records = [...group.records].sort(compareRecords);
  const startSequence = records[0]?.start_sequence ?? group.startSequence;
  const endSequence = records.reduce(
    (latest, record) => maxInteger(latest, record.end_sequence ?? record.start_sequence),
    startSequence,
  );
  let startedAtMs: WireInteger | null = null;
  let finishedAtMs: WireInteger | null = null;
  let errorCount = 0;
  let runningCount = 0;

  for (const record of records) {
    if (isErrorRecord(record)) {
      errorCount += 1;
    }
    if (record.status === "running") {
      runningCount += 1;
    }
    const candidateStart = record.started_at_ms ?? record.finished_at_ms;
    const candidateEnd = record.finished_at_ms ?? record.started_at_ms;
    if (candidateStart !== null && (startedAtMs === null || candidateStart < startedAtMs)) {
      startedAtMs = candidateStart;
    }
    if (candidateEnd !== null && (finishedAtMs === null || candidateEnd > finishedAtMs)) {
      finishedAtMs = candidateEnd;
    }
  }

  const userInput = records.find((record) => record.kind === "user_input");
  const rawPreview = userInput?.details.type === "message"
    ? userInput.details.content
    : userInput?.summary ?? records[0]?.summary ?? null;
  const preview = rawPreview === null ? null : normalizePreview(rawPreview);

  return {
    key: group.key,
    number: group.number,
    turnId: group.turnId,
    startSequence,
    endSequence,
    records,
    messages: records.filter(isConversationMessage),
    tools: records.filter((record) => record.lane === "tools"),
    lifecycle: records.filter((record) => record.kind === "lifecycle" || record.kind === "compaction"),
    errorCount,
    runningCount,
    startedAtMs,
    finishedAtMs,
    durationMs: startedAtMs !== null && finishedAtMs !== null
      ? maxInteger(finishedAtMs - startedAtMs, 0n)
      : null,
    preview,
  };
}

function normalizePreview(value: string): string {
  const collapsed = value.replace(/\s+/g, " ").trim();
  return collapsed.length > 140 ? `${collapsed.slice(0, 139)}…` : collapsed;
}

export function compareIntegers(left: WireInteger, right: WireInteger): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

export function maxInteger(left: WireInteger, right: WireInteger): WireInteger {
  return left > right ? left : right;
}

/** Returns whether a record's visible or diagnostic evidence matches a query. */
export function matchesRecordQuery(record: TrajectoryRecord, query: string): boolean {
  const normalized = query.trim().toLocaleLowerCase();
  if (normalized.length === 0) {
    return true;
  }
  const details = record.details.type === "message"
    ? record.details.content
    : record.details.type === "tool"
      ? `${record.details.tool.tool_name ?? ""} ${record.details.tool.arguments_json} ${record.details.tool.output?.content ?? ""}`
      : "";
  return [
    record.id,
    record.label,
    record.summary ?? "",
    record.kind,
    record.lane,
    record.status,
    record.tool_call_id ?? "",
    details,
    record.diagnostic?.code ?? "",
    record.diagnostic?.message ?? "",
  ]
    .join(" ")
    .toLocaleLowerCase()
    .includes(normalized);
}

/** Returns whether a message group contains matching conversation evidence. */
export function matchesMessageGroup(group: MessageGroup, query: string): boolean {
  return group.records.some((record) => matchesRecordQuery(record, query));
}
