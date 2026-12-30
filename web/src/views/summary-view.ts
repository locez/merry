import type { DerivedTrajectory, ViewState } from "../model/types.js";
import type { TrajectorySnapshot } from "../trajectory-contract.js";
import { escapeHtml, formatDurationMs } from "../trajectory-format.js";

/** Renders the session summary strip with metrics, error filter shortcut, and prompt/tool triggers. */
export function renderSummaryHtml(
  snapshot: TrajectorySnapshot,
  derived: DerivedTrajectory,
  state: ViewState,
): string {
  const { stats } = derived;
  const durationLabel = stats.totalDurationMs !== null ? "Duration" : "Records";
  const durationValue = stats.totalDurationMs !== null
    ? formatDurationMs(stats.totalDurationMs)
    : `${stats.totalRecords}`;
  const toolBreakdown = buildToolBreakdown(stats.toolSucceededCount, stats.toolFailedCount, stats.toolRunningCount);
  const errorsActive = state.filter.errorsOnly;
  const runningActive = state.filter.statuses.includes("running");

  return `
    <section class="summary-strip" aria-label="Session summary">
      ${metricHtml("Status", snapshot.closed ? "Closed" : "Live")}
      ${metricHtml("Revision", snapshot.revision.toString())}
      ${metricHtml("Seq", `#${snapshot.latest_sequence.toString()}`)}
      ${metricHtml("Turns", stats.turnCount.toString())}
      ${metricHtml("Tools", stats.toolCallCount.toString(), toolBreakdown)}
      ${metricHtml(durationLabel, durationValue)}
      <button
        class="summary-pill ${stats.errorCount > 0 ? "summary-pill-error" : ""} ${errorsActive ? "is-active" : ""}"
        type="button"
        data-action="toggle-errors"
        aria-pressed="${errorsActive}"
        title="Filter to failed, cancelled, or diagnostic events"
      >Errors ${stats.errorCount}</button>
      ${stats.runningCount > 0 ? `
        <button
          class="summary-pill ${runningActive ? "is-active" : ""}"
          type="button"
          data-action="toggle-status"
          data-status="running"
          aria-pressed="${runningActive}"
          title="Filter to in-progress events"
        >Running ${stats.runningCount}</button>` : ""}
      <div class="summary-triggers">
        <button
          class="summary-pill"
          type="button"
          data-action="open-modal"
          data-modal="prompt"
          title="Inspect session system prompt blocks"
        >System Prompt (${stats.promptBlockCount})</button>
        <button
          class="summary-pill"
          type="button"
          data-action="open-modal"
          data-modal="tools"
          title="Inspect session tool specifications"
        >Tool Specs (${stats.toolSpecCount})</button>
      </div>
    </section>`;
}

function metricHtml(label: string, value: string, detail?: string): string {
  const detailMarkup = detail !== undefined && detail.length > 0
    ? `<small>${escapeHtml(detail)}</small>`
    : "";
  return `
    <div class="summary-metric">
      <span>${escapeHtml(label)}</span>
      <strong>${escapeHtml(value)}</strong>
      ${detailMarkup}
    </div>`;
}

function buildToolBreakdown(succeeded: number, failed: number, running: number): string {
  const parts: string[] = [];
  if (succeeded > 0) {
    parts.push(`${succeeded} ok`);
  }
  if (failed > 0) {
    parts.push(`${failed} err`);
  }
  if (running > 0) {
    parts.push(`${running} run`);
  }
  return parts.length > 0 ? `(${parts.join(" · ")})` : "";
}
