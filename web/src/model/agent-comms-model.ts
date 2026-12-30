import type {
  JsonObject,
  JsonValue,
  TrajectoryRecord,
  TrajectorySnapshot,
  WebAgentNode,
  WebAgentTree,
  WireInteger,
} from "../trajectory-contract.js";
import { compareIntegers, compareRecords } from "../trajectory-message-model.js";
import {
  ROOT_AGENT_KEY,
  agentDisplayLabel,
  flattenAgentTree,
  type FlatAgentEntry,
} from "./agent-tree-model.js";
import { parseQueryTerms } from "./filter-model.js";
import type {
  AgentCommEdge,
  AgentCommKind,
  AgentCommsFilter,
  ParsedSubagentNotification,
} from "./types.js";

/** Default unfiltered communications view (all agents, all kinds, empty search). */
export const DEFAULT_AGENT_COMMS_FILTER: AgentCommsFilter = {
  agentId: null,
  kinds: new Set<AgentCommKind>(),
  query: "",
};

export interface AgentCommsParticipant {
  readonly id: string;
  readonly agentId: string | null;
  readonly label: string;
  readonly role: string | null;
  readonly model: string | null;
  readonly status: string | null;
  readonly depth: number;
  readonly sentCount: number;
  readonly receivedCount: number;
}

export interface SpawnOrigin {
  readonly parentAgentId: string | null;
  readonly parentRecordId: string;
  readonly taskPrompt: string;
  readonly role: string | null;
  readonly name: string | null;
}

export interface AgentCommsGraph {
  readonly participants: readonly AgentCommsParticipant[];
  readonly allEdges: readonly AgentCommEdge[];
  readonly visibleEdges: readonly AgentCommEdge[];
  readonly edgesByRecordKey: ReadonlyMap<string, readonly AgentCommEdge[]>;
  readonly spawnOriginByAgentId: ReadonlyMap<string, SpawnOrigin>;
  readonly countsByKind: Readonly<Record<AgentCommKind, number>>;
}

interface ExtractedEdgeMeta {
  readonly edge: AgentCommEdge;
  readonly spawnedName: string | null;
  readonly timestampMs: WireInteger | null;
  readonly localIndex: number;
}

interface ToolExtractionContext {
  readonly ownerAgentId: string | null;
  readonly ownerKey: string;
  readonly record: TrajectoryRecord;
  readonly args: Record<string, unknown>;
  readonly output: Record<string, unknown> | null;
  readonly rawOutput: string | null;
  readonly startTs: WireInteger | null;
  readonly endTs: WireInteger | null;
  readonly pushEdge: (
    edge: Omit<AgentCommEdge, "orderIndex">,
    timestampMs: WireInteger | null,
    spawnedName?: string | null,
  ) => void;
}

interface ParsedWaitAgentView {
  readonly agentId: string;
  readonly name: string | null;
  readonly role: string | null;
  readonly model: string | null;
  readonly status: string;
  readonly conclusion: string | null;
  readonly structuredOutput: string | null;
  readonly changedPaths: readonly string[];
  readonly commandsSummary: string | null;
  readonly error: { readonly code: string; readonly message: string } | null;
  readonly rawJson: string;
}

interface InferredParticipantMeta {
  readonly label: string | null;
  readonly role: string | null;
  readonly model: string | null;
  readonly status: string | null;
}

/** Builds the canonical lookup key for mapping `(ownerAgentId, recordId)` to comm edges. */
export function commRecordKey(ownerAgentId: string | null, recordId: string): string {
  return `${ownerAgentId ?? ROOT_AGENT_KEY}:${recordId}`;
}

/** Returns whether a text payload contains one or more `<subagent-notification>` receipts. */
export function isSubagentNotificationText(text: string): boolean {
  return parseSubagentNotifications(text).length > 0;
}

/** Returns whether a `TrajectoryRecord` is a `user_input` carrying `<subagent-notification>` receipts. */
export function isSubagentNotificationRecord(record: TrajectoryRecord): boolean {
  return record.kind === "user_input"
    && record.details.type === "message"
    && isSubagentNotificationText(record.details.content);
}

/**
 * Parses all `<subagent id="..." name="..." role="..." status="...">...</subagent>`
 * entries embedded inside `<subagent-notification>` blocks.
 */
export function parseSubagentNotifications(text: string): readonly ParsedSubagentNotification[] {
  if (!text.includes("<subagent-notification>")) {
    return [];
  }
  const results: ParsedSubagentNotification[] = [];
  const wrapperPattern = /<subagent-notification\b[^>]*>([\s\S]*?)<\/subagent-notification>/g;
  for (let wrapper = wrapperPattern.exec(text); wrapper !== null; wrapper = wrapperPattern.exec(text)) {
    const wrapperBody = wrapper[1] ?? "";
    const agentPattern = /<subagent\b([^>]*)>\r?\n?([\s\S]*?)<\/subagent>/g;
    for (let match = agentPattern.exec(wrapperBody); match !== null; match = agentPattern.exec(wrapperBody)) {
      const attrs = parseXmlAttributes(match[1] ?? "");
      const agentId = attrs.get("id")?.trim() ?? "";
      if (agentId.length === 0) {
        continue;
      }
      const parsed = parseNotificationBody(match[2] ?? "");
      results.push({
        agentId,
        name: nonEmptyOrNull(attrs.get("name")),
        role: nonEmptyOrNull(attrs.get("role")),
        status: nonEmptyOrNull(attrs.get("status")) ?? "completed",
        model: parsed.model,
        changedPaths: parsed.changedPaths,
        failedToolCalls: parsed.failedToolCalls,
        activeChildren: parsed.activeChildren,
        error: parsed.error,
        conclusion: parsed.conclusion,
        structuredOutput: parsed.structuredOutput,
        continueNote: parsed.continueNote,
        rawBlock: match[0],
      });
    }
  }
  return results;
}

/**
 * Extracts all inter-agent communication edges observed in one agent's trajectory snapshot:
 * `spawn_subagents`, `send_subagent_message`, `wait_subagents`, `cancel_subagents`,
 * and `<subagent-notification>` receipts delivered in `user_input` records.
 */
export function extractAgentCommsFromSnapshot(
  ownerAgentId: string | null,
  snapshot: TrajectorySnapshot,
): readonly AgentCommEdge[] {
  return extractAgentCommsWithMeta(ownerAgentId, snapshot).map((item) => item.edge);
}

/**
 * Builds the merged multi-level inter-agent communication graph across root and all
 * loaded descendant snapshots, ordered causally (parent-before-child) with O(1) lookup maps.
 */
export function buildAgentCommsGraph(
  tree: WebAgentTree | null,
  snapshotsByAgent: ReadonlyMap<string, TrajectorySnapshot>,
  filter: AgentCommsFilter = DEFAULT_AGENT_COMMS_FILTER,
): AgentCommsGraph {
  const flatTree = flattenAgentTree(tree);
  const nodeById = new Map<string, WebAgentNode>(flatTree.map((entry) => [entry.node.agent_id, entry.node]));
  const orderedSnapshotKeys = orderSnapshotKeys(flatTree, snapshotsByAgent);

  const rawItems: ExtractedEdgeMeta[] = [];
  const spawnMetaByChildId = new Map<string, ExtractedEdgeMeta>();
  for (const key of orderedSnapshotKeys) {
    const snapshot = snapshotsByAgent.get(key);
    if (snapshot === undefined) {
      continue;
    }
    const ownerAgentId = key === ROOT_AGENT_KEY ? null : key;
    for (const item of extractAgentCommsWithMeta(ownerAgentId, snapshot)) {
      rawItems.push(item);
      if (item.edge.kind === "spawn" && !spawnMetaByChildId.has(item.edge.toAgentId)) {
        spawnMetaByChildId.set(item.edge.toAgentId, item);
      }
    }
  }

  const orderedItems = sortExtractedEdgesCausally(rawItems, spawnMetaByChildId, nodeById);
  const allEdges: AgentCommEdge[] = [];
  const edgesByRecordKey = new Map<string, AgentCommEdge[]>();
  const spawnOriginByAgentId = new Map<string, SpawnOrigin>();
  const countsByKind: Record<AgentCommKind, number> = {
    spawn: 0,
    message: 0,
    wait_result: 0,
    notification: 0,
    cancel: 0,
    handoff: 0,
  };
  const sentCounts = new Map<string, number>();
  const receivedCounts = new Map<string, number>();
  const inferredMeta = new Map<string, InferredParticipantMeta>();

  orderedItems.forEach((item, globalOrderIndex) => {
    const rawEdge = item.edge;
    const ownerKey = rawEdge.ownerAgentId ?? ROOT_AGENT_KEY;
    const childKey = rawEdge.fromAgentId === ownerKey ? rawEdge.toAgentId : rawEdge.fromAgentId;
    const childNode = nodeById.get(childKey);
    const edge: AgentCommEdge = {
      ...rawEdge,
      orderIndex: globalOrderIndex,
      role: rawEdge.role ?? childNode?.role ?? null,
      model: rawEdge.model ?? childNode?.model ?? null,
    };

    allEdges.push(edge);
    countsByKind[edge.kind] += 1;
    sentCounts.set(edge.fromAgentId, (sentCounts.get(edge.fromAgentId) ?? 0) + 1);
    receivedCounts.set(edge.toAgentId, (receivedCounts.get(edge.toAgentId) ?? 0) + 1);

    if (childKey !== ROOT_AGENT_KEY) {
      const prev = inferredMeta.get(childKey);
      const isTerminalStatusEdge = edge.kind === "wait_result"
        || edge.kind === "notification"
        || edge.kind === "cancel";
      inferredMeta.set(childKey, {
        label: prev?.label ?? item.spawnedName,
        role: prev?.role ?? edge.role,
        model: prev?.model ?? edge.model,
        status: isTerminalStatusEdge ? (edge.status ?? prev?.status ?? null) : (prev?.status ?? edge.status),
      });
    }

    const recordKey = commRecordKey(edge.ownerAgentId, edge.sourceRecordId);
    const existing = edgesByRecordKey.get(recordKey);
    if (existing === undefined) {
      edgesByRecordKey.set(recordKey, [edge]);
    } else {
      existing.push(edge);
    }

    if (edge.kind === "spawn" && !spawnOriginByAgentId.has(edge.toAgentId)) {
      spawnOriginByAgentId.set(edge.toAgentId, {
        parentAgentId: edge.ownerAgentId,
        parentRecordId: edge.sourceRecordId,
        taskPrompt: edge.body,
        role: edge.role,
        name: item.spawnedName ?? childNode?.display_name ?? null,
      });
    }
  });

  const { participants, labelById } = buildParticipants(
    flatTree,
    orderedSnapshotKeys,
    allEdges,
    sentCounts,
    receivedCounts,
    inferredMeta,
  );
  const visibleEdges = filterCommEdges(allEdges, filter, labelById);

  return {
    participants,
    allEdges,
    visibleEdges,
    edgesByRecordKey,
    spawnOriginByAgentId,
    countsByKind,
  };
}

function orderSnapshotKeys(
  flatTree: readonly FlatAgentEntry[],
  snapshotsByAgent: ReadonlyMap<string, TrajectorySnapshot>,
): readonly string[] {
  const ordered: string[] = [];
  const seen = new Set<string>();
  const add = (key: string): void => {
    if (snapshotsByAgent.has(key) && !seen.has(key)) {
      seen.add(key);
      ordered.push(key);
    }
  };
  add(ROOT_AGENT_KEY);
  for (const entry of flatTree) {
    add(entry.node.agent_id);
  }
  for (const key of [...snapshotsByAgent.keys()].sort((left, right) => left.localeCompare(right))) {
    add(key);
  }
  return ordered;
}

function sortExtractedEdgesCausally(
  rawItems: readonly ExtractedEdgeMeta[],
  spawnMetaByChildId: ReadonlyMap<string, ExtractedEdgeMeta>,
  nodeById: ReadonlyMap<string, WebAgentNode>,
): readonly ExtractedEdgeMeta[] {
  const causalKeyMemo = new Map<string, readonly bigint[]>();
  const birthTimeMemo = new Map<string, WireInteger | null>();
  const fallbackSeq = BigInt(Number.MAX_SAFE_INTEGER);

  const ownerPrefixKey = (agentKey: string, stack: Set<string>): readonly bigint[] => {
    if (agentKey === ROOT_AGENT_KEY) {
      return [];
    }
    const cached = causalKeyMemo.get(agentKey);
    if (cached !== undefined) {
      return cached;
    }
    if (stack.has(agentKey)) {
      return [fallbackSeq, 1n, 0n];
    }
    stack.add(agentKey);
    const spawnMeta = spawnMetaByChildId.get(agentKey);
    const prefix = spawnMeta !== undefined
      ? [...ownerPrefixKey(spawnMeta.edge.fromAgentId, stack), spawnMeta.edge.sequence, 1n, BigInt(spawnMeta.localIndex)]
      : [...ownerPrefixKey(inferParentAgentKey(agentKey, nodeById), stack), fallbackSeq, 1n, 0n];
    stack.delete(agentKey);
    causalKeyMemo.set(agentKey, prefix);
    return prefix;
  };

  const ownerBirthTime = (agentKey: string, stack: Set<string>): WireInteger | null => {
    if (agentKey === ROOT_AGENT_KEY) {
      return null;
    }
    if (birthTimeMemo.has(agentKey)) {
      return birthTimeMemo.get(agentKey) ?? null;
    }
    if (stack.has(agentKey)) {
      return null;
    }
    stack.add(agentKey);
    const spawnMeta = spawnMetaByChildId.get(agentKey);
    const birth = spawnMeta !== undefined
      ? maxNullableInteger(spawnMeta.timestampMs, ownerBirthTime(spawnMeta.edge.fromAgentId, stack))
      : ownerBirthTime(inferParentAgentKey(agentKey, nodeById), stack);
    stack.delete(agentKey);
    birthTimeMemo.set(agentKey, birth);
    return birth;
  };

  const sortable = rawItems.map((item) => {
    const ownerKey = item.edge.ownerAgentId ?? ROOT_AGENT_KEY;
    const causalKey: readonly bigint[] = [
      ...ownerPrefixKey(ownerKey, new Set<string>()),
      item.edge.sequence,
      edgeCausalPhase(item.edge.kind),
      BigInt(item.localIndex),
    ];
    const effectiveTime = item.timestampMs === null
      ? null
      : maxNullableInteger(item.timestampMs, ownerBirthTime(ownerKey, new Set<string>()));
    return { item, causalKey, effectiveTime };
  });

  const allHaveTimestamps = sortable.length > 0 && sortable.every((entry) => entry.effectiveTime !== null);
  sortable.sort((left, right) => {
    if (allHaveTimestamps && left.effectiveTime !== null && right.effectiveTime !== null) {
      const timeCmp = compareIntegers(left.effectiveTime, right.effectiveTime);
      if (timeCmp !== 0) {
        return timeCmp;
      }
    }
    return compareBigIntTuples(left.causalKey, right.causalKey)
      || left.item.edge.id.localeCompare(right.item.edge.id);
  });
  return sortable.map((entry) => entry.item);
}

function buildParticipants(
  flatTree: readonly FlatAgentEntry[],
  orderedSnapshotKeys: readonly string[],
  allEdges: readonly AgentCommEdge[],
  sentCounts: ReadonlyMap<string, number>,
  receivedCounts: ReadonlyMap<string, number>,
  inferredMeta: ReadonlyMap<string, InferredParticipantMeta>,
): { readonly participants: readonly AgentCommsParticipant[]; readonly labelById: ReadonlyMap<string, string> } {
  const participants: AgentCommsParticipant[] = [];
  const seen = new Set<string>();
  const labelById = new Map<string, string>();
  const addParticipant = (participant: AgentCommsParticipant): void => {
    if (seen.has(participant.id)) {
      return;
    }
    seen.add(participant.id);
    participants.push(participant);
    labelById.set(participant.id, participant.label);
  };

  addParticipant({
    id: ROOT_AGENT_KEY,
    agentId: null,
    label: "Root",
    role: null,
    model: null,
    status: null,
    depth: 0,
    sentCount: sentCounts.get(ROOT_AGENT_KEY) ?? 0,
    receivedCount: receivedCounts.get(ROOT_AGENT_KEY) ?? 0,
  });

  for (const entry of flatTree) {
    const id = entry.node.agent_id;
    addParticipant({
      id,
      agentId: id,
      label: agentDisplayLabel(entry.node),
      role: entry.node.role,
      model: entry.node.model,
      status: entry.node.status,
      depth: entry.depth,
      sentCount: sentCounts.get(id) ?? 0,
      receivedCount: receivedCounts.get(id) ?? 0,
    });
  }

  const extras = new Set<string>();
  for (const key of orderedSnapshotKeys) {
    if (!seen.has(key)) {
      extras.add(key);
    }
  }
  for (const edge of allEdges) {
    if (!seen.has(edge.fromAgentId)) {
      extras.add(edge.fromAgentId);
    }
    if (!seen.has(edge.toAgentId)) {
      extras.add(edge.toAgentId);
    }
  }
  for (const id of [...extras].sort((left, right) => left.localeCompare(right))) {
    const meta = inferredMeta.get(id);
    const label = meta?.label !== null && meta?.label !== undefined && meta.label.trim().length > 0
      ? meta.label.trim()
      : id;
    addParticipant({
      id,
      agentId: id,
      label,
      role: meta?.role ?? null,
      model: meta?.model ?? null,
      status: meta?.status ?? null,
      depth: Math.max(1, id.split(".").filter((part) => part.length > 0).length),
      sentCount: sentCounts.get(id) ?? 0,
      receivedCount: receivedCounts.get(id) ?? 0,
    });
  }

  return { participants, labelById };
}

function extractAgentCommsWithMeta(
  ownerAgentId: string | null,
  snapshot: TrajectorySnapshot,
): readonly ExtractedEdgeMeta[] {
  const ownerKey = ownerAgentId ?? ROOT_AGENT_KEY;
  const extracted: ExtractedEdgeMeta[] = [];

  const pushEdge: ToolExtractionContext["pushEdge"] = (edge, timestampMs, spawnedName = null) => {
    const localIndex = extracted.length;
    extracted.push({ edge: { ...edge, orderIndex: localIndex }, spawnedName, timestampMs, localIndex });
  };

  for (const record of [...snapshot.records].sort(compareRecords)) {
    if (record.kind === "user_input" && record.details.type === "message") {
      const notifications = parseSubagentNotifications(record.details.content);
      const timestampMs = record.finished_at_ms ?? record.started_at_ms;
      notifications.forEach((notif, idx) => {
        const previewSource = notif.conclusion
          ?? notif.error
          ?? (notif.changedPaths.length > 0 ? `Changed: ${notif.changedPaths.join(", ")}` : null)
          ?? `Status: ${notif.status}`;
        pushEdge(
          {
            id: `${ownerKey}:${record.id}:notification:${notif.agentId}:${idx}`,
            kind: "notification",
            fromAgentId: notif.agentId,
            toAgentId: ownerKey,
            ownerAgentId,
            sourceRecordId: record.id,
            sequence: record.start_sequence,
            title: `Notification from ${notif.name ?? notif.agentId}`,
            preview: collapsePreview(previewSource),
            body: buildNotificationBody(notif),
            status: notif.status,
            delivery: "async",
            role: notif.role,
            model: notif.model,
            changedPaths: notif.changedPaths,
            error: parseNotificationError(notif.error),
            rawJson: notif.structuredOutput,
          },
          timestampMs,
          notif.name,
        );
      });
      continue;
    }

    if (record.kind !== "tool_call" || record.details.type !== "tool") {
      continue;
    }
    const toolName = record.details.tool.tool_name;
    if (toolName === null) {
      continue;
    }

    const rawOutput = record.details.tool.output?.content ?? null;
    const ctx: ToolExtractionContext = {
      ownerAgentId,
      ownerKey,
      record,
      args: resolveToolArgs(record.details.tool.arguments, record.details.tool.arguments_json),
      output: parseJsonObjectSafe(rawOutput),
      rawOutput,
      startTs: record.started_at_ms ?? record.finished_at_ms,
      endTs: record.finished_at_ms ?? record.started_at_ms,
      pushEdge,
    };

    if (toolName === "spawn_subagents") {
      extractSpawnSubagents(ctx);
    } else if (toolName === "send_subagent_message") {
      extractSendSubagentMessage(ctx);
    } else if (toolName === "wait_subagents") {
      extractWaitSubagents(ctx, ctx.output, ctx.rawOutput, new Set<string>());
    } else if (toolName === "cancel_subagents") {
      extractCancelSubagents(ctx);
    }
  }

  return extracted;
}

interface NormalizedSpawnTaskInput {
  readonly task: string;
  readonly name: string | null;
  readonly role: string | null;
}

function extractSpawnSubagents(ctx: ToolExtractionContext): void {
  const tasks = parseSpawnTaskInputs(ctx.args);
  const waitMode = readOptionalString(ctx.args.wait);
  const rejectedIndices = new Set<number>();
  if (ctx.output !== null && Array.isArray(ctx.output.rejected)) {
    for (const entry of ctx.output.rejected) {
      if (isRecord(entry) && typeof entry.task_index === "number" && Number.isInteger(entry.task_index)) {
        rejectedIndices.add(entry.task_index);
      }
    }
  }

  const acceptedTasks = tasks.filter((_task, index) => !rejectedIndices.has(index));
  const spawnedList = ctx.output !== null && Array.isArray(ctx.output.spawned) ? ctx.output.spawned : [];
  spawnedList.forEach((entry, idx) => {
    if (!isRecord(entry)) {
      return;
    }
    const agentId = readOptionalString(entry.agent_id);
    if (agentId === null) {
      return;
    }
    const pairedTask = pairSpawnTask(acceptedTasks, tasks, idx, readOptionalString(entry.name));
    const name = readOptionalString(entry.name) ?? pairedTask?.name ?? null;
    const taskPrompt = pairedTask?.task ?? ctx.record.summary ?? `Spawned ${name ?? agentId}`;
    ctx.pushEdge(
      {
        id: `${ctx.ownerKey}:${ctx.record.id}:spawn:${agentId}:${idx}`,
        kind: "spawn",
        fromAgentId: ctx.ownerKey,
        toAgentId: agentId,
        ownerAgentId: ctx.ownerAgentId,
        sourceRecordId: ctx.record.id,
        sequence: ctx.record.start_sequence,
        title: `Spawn ${name ?? agentId}`,
        preview: collapsePreview(taskPrompt),
        body: taskPrompt,
        status: readOptionalString(entry.status) ?? "running",
        delivery: waitMode,
        role: readOptionalString(entry.role) ?? pairedTask?.role ?? null,
        model: null,
        changedPaths: [],
        error: ctx.record.diagnostic,
        rawJson: safeJsonStringify(entry) ?? ctx.rawOutput,
      },
      ctx.startTs,
      name,
    );
  });

  const backgroundHandoff = ctx.output !== null && isRecord(ctx.output.background_handoff)
    ? ctx.output.background_handoff
    : null;
  const backgroundHandoffIds = backgroundHandoff !== null
    ? normalizeAgentIdList(backgroundHandoff.handed_off_agent_ids, undefined)
    : [];
  const handedOffIds = new Set<string>(backgroundHandoffIds);

  if (ctx.output !== null && isRecord(ctx.output.wait_result)) {
    extractWaitSubagents(
      ctx,
      ctx.output.wait_result,
      safeJsonStringify(ctx.output.wait_result) ?? ctx.rawOutput,
      handedOffIds,
    );
  }

  if (backgroundHandoff !== null && backgroundHandoffIds.length > 0) {
    const reason = readOptionalString(backgroundHandoff.reason) ?? "background_handoff";
    const message = readOptionalString(backgroundHandoff.message)
      ?? "Subagents remain running in the background.";
    const handoffJson = safeJsonStringify(backgroundHandoff) ?? ctx.rawOutput;
    backgroundHandoffIds.forEach((agentId, idx) => {
      pushHandoffEdge(ctx, agentId, idx, message, reason, handoffJson);
    });
  }
}

function extractSendSubagentMessage(ctx: ToolExtractionContext): void {
  const targetAgentId = readOptionalString(ctx.output?.agent_id) ?? readOptionalString(ctx.args.agent_id);
  if (targetAgentId === null) {
    return;
  }
  const messageText = readOptionalString(ctx.args.message)
    ?? readOptionalString(ctx.output?.message)
    ?? ctx.record.summary
    ?? `Message to ${targetAgentId}`;
  const outcome = readOptionalString(ctx.output?.outcome);
  const isFailureOutcome = outcome === "not_found_or_not_owned"
    || outcome === "saturated"
    || outcome === "session_closing";
  const error = isFailureOutcome && outcome !== null
    ? { code: outcome, message: readOptionalString(ctx.output?.message) ?? `Message delivery failed (${outcome})` }
    : ctx.record.diagnostic;

  ctx.pushEdge(
    {
      id: `${ctx.ownerKey}:${ctx.record.id}:message:${targetAgentId}`,
      kind: "message",
      fromAgentId: ctx.ownerKey,
      toAgentId: targetAgentId,
      ownerAgentId: ctx.ownerAgentId,
      sourceRecordId: ctx.record.id,
      sequence: ctx.record.start_sequence,
      title: `${outcome === "woken" ? "Wake" : "Message"} ${targetAgentId}`,
      preview: collapsePreview(messageText),
      body: messageText,
      status: outcome ?? readOptionalString(ctx.output?.status) ?? ctx.record.status,
      delivery: readOptionalString(ctx.args.delivery),
      role: null,
      model: null,
      changedPaths: [],
      error,
      rawJson: ctx.rawOutput,
    },
    ctx.startTs,
  );

  if (ctx.output !== null && isRecord(ctx.output.wait_result)) {
    extractWaitSubagents(
      ctx,
      ctx.output.wait_result,
      safeJsonStringify(ctx.output.wait_result) ?? ctx.rawOutput,
      new Set<string>(),
    );
  }
}

function extractWaitSubagents(
  ctx: ToolExtractionContext,
  output: Record<string, unknown> | null,
  rawOutput: string | null,
  alreadyHandedOffIds: Set<string>,
): void {
  if (output === null) {
    return;
  }
  const timedOut = output.timed_out === true;
  const yieldedForSteer = output.yielded_for_steer === true;
  const delivery = yieldedForSteer ? "yielded_for_steer" : timedOut ? "timed_out" : null;
  const agents = Array.isArray(output.agents) ? output.agents : [];

  agents.forEach((rawAgent, idx) => {
    const view = parseWaitAgentView(rawAgent);
    if (view === null) {
      return;
    }
    const isActive = view.status === "queued" || view.status === "running";
    const previewSource = view.conclusion
      ?? view.error?.message
      ?? view.commandsSummary
      ?? (view.changedPaths.length > 0 ? `Changed: ${view.changedPaths.join(", ")}` : null)
      ?? `Status: ${view.status}`;
    ctx.pushEdge(
      {
        id: `${ctx.ownerKey}:${ctx.record.id}:wait_result:${view.agentId}:${idx}`,
        kind: "wait_result",
        fromAgentId: view.agentId,
        toAgentId: ctx.ownerKey,
        ownerAgentId: ctx.ownerAgentId,
        sourceRecordId: ctx.record.id,
        sequence: ctx.record.start_sequence,
        title: `${isActive ? "Status" : "Result"} from ${view.name ?? view.agentId}`,
        preview: collapsePreview(previewSource),
        body: buildWaitResultBody(view),
        status: view.status,
        delivery,
        role: view.role,
        model: view.model,
        changedPaths: view.changedPaths,
        error: view.error,
        rawJson: view.rawJson,
      },
      ctx.endTs,
      view.name,
    );
  });

  const handoffNote = readOptionalString(output.handoff_note);
  const pendingIds = normalizeAgentIdList(output.pending_agent_ids, undefined);
  if ((handoffNote !== null || timedOut || yieldedForSteer) && pendingIds.length > 0) {
    const note = handoffNote
      ?? (yieldedForSteer
        ? "Wait yielded early for a steering message; pending subagents remain running in the background."
        : "Observation deadline elapsed; pending subagents remain running in the background.");
    pendingIds.forEach((agentId, idx) => {
      if (alreadyHandedOffIds.has(agentId)) {
        return;
      }
      alreadyHandedOffIds.add(agentId);
      pushHandoffEdge(ctx, agentId, idx, note, delivery ?? "background", rawOutput);
    });
  }
}

function pushHandoffEdge(
  ctx: ToolExtractionContext,
  agentId: string,
  idx: number,
  message: string,
  delivery: string,
  rawJson: string | null,
): void {
  ctx.pushEdge(
    {
      id: `${ctx.ownerKey}:${ctx.record.id}:handoff:${agentId}:${idx}`,
      kind: "handoff",
      fromAgentId: ctx.ownerKey,
      toAgentId: agentId,
      ownerAgentId: ctx.ownerAgentId,
      sourceRecordId: ctx.record.id,
      sequence: ctx.record.start_sequence,
      title: `Background handoff → ${agentId}`,
      preview: collapsePreview(message),
      body: message,
      status: "running",
      delivery,
      role: null,
      model: null,
      changedPaths: [],
      error: null,
      rawJson,
    },
    ctx.endTs,
  );
}

function extractCancelSubagents(ctx: ToolExtractionContext): void {
  const orderedIds: string[] = [...normalizeAgentIdList(ctx.args.agent_ids, ctx.args.agent_id)];
  const seen = new Set<string>(orderedIds);
  const viewsById = new Map<string, ParsedWaitAgentView>();

  if (ctx.output !== null && Array.isArray(ctx.output.agents)) {
    for (const rawAgent of ctx.output.agents) {
      const view = parseWaitAgentView(rawAgent);
      if (view === null) {
        continue;
      }
      viewsById.set(view.agentId, view);
      if (!seen.has(view.agentId)) {
        seen.add(view.agentId);
        orderedIds.push(view.agentId);
      }
    }
  }

  const fallbackStatus = ctx.record.status === "running"
    || ctx.record.status === "pending"
    || ctx.record.status === "failed"
    ? ctx.record.status
    : "cancelled";

  orderedIds.forEach((targetId, idx) => {
    const view = viewsById.get(targetId);
    const label = view?.name ?? targetId;
    const status = view?.status ?? fallbackStatus;
    const error = view?.error ?? ctx.record.diagnostic;
    ctx.pushEdge(
      {
        id: `${ctx.ownerKey}:${ctx.record.id}:cancel:${targetId}:${idx}`,
        kind: "cancel",
        fromAgentId: ctx.ownerKey,
        toAgentId: targetId,
        ownerAgentId: ctx.ownerAgentId,
        sourceRecordId: ctx.record.id,
        sequence: ctx.record.start_sequence,
        title: `Cancel ${label}`,
        preview: collapsePreview(error?.message ?? `Cancelled ${label} (${status})`),
        body: view !== undefined
          ? buildWaitResultBody(view, `Cancelled ${label} (${status}).`)
          : `Requested cancellation of ${label}.`,
        status,
        delivery: null,
        role: view?.role ?? null,
        model: view?.model ?? null,
        changedPaths: view?.changedPaths ?? [],
        error,
        rawJson: view?.rawJson ?? ctx.rawOutput,
      },
      ctx.startTs,
      view?.name ?? null,
    );
  });
}

function parseSpawnTaskInputs(args: Record<string, unknown>): readonly NormalizedSpawnTaskInput[] {
  if (Array.isArray(args.tasks)) {
    return args.tasks.flatMap((item) => {
      if (!isRecord(item)) {
        return [];
      }
      const task = readOptionalString(item.task);
      return task === null
        ? []
        : [{ task, name: readOptionalString(item.name), role: readOptionalString(item.role) }];
    });
  }
  const singleTask = readOptionalString(args.task);
  return singleTask === null
    ? []
    : [{ task: singleTask, name: readOptionalString(args.name), role: readOptionalString(args.role) }];
}

function pairSpawnTask(
  acceptedTasks: readonly NormalizedSpawnTaskInput[],
  allTasks: readonly NormalizedSpawnTaskInput[],
  spawnedIndex: number,
  spawnedName: string | null,
): NormalizedSpawnTaskInput | undefined {
  return acceptedTasks[spawnedIndex]
    ?? (spawnedName !== null ? allTasks.find((candidate) => candidate.name === spawnedName) : undefined)
    ?? allTasks[spawnedIndex];
}

function parseWaitAgentView(value: unknown): ParsedWaitAgentView | null {
  if (!isRecord(value)) {
    return null;
  }
  const agentId = readOptionalString(value.agent_id);
  if (agentId === null) {
    return null;
  }
  const changedPaths = Array.isArray(value.changed_paths)
    ? value.changed_paths.filter((item): item is string => typeof item === "string" && item.length > 0)
    : [];
  const error = isRecord(value.error)
    && typeof value.error.code === "string"
    && typeof value.error.message === "string"
    ? { code: value.error.code, message: value.error.message }
    : null;
  return {
    agentId,
    name: readOptionalString(value.name),
    role: readOptionalString(value.role),
    model: readOptionalString(value.model),
    status: readOptionalString(value.status) ?? "running",
    conclusion: readOptionalString(value.conclusion),
    structuredOutput: value.structured_output === undefined || value.structured_output === null
      ? null
      : safeJsonStringify(value.structured_output),
    changedPaths,
    commandsSummary: formatCommandsRunSummary(value.commands_run),
    error,
    rawJson: safeJsonStringify(value) ?? "{}",
  };
}

function formatCommandsRunSummary(value: unknown): string | null {
  if (!Array.isArray(value) || value.length === 0) {
    return null;
  }
  const lines: string[] = [];
  for (const item of value) {
    if (!isRecord(item) || typeof item.command !== "string") {
      continue;
    }
    const badge = typeof item.exit_code === "number"
      ? `exit ${item.exit_code}`
      : item.timed_out === true
        ? "timed_out"
        : item.background === true
          ? "background"
          : typeof item.status === "string"
            ? item.status
            : "ok";
    lines.push(`[${badge}] ${item.command}`);
  }
  return lines.length > 0 ? lines.join("\n") : null;
}

function buildWaitResultBody(view: ParsedWaitAgentView, fallback?: string): string {
  const sections: string[] = [];
  if (view.conclusion !== null) {
    sections.push(view.conclusion);
  }
  if (view.structuredOutput !== null) {
    sections.push(`Structured output:\n${view.structuredOutput}`);
  }
  if (view.error !== null) {
    sections.push(`Error (${view.error.code}): ${view.error.message}`);
  }
  if (sections.length === 0 && view.commandsSummary !== null) {
    sections.push(view.commandsSummary);
  }
  return sections.length > 0 ? sections.join("\n\n") : (fallback ?? `Status: ${view.status}`);
}

function buildNotificationBody(notif: ParsedSubagentNotification): string {
  const sections: string[] = [];
  if (notif.conclusion !== null) {
    sections.push(notif.conclusion);
  }
  if (notif.structuredOutput !== null) {
    sections.push(`Structured output:\n${notif.structuredOutput}`);
  }
  if (notif.error !== null) {
    sections.push(`Error: ${notif.error}`);
  }
  return sections.length > 0 ? sections.join("\n\n") : notif.rawBlock;
}

function parseXmlAttributes(attrText: string): ReadonlyMap<string, string> {
  const attrs = new Map<string, string>();
  const pattern = /([A-Za-z_][A-Za-z0-9_-]*)\s*=\s*"([^"]*)"/g;
  for (let match = pattern.exec(attrText); match !== null; match = pattern.exec(attrText)) {
    if (match[1] !== undefined && match[2] !== undefined) {
      attrs.set(match[1], match[2]);
    }
  }
  return attrs;
}

interface ParsedNotificationBody {
  readonly model: string | null;
  readonly changedPaths: readonly string[];
  readonly failedToolCalls: number | null;
  readonly activeChildren: number | null;
  readonly error: string | null;
  readonly conclusion: string | null;
  readonly structuredOutput: string | null;
  readonly continueNote: string | null;
}

function parseNotificationBody(rawBody: string): ParsedNotificationBody {
  const lines = rawBody.replace(/\r\n?/g, "\n").split("\n");
  while (lines.length > 0 && (lines[lines.length - 1]?.trim().length ?? 0) === 0) {
    lines.pop();
  }
  while (lines.length > 0 && (lines[0]?.trim().length ?? 0) === 0) {
    lines.shift();
  }

  let continueNote: string | null = null;
  const lastLine = lines[lines.length - 1];
  if (lastLine !== undefined && lastLine.startsWith("continue:")) {
    continueNote = nonEmptyOrNull(lastLine.slice("continue:".length));
    lines.pop();
    while (lines.length > 0 && (lines[lines.length - 1]?.trim().length ?? 0) === 0) {
      lines.pop();
    }
  }

  let model: string | null = null;
  let changedPaths: string[] = [];
  let failedToolCalls: number | null = null;
  let activeChildren: number | null = null;
  let error: string | null = null;
  let conclusion: string | null = null;
  let structuredOutput: string | null = null;

  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index] ?? "";
    if (line.startsWith("changed_paths:")) {
      changedPaths = parseChangedPathsLine(line.slice("changed_paths:".length));
    } else if (line.trimEnd() === "commands_run:") {
      while (index + 1 < lines.length) {
        const nextLine = lines[index + 1] ?? "";
        if (!nextLine.startsWith("  ") && !nextLine.startsWith("\t")) {
          break;
        }
        index += 1;
      }
    } else if (line.startsWith("failed_tool_calls:")) {
      failedToolCalls = parseNonNegativeInt(line.slice("failed_tool_calls:".length));
    } else if (line.startsWith("active_children:")) {
      activeChildren = parseNonNegativeInt(line.slice("active_children:".length));
    } else if (line.startsWith("model:")) {
      model = nonEmptyOrNull(line.slice("model:".length));
    } else if (line.startsWith("error:")) {
      error = nonEmptyOrNull(line.slice("error:".length));
    } else if (line.startsWith("conclusion:")) {
      const inlineText = line.slice("conclusion:".length).trim();
      const split = splitStructuredOutputFromTail(lines.slice(index + 1));
      const parts = inlineText.length > 0 ? [inlineText, ...split.before] : split.before;
      conclusion = nonEmptyMultilineOrNull(parts.join("\n"));
      structuredOutput = split.structuredOutput;
      break;
    } else if (line.startsWith("structured_output:")) {
      const inlineText = line.slice("structured_output:".length).trim();
      const rest = lines.slice(index + 1);
      structuredOutput = nonEmptyMultilineOrNull((inlineText.length > 0 ? [inlineText, ...rest] : rest).join("\n"));
      break;
    }
  }

  return { model, changedPaths, failedToolCalls, activeChildren, error, conclusion, structuredOutput, continueNote };
}

function splitStructuredOutputFromTail(lines: readonly string[]): {
  readonly before: readonly string[];
  readonly structuredOutput: string | null;
} {
  for (let idx = lines.length - 1; idx >= 0; idx -= 1) {
    const candidate = lines[idx];
    if (candidate === undefined || !/^structured_output:\s*$/.test(candidate)) {
      continue;
    }
    const tailText = lines.slice(idx + 1).join("\n").trim();
    if (tailText.length > 0 && looksLikeStructuredOutput(tailText)) {
      return { before: lines.slice(0, idx), structuredOutput: tailText };
    }
  }
  return { before: lines, structuredOutput: null };
}

function looksLikeStructuredOutput(text: string): boolean {
  const withoutTruncation = text.replace(/\n?\.\.\.\[truncated;[^\]]*\]\s*$/, "").trim();
  if (withoutTruncation.length === 0) {
    return false;
  }
  try {
    JSON.parse(withoutTruncation);
    return true;
  } catch {
    return withoutTruncation[0] === "{" || withoutTruncation[0] === "[";
  }
}

function parseChangedPathsLine(raw: string): string[] {
  return raw
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part.length > 0 && !/^\.\.\.\s*\(\+\d+\s+more\)$/.test(part));
}

function parseNotificationError(
  rawError: string | null,
): { readonly code: string; readonly message: string } | null {
  if (rawError === null) {
    return null;
  }
  const sepIndex = rawError.indexOf(": ");
  if (sepIndex > 0) {
    const code = rawError.slice(0, sepIndex).trim();
    const message = rawError.slice(sepIndex + 2).trim();
    if (/^[A-Za-z0-9_.-]+$/.test(code) && message.length > 0) {
      return { code, message };
    }
  }
  return { code: "subagent_error", message: rawError };
}

function filterCommEdges(
  edges: readonly AgentCommEdge[],
  filter: AgentCommsFilter,
  labelById: ReadonlyMap<string, string>,
): readonly AgentCommEdge[] {
  const scopeAgentId = filter.agentId?.trim() ?? "";
  const terms = parseQueryTerms(filter.query);
  if (scopeAgentId.length === 0 && filter.kinds.size === 0 && terms.length === 0) {
    return edges;
  }
  return edges.filter((edge) => {
    if (scopeAgentId.length > 0 && edge.fromAgentId !== scopeAgentId && edge.toAgentId !== scopeAgentId) {
      return false;
    }
    if (filter.kinds.size > 0 && !filter.kinds.has(edge.kind)) {
      return false;
    }
    if (terms.length === 0) {
      return true;
    }
    const corpus = buildEdgeSearchCorpus(edge, labelById);
    return terms.every((term) => corpus.includes(term));
  });
}

function buildEdgeSearchCorpus(edge: AgentCommEdge, labelById: ReadonlyMap<string, string>): string {
  const parts: string[] = [
    edge.id,
    edge.kind,
    edge.kind.replaceAll("_", " "),
    edge.fromAgentId,
    edge.toAgentId,
    labelById.get(edge.fromAgentId) ?? "",
    labelById.get(edge.toAgentId) ?? "",
    edge.sourceRecordId,
    edge.title,
    edge.preview,
    edge.body,
    edge.status ?? "",
    edge.delivery ?? "",
    edge.role ?? "",
    edge.model ?? "",
    edge.error?.code ?? "",
    edge.error?.message ?? "",
    ...edge.changedPaths,
  ];
  return parts.join(" ").toLocaleLowerCase();
}

function edgeCausalPhase(kind: AgentCommKind): bigint {
  return kind === "spawn" || kind === "message" || kind === "cancel" ? 0n : 2n;
}

function inferParentAgentKey(agentKey: string, nodeById: ReadonlyMap<string, WebAgentNode>): string {
  const node = nodeById.get(agentKey);
  if (node !== undefined) {
    return node.parent_agent_id ?? ROOT_AGENT_KEY;
  }
  const lastDot = agentKey.lastIndexOf(".");
  return lastDot > 0 ? agentKey.slice(0, lastDot) : ROOT_AGENT_KEY;
}

function compareBigIntTuples(left: readonly bigint[], right: readonly bigint[]): number {
  const len = Math.min(left.length, right.length);
  for (let index = 0; index < len; index += 1) {
    const cmp = compareIntegers(left[index] ?? 0n, right[index] ?? 0n);
    if (cmp !== 0) {
      return cmp;
    }
  }
  return left.length - right.length;
}

function maxNullableInteger(left: WireInteger | null, right: WireInteger | null): WireInteger | null {
  if (left === null) {
    return right;
  }
  if (right === null) {
    return left;
  }
  return left > right ? left : right;
}

function resolveToolArgs(argsObject: JsonObject, argsJson: string): Record<string, unknown> {
  return Object.keys(argsObject).length > 0
    ? (argsObject as Record<string, JsonValue>)
    : (parseJsonObjectSafe(argsJson) ?? {});
}

function normalizeAgentIdList(agentIdsValue: unknown, agentIdValue: unknown): readonly string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  const add = (candidate: unknown): void => {
    const value = readOptionalString(candidate);
    if (value !== null && !seen.has(value)) {
      seen.add(value);
      out.push(value);
    }
  };
  if (Array.isArray(agentIdsValue)) {
    agentIdsValue.forEach(add);
  } else {
    add(agentIdsValue);
  }
  add(agentIdValue);
  return out;
}

function parseJsonObjectSafe(raw: string | null): Record<string, unknown> | null {
  if (raw === null || raw.trim().length === 0) {
    return null;
  }
  try {
    const parsed: unknown = JSON.parse(raw);
    return isRecord(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

function safeJsonStringify(value: unknown): string | null {
  try {
    return JSON.stringify(value) ?? null;
  } catch {
    return null;
  }
}

function collapsePreview(text: string): string {
  const collapsed = text.replace(/\s+/g, " ").trim();
  return collapsed.length > 140 ? `${collapsed.slice(0, 139)}…` : collapsed;
}

function readOptionalString(value: unknown): string | null {
  if (typeof value !== "string") {
    return null;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function nonEmptyOrNull(value: string | undefined): string | null {
  if (value === undefined) {
    return null;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function nonEmptyMultilineOrNull(value: string): string | null {
  const stripped = value.replace(/^(?:\s*\n)+|(?:\n\s*)+$/g, "");
  return stripped.trim().length > 0 ? stripped : null;
}

function parseNonNegativeInt(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) {
    return null;
  }
  const parsed = Number.parseInt(trimmed, 10);
  return Number.isSafeInteger(parsed) ? parsed : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
