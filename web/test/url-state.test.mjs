import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_FILTER } from "../dist/model/filter-model.js";
import {
  DEFAULT_URL_DEFAULTS,
  buildRecordPermalink,
  parseUrlState,
  serializeUrlState,
} from "../dist/model/url-state.js";

test("serializeUrlState omits defaults and round-trips through parseUrlState", () => {
  const empty = serializeUrlState({
    mode: DEFAULT_URL_DEFAULTS.mode,
    density: DEFAULT_URL_DEFAULTS.density,
    timelineScale: DEFAULT_URL_DEFAULTS.timelineScale,
    filter: DEFAULT_FILTER,
    selectedRecordId: null,
    inspectorTab: DEFAULT_URL_DEFAULTS.inspectorTab,
  });
  assert.deepEqual(empty, { search: "", hash: "" });

  const fullState = {
    mode: "calls",
    density: "compact",
    timelineScale: "time",
    filter: {
      query: "apply_patch auth",
      lanes: ["system", "tools"],
      statuses: ["failed", "running"],
      kinds: ["tool_call", "compaction"],
      toolName: "apply_patch",
      errorsOnly: true,
    },
    selectedRecordId: "tool-abc123",
    inspectorTab: "result",
  };

  const serialized = serializeUrlState(fullState);
  assert.match(serialized.search, /mode=calls/);
  assert.match(serialized.search, /lane=tools%2Csystem/);
  assert.match(serialized.search, /errors=1/);
  assert.equal(serialized.hash, "#record=tool-abc123&tab=result");

  const parsed = parseUrlState(serialized.search, serialized.hash);
  assert.equal(parsed.mode, "calls");
  assert.equal(parsed.density, "compact");
  assert.equal(parsed.timelineScale, "time");
  assert.deepEqual(parsed.filter, {
    query: "apply_patch auth",
    lanes: ["tools", "system"],
    statuses: ["running", "failed"],
    kinds: ["tool_call", "compaction"],
    toolName: "apply_patch",
    errorsOnly: true,
  });
  assert.equal(parsed.selectedRecordId, "tool-abc123");
  assert.equal(parsed.inspectorTab, "result");
});

test("parseUrlState safely ignores invalid enum values and supports bare record hash", () => {
  const parsed = parseUrlState(
    "?mode=bogus&lane=tools,invalid&status=nope&tool=../escape&errors=0",
    "#record-42",
  );
  assert.equal(parsed.mode, undefined);
  assert.deepEqual(parsed.filter, { lanes: ["tools"] });
  assert.equal(parsed.selectedRecordId, "record-42");
  assert.equal(parsed.inspectorTab, undefined);
});

test("buildRecordPermalink strips prior query/hash and targets requested record and tab", () => {
  const permalink = buildRecordPermalink(
    "http://127.0.0.1:1225/app/sessions/sess-1/trajectory?old=1#old",
    {
      mode: "sequence",
      density: "comfortable",
      timelineScale: "sequence",
      filter: { ...DEFAULT_FILTER, errorsOnly: true },
      selectedRecordId: "other",
      inspectorTab: "summary",
    },
    "rec-99",
    "timing",
  );

  assert.equal(
    permalink,
    "http://127.0.0.1:1225/app/sessions/sess-1/trajectory?mode=sequence&errors=1#record=rec-99&tab=timing",
  );
});
