import assert from "node:assert/strict";
import test from "node:test";
import {
  ROOT_AGENT_KEY,
  buildAgentBreadcrumb,
  computeTreeAggregateStats,
  filterAgentTree,
  findAgentNode,
  flattenAgentTree,
  formatTokenCount,
  indexAgentTree,
} from "../dist/model/agent-tree-model.js";

function makeNode(overrides = {}) {
  return {
    agent_id: "agent-1",
    parent_agent_id: null,
    depth: 1,
    display_name: null,
    role: "coder",
    model: "gpt-5.4-mini",
    status: "completed",
    summary: "Finished task",
    turns_used: 3,
    tool_calls: 4,
    failed_tool_calls: 0,
    elapsed_ms: 1500n,
    active_children: 0,
    changed_paths: [],
    usage: {
      input_tokens: 1000n,
      cached_input_tokens: 400n,
      output_tokens: 200n,
      reasoning_output_tokens: 50n,
      total_tokens: 1200n,
    },
    diagnostic: null,
    children: [],
    ...overrides,
  };
}

function makeSampleTree() {
  const leaf = makeNode({
    agent_id: "agent-1.1.2",
    parent_agent_id: "agent-1.1",
    depth: 3,
    display_name: "auth-verifier",
    role: "review",
    model: "claude-sonnet-4",
    status: "failed",
    summary: "Retry test failed on timeout",
    tool_calls: 5,
    failed_tool_calls: 2,
    changed_paths: ["crates/merry-runtime/src/auth.rs"],
    usage: {
      input_tokens: 3000n,
      cached_input_tokens: 1200n,
      output_tokens: 900n,
      reasoning_output_tokens: null,
      total_tokens: 3900n,
    },
    diagnostic: { code: "subagent_error", message: "auth timeout exceeded" },
  });

  const child = makeNode({
    agent_id: "agent-1.1",
    parent_agent_id: "agent-1",
    depth: 2,
    display_name: "backend-coder",
    role: "coder",
    status: "running",
    summary: "Implementing API route",
    tool_calls: 7,
    failed_tool_calls: 1,
    active_children: 0,
    changed_paths: ["crates/merry-web/src/routes.rs"],
    usage: {
      input_tokens: 4000n,
      cached_input_tokens: null,
      output_tokens: 1000n,
      reasoning_output_tokens: null,
      total_tokens: 5000n,
    },
    children: [leaf],
  });

  const rootChild1 = makeNode({
    agent_id: "agent-1",
    parent_agent_id: null,
    depth: 1,
    display_name: "coordinator-sub",
    role: "explore",
    status: "completed",
    summary: "Mapped codebase",
    tool_calls: 2,
    failed_tool_calls: 0,
    active_children: 1,
    children: [child],
  });

  const rootChild2 = makeNode({
    agent_id: "agent-2",
    parent_agent_id: null,
    depth: 1,
    display_name: "css-designer",
    role: "coder",
    status: "queued",
    summary: "Waiting for slot",
    tool_calls: 0,
    failed_tool_calls: 0,
    usage: null,
    changed_paths: ["web/src/styles/06-agents.css"],
  });

  return {
    session_id: "sess-tree",
    total_agents: 4,
    active_agents: 2,
    agents: [rootChild1, rootChild2],
  };
}

test("flattenAgentTree, indexAgentTree, and findAgentNode preserve DFS order and lineage", () => {
  assert.equal(ROOT_AGENT_KEY, "root");
  assert.deepEqual(flattenAgentTree(null), []);
  assert.equal(findAgentNode(null, "agent-1"), null);

  const tree = makeSampleTree();
  const flat = flattenAgentTree(tree);
  assert.deepEqual(
    flat.map((entry) => ({
      id: entry.node.agent_id,
      depth: entry.depth,
      parentId: entry.parentId,
      ancestors: entry.ancestorIds,
      hasChildren: entry.hasChildren,
    })),
    [
      { id: "agent-1", depth: 1, parentId: null, ancestors: [], hasChildren: true },
      { id: "agent-1.1", depth: 2, parentId: "agent-1", ancestors: ["agent-1"], hasChildren: true },
      {
        id: "agent-1.1.2",
        depth: 3,
        parentId: "agent-1.1",
        ancestors: ["agent-1", "agent-1.1"],
        hasChildren: false,
      },
      { id: "agent-2", depth: 1, parentId: null, ancestors: [], hasChildren: false },
    ],
  );

  const index = indexAgentTree(tree);
  assert.equal(index.size, 4);
  assert.equal(index.get("agent-1.1.2")?.display_name, "auth-verifier");
  assert.equal(findAgentNode(tree, "agent-1.1.2")?.role, "review");
  assert.equal(findAgentNode(tree, "agent-999"), null);
});

test("buildAgentBreadcrumb resolves nested tree nodes and dotted fallback ancestors", () => {
  const tree = makeSampleTree();

  assert.deepEqual(buildAgentBreadcrumb(tree, null), [
    { agentId: null, label: "Root", role: null, status: null },
  ]);
  assert.deepEqual(buildAgentBreadcrumb(tree, ROOT_AGENT_KEY), [
    { agentId: null, label: "Root", role: null, status: null },
  ]);

  assert.deepEqual(buildAgentBreadcrumb(tree, "agent-1.1.2"), [
    { agentId: null, label: "Root", role: null, status: null },
    { agentId: "agent-1", label: "coordinator-sub", role: "explore", status: "completed" },
    { agentId: "agent-1.1", label: "backend-coder", role: "coder", status: "running" },
    { agentId: "agent-1.1.2", label: "auth-verifier", role: "review", status: "failed" },
  ]);

  // Dotted fallback when tree is not loaded yet (e.g., direct deep link)
  assert.deepEqual(buildAgentBreadcrumb(null, "agent-1.1.2"), [
    { agentId: null, label: "Root", role: null, status: null },
    { agentId: "agent-1", label: "agent-1", role: null, status: null },
    { agentId: "agent-1.1", label: "agent-1.1", role: null, status: null },
    { agentId: "agent-1.1.2", label: "agent-1.1.2", role: null, status: null },
  ]);

  // Hybrid resolution: ancestors exist in tree, new leaf not in tree yet
  assert.deepEqual(buildAgentBreadcrumb(tree, "agent-1.1.3"), [
    { agentId: null, label: "Root", role: null, status: null },
    { agentId: "agent-1", label: "coordinator-sub", role: "explore", status: "completed" },
    { agentId: "agent-1.1", label: "backend-coder", role: "coder", status: "running" },
    { agentId: "agent-1.1.3", label: "agent-1.1.3", role: null, status: null },
  ]);
});

test("filterAgentTree retains matching nodes and all ancestors while pruning unrelated branches", () => {
  const tree = makeSampleTree();

  assert.deepEqual([...filterAgentTree(tree, "")], ["agent-1", "agent-1.1", "agent-1.1.2", "agent-2"]);

  // Match deep leaf via changed_paths + diagnostic phrase
  const authMatch = filterAgentTree(tree, 'auth.rs "timeout exceeded"');
  assert.deepEqual([...authMatch].sort(), ["agent-1", "agent-1.1", "agent-1.1.2"]);

  // Match sibling branch only
  const cssMatch = filterAgentTree(tree, "06-agents.css");
  assert.deepEqual([...cssMatch], ["agent-2"]);

  // No match returns empty set
  assert.equal(filterAgentTree(tree, "nonexistent-symbol").size, 0);
  assert.equal(filterAgentTree(null, "agent").size, 0);
});

test("computeTreeAggregateStats sums multi-level tool counts, statuses, and BigInt tokens", () => {
  assert.deepEqual(computeTreeAggregateStats(null), {
    totalAgents: 0,
    activeAgents: 0,
    failedAgents: 0,
    totalToolCalls: 0,
    totalFailedToolCalls: 0,
    totalTokens: 0n,
    cachedInputTokens: 0n,
  });

  const stats = computeTreeAggregateStats(makeSampleTree());
  assert.deepEqual(stats, {
    totalAgents: 4,
    activeAgents: 2, // agent-1.1 (running) + agent-2 (queued)
    failedAgents: 1, // agent-1.1.2 (failed)
    totalToolCalls: 14, // 2 + 7 + 5 + 0
    totalFailedToolCalls: 3, // 0 + 1 + 2 + 0
    totalTokens: 10_100n, // 1200 + 5000 + 3900 + 0
    cachedInputTokens: 1_600n, // 400 + 0 + 1200 + 0
  });
});

test("formatTokenCount formats numbers and bigints compactly with clean rounding rollover", () => {
  assert.equal(formatTokenCount(0), "0");
  assert.equal(formatTokenCount(-42), "0");
  assert.equal(formatTokenCount(Number.NaN), "0");
  assert.equal(formatTokenCount(999), "999");
  assert.equal(formatTokenCount(1_000), "1k");
  assert.equal(formatTokenCount(5_100), "5.1k");
  assert.equal(formatTokenCount(5_150), "5.2k");
  assert.equal(formatTokenCount(999_949), "999.9k");
  assert.equal(formatTokenCount(999_950), "1M");
  assert.equal(formatTokenCount(1_200_000n), "1.2M");
  assert.equal(formatTokenCount(2_500_000_000n), "2.5B");
});
