import assert from "node:assert/strict";
import test from "node:test";
import { buildEnhancedTimeline, buildTimelineScale } from "../dist/trajectory-timeline.js";

function record(id, sequence, order = 0) {
  return { id, start_sequence: BigInt(sequence), sequence_order: order };
}

function fullRecord(id, sequence, overrides = {}) {
  return {
    id,
    lane: "tools",
    kind: "tool_call",
    label: id,
    summary: null,
    status: "succeeded",
    start_sequence: BigInt(sequence),
    sequence_order: 0,
    turn_id: 1n,
    end_sequence: BigInt(sequence),
    parent_id: null,
    tool_call_id: null,
    diagnostic: null,
    started_at_ms: null,
    finished_at_ms: null,
    details: { type: "none" },
    ...overrides,
  };
}

test("timeline positions visible sequence groups without reserving hidden gaps", () => {
  const scale = buildTimelineScale([
    record("first", 1),
    record("batch-a", 8, 0),
    record("batch-b", 8, 1),
    record("last", 22),
  ], 22n);

  const first = scale.positions.get("first");
  const batchA = scale.positions.get("batch-a");
  const batchB = scale.positions.get("batch-b");
  const last = scale.positions.get("last");
  assert.ok(first !== undefined);
  assert.ok(batchA !== undefined);
  assert.ok(batchB !== undefined);
  assert.ok(last !== undefined);
  assert.ok(first.left < batchA.left);
  assert.ok(batchA.left < batchB.left);
  assert.ok(batchB.left < last.left);
  assert.ok(last.left + last.width <= 100);
  assert.deepEqual(scale.ticks.map((tick) => tick.sequence), [0n, 1n, 8n, 22n]);
});

test("empty timelines still expose the journal endpoint", () => {
  const scale = buildTimelineScale([], 22n);

  assert.deepEqual(scale.ticks, [
    { sequence: 0n, position: 0 },
    { sequence: 22n, position: 100 },
  ]);
  assert.equal(scale.positions.size, 0);
});

test("buildEnhancedTimeline switches cleanly between sequence and wall-clock time scales", () => {
  const records = [
    fullRecord("u1", 1, { lane: "input", kind: "user_input", turn_id: 1n, started_at_ms: 1000n, finished_at_ms: 1050n }),
    fullRecord("t1", 2, { lane: "tools", kind: "tool_call", turn_id: 1n, status: "failed", started_at_ms: 1100n, finished_at_ms: 3100n }),
    fullRecord("a1", 3, { lane: "model", kind: "assistant_message", turn_id: 1n, started_at_ms: 3200n, finished_at_ms: 4000n }),
    fullRecord("u2", 4, { lane: "input", kind: "user_input", turn_id: 2n, started_at_ms: 5000n, finished_at_ms: 5100n }),
  ];

  const timed = buildEnhancedTimeline(records, {
    fallbackLatestSequence: 4n,
    scaleMode: "time",
  });

  assert.equal(timed.effectiveMode, "time");
  assert.equal(timed.hasTimingData, true);
  assert.equal(timed.canUseTimeScale, true);
  assert.equal(timed.timedRecordCount, 4);
  assert.equal(timed.totalDurationMs, 4100n);
  assert.equal(timed.bucketed, false);
  assert.equal(timed.turnBands.length, 2);
  assert.equal(timed.turnBands[0].label, "T01");
  assert.equal(timed.turnBands[1].label, "T02");
  assert.equal(timed.ticks[0].label, "+0s");
  assert.equal(timed.ticks.at(-1)?.label, "+4.10s");

  const toolSpan = timed.spansByLane.tools[0];
  assert.ok(toolSpan);
  assert.equal(toolSpan.isError, true);
  assert.equal(toolSpan.durationMs, 2000n);
  assert.ok(toolSpan.width > 40);
});

test("buildEnhancedTimeline degrades to sequence mode when timestamps are absent", () => {
  const records = [
    fullRecord("u1", 1, { lane: "input", kind: "user_input", turn_id: 1n }),
    fullRecord("t1", 2, { lane: "tools", kind: "tool_call", turn_id: 1n, end_sequence: 4n }),
    fullRecord("a1", 4, { lane: "model", kind: "assistant_message", turn_id: 1n }),
  ];

  const timeline = buildEnhancedTimeline(records, {
    fallbackLatestSequence: 4n,
    scaleMode: "time",
  });

  assert.equal(timeline.requestedMode, "time");
  assert.equal(timeline.effectiveMode, "sequence");
  assert.equal(timeline.hasTimingData, false);
  assert.equal(timeline.totalDurationMs, null);
  const toolPos = timeline.positions.get("t1");
  const endPos = timeline.positions.get("a1");
  assert.ok(toolPos && endPos);
  assert.ok(toolPos.left + toolPos.width >= endPos.left);
});

test("buildEnhancedTimeline buckets large trajectories and prioritizes selected or error representative", () => {
  const records = [];
  for (let index = 1; index <= 600; index += 1) {
    const lane = index % 4 === 1 ? "input" : index % 4 === 2 ? "tools" : index % 4 === 3 ? "model" : "system";
    const kind = lane === "input" ? "user_input" : lane === "tools" ? "tool_call" : lane === "model" ? "assistant_message" : "lifecycle";
    const status = index === 122 ? "failed" : index === 598 ? "running" : "succeeded";
    records.push(fullRecord(`rec-${index}`, index, {
      lane,
      kind,
      status,
      turn_id: BigInt(Math.ceil(index / 25)),
    }));
  }

  const timeline = buildEnhancedTimeline(records, {
    fallbackLatestSequence: 600n,
    scaleMode: "sequence",
    selectedRecordId: "rec-302",
  });

  assert.equal(timeline.bucketed, true);
  assert.ok(timeline.bucketsByLane.tools.length > 0);
  assert.ok(timeline.bucketsByLane.tools.length <= 48);
  assert.equal(timeline.ticks[0]?.sequence, 1n);

  for (let index = 1; index < timeline.bucketsByLane.tools.length; index += 1) {
    const prev = timeline.bucketsByLane.tools[index - 1];
    const curr = timeline.bucketsByLane.tools[index];
    assert.ok(prev.left + prev.width <= curr.left + 1e-9);
  }

  const errorBucket = timeline.bucketsByLane.tools.find((bucket) => bucket.recordIds.includes("rec-122"));
  assert.ok(errorBucket);
  assert.equal(errorBucket.failedCount, 1);
  assert.equal(errorBucket.representativeRecordId, "rec-122");

  const selectedBucket = timeline.bucketsByLane.tools.find((bucket) => bucket.recordIds.includes("rec-302"));
  assert.ok(selectedBucket);
  assert.equal(selectedBucket.containsSelected, true);
  assert.equal(selectedBucket.representativeRecordId, "rec-302");
});
