import type { DerivedTrajectory, ViewState } from "../model/types.js";
import {
  TRAJECTORY_LANE_VALUES,
  type TrajectoryLane,
  type TrajectoryRecord,
} from "../trajectory-contract.js";
import { escapeHtml, formatDurationMs } from "../trajectory-format.js";
import type { TimelineBucket, TimelineSpan } from "../trajectory-timeline.js";

const LANE_LABELS: Readonly<Record<TrajectoryLane, string>> = {
  input: "Input",
  model: "Model",
  tools: "Tools",
  system: "System",
};

/** Renders the collapsible interactive timeline/minimap panel with turn bands, bucketing, and lane filters. */
export function renderTimelineHtml(derived: DerivedTrajectory, state: ViewState): string {
  const { timeline } = derived;
  const collapsed = state.timelineCollapsed;
  const caption = buildTimelineCaption(derived);
  const timeDisabledAttr = timeline.canUseTimeScale
    ? ""
    : ' disabled title="Wall-clock timestamps are not recorded in this session"';

  return `
    <section class="overview-panel ${collapsed ? "is-collapsed" : ""}" aria-label="Trajectory timeline">
      <div class="overview-header">
        <div class="overview-title-group">
          <button
            class="icon-btn"
            type="button"
            data-action="toggle-timeline"
            aria-expanded="${!collapsed}"
            aria-label="${collapsed ? "Expand timeline" : "Collapse timeline"}"
            title="${collapsed ? "Expand timeline" : "Collapse timeline"}"
          >${collapsed ? "&#9656;" : "&#9662;"}</button>
          <div>
            <h2>Timeline</h2>
            <span class="muted">${escapeHtml(caption)}</span>
          </div>
        </div>
        <div class="overview-controls">
          <div class="timeline-legend" role="group" aria-label="Filter by lane">
            ${TRAJECTORY_LANE_VALUES.map((lane) => renderLegendChip(lane, state.filter.lanes)).join("")}
          </div>
          <div class="timeline-scale-toggle" role="group" aria-label="Timeline scale">
            <button
              type="button"
              class="${timeline.effectiveMode === "sequence" ? "is-active" : ""}"
              aria-pressed="${timeline.effectiveMode === "sequence"}"
              data-action="set-timeline-scale"
              data-scale="sequence"
            >Sequence</button>
            <button
              type="button"
              class="${timeline.effectiveMode === "time" ? "is-active" : ""}"
              aria-pressed="${timeline.effectiveMode === "time"}"
              data-action="set-timeline-scale"
              data-scale="time"${timeDisabledAttr}
            >Time</button>
          </div>
        </div>
      </div>
      <div class="timeline-canvas">
        <div class="timeline-axis" aria-hidden="true">
          ${timeline.ticks.map((tick) => `<span class="timeline-tick" style="left:${tick.position}%">${escapeHtml(tick.label)}</span>`).join("")}
        </div>
        <div class="timeline-tracks-wrap">
          ${renderTurnBands(derived)}
          ${TRAJECTORY_LANE_VALUES.map((lane) => renderLaneRow(lane, derived, state)).join("")}
        </div>
      </div>
    </section>`;
}

function buildTimelineCaption(derived: DerivedTrajectory): string {
  const { timeline, modeRecords } = derived;
  const parts: string[] = [];
  if (timeline.hasTimingData && timeline.totalDurationMs !== null) {
    parts.push(`Total ${formatDurationMs(timeline.totalDurationMs)}`);
    parts.push(`${timeline.timedRecordCount} timed`);
  } else {
    parts.push(`Sequence scale`);
    parts.push(`${modeRecords.length} events`);
  }
  if (timeline.bucketed) {
    parts.push("density-bucketed");
  }
  return parts.join(" · ");
}

function renderLegendChip(lane: TrajectoryLane, activeLanes: readonly TrajectoryLane[]): string {
  const hasFilter = activeLanes.length > 0;
  const isActive = activeLanes.includes(lane);
  const stateClass = hasFilter ? (isActive ? "is-active" : "is-dim") : "";
  return `
    <button
      class="legend-chip ${stateClass}"
      type="button"
      data-action="toggle-lane"
      data-lane="${lane}"
      aria-pressed="${isActive}"
      title="Toggle ${LANE_LABELS[lane]} lane filter"
    ><span class="legend-chip-dot lane-${lane}" aria-hidden="true"></span>${LANE_LABELS[lane]}</button>`;
}

function renderTurnBands(derived: DerivedTrajectory): string {
  const { turnBands } = derived.timeline;
  if (turnBands.length === 0) {
    return "";
  }
  const showLabels = turnBands.length <= 24;
  return `
    <div class="timeline-bands-layer" aria-hidden="true">
      ${turnBands.map((band) => `
        <div class="timeline-turn-band" style="left:${band.left}%;width:${band.width}%">
          ${showLabels ? `<span class="timeline-turn-band-label">${escapeHtml(band.label)}</span>` : ""}
        </div>`).join("")}
    </div>`;
}

function renderLaneRow(lane: TrajectoryLane, derived: DerivedTrajectory, state: ViewState): string {
  const { timeline } = derived;
  const trackItems = timeline.bucketed
    ? timeline.bucketsByLane[lane].map((bucket) => renderBucket(bucket, derived)).join("")
    : timeline.spansByLane[lane].map((span) => renderSpan(span, derived, state)).join("");

  return `
    <div class="timeline-lane">
      <div class="timeline-lane-label">
        <span class="legend-chip-dot lane-${lane}" aria-hidden="true"></span>${LANE_LABELS[lane]}
      </div>
      <div class="timeline-track">
        ${trackItems}
      </div>
    </div>`;
}

function renderSpan(span: TimelineSpan, derived: DerivedTrajectory, state: ViewState): string {
  const record = derived.recordById.get(span.recordId);
  const selected = state.selectedRecordId === span.recordId;
  const matched = derived.visibleRecordIds.has(span.recordId);
  const classes = [
    "timeline-bar",
    `lane-${span.lane}`,
    span.kind === "compaction" ? "kind-compaction" : "",
    selected ? "is-selected" : "",
    matched ? "" : "is-dim",
    span.isError ? "is-failed" : "",
    span.isRunning ? "is-running" : "",
  ].filter((value) => value.length > 0).join(" ");

  const title = record === undefined ? span.recordId : tooltipTitleForRecord(record);
  const seq = span.endSequence === span.startSequence
    ? `#${span.startSequence}`
    : `#${span.startSequence} -> #${span.endSequence}`;
  const duration = span.durationMs !== null ? ` · ${formatDurationMs(span.durationMs)}` : "";
  const meta = `${seq} · ${span.status}${duration}`;
  const snippet = record?.summary ? record.summary.replace(/\s+/g, " ").trim().slice(0, 120) : "";

  return `
    <button
      class="${classes}"
      type="button"
      style="left:${span.left}%;width:${span.width}%"
      data-action="select-timeline"
      data-record-id="${escapeHtml(span.recordId)}"
      data-tooltip-title="${escapeHtml(title)}"
      data-tooltip-meta="${escapeHtml(meta)}"
      data-tooltip-body="${escapeHtml(snippet)}"
      aria-label="${escapeHtml(`${title} (${meta})`)}"></button>`;
}

function renderBucket(bucket: TimelineBucket, derived: DerivedTrajectory): string {
  const hasVisibleMatch = bucket.recordIds.some((id) => derived.visibleRecordIds.has(id));
  const classes = [
    "timeline-bucket",
    `lane-${bucket.lane}`,
    bucket.containsSelected ? "is-selected" : "",
    hasVisibleMatch ? "" : "is-dim",
    bucket.failedCount > 0 ? "is-failed" : "",
    bucket.runningCount > 0 && bucket.failedCount === 0 ? "is-running" : "",
  ].filter((value) => value.length > 0).join(" ");

  const seq = bucket.endSequence === bucket.startSequence
    ? `#${bucket.startSequence}`
    : `#${bucket.startSequence} -> #${bucket.endSequence}`;
  const title = `${LANE_LABELS[bucket.lane]} cluster (${bucket.count} events)`;
  const metaParts = [seq];
  if (bucket.failedCount > 0) {
    metaParts.push(`${bucket.failedCount} failed`);
  }
  if (bucket.runningCount > 0) {
    metaParts.push(`${bucket.runningCount} running`);
  }
  const meta = metaParts.join(" · ");

  return `
    <button
      class="${classes}"
      type="button"
      style="left:${bucket.left}%;width:${bucket.width}%"
      data-action="select-timeline"
      data-record-id="${escapeHtml(bucket.representativeRecordId)}"
      data-tooltip-title="${escapeHtml(title)}"
      data-tooltip-meta="${escapeHtml(meta)}"
      data-tooltip-body="Click to jump to representative record"
      aria-label="${escapeHtml(`${title}, ${meta}`)}"
    >${bucket.count > 1 ? bucket.count : ""}</button>`;
}

function tooltipTitleForRecord(record: TrajectoryRecord): string {
  if (record.details.type === "tool" && record.details.tool.tool_name !== null) {
    return record.details.tool.tool_name;
  }
  return record.label;
}
