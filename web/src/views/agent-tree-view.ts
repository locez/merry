import type { AgentCommsGraph } from "../model/agent-comms-model.js";
import {
  ROOT_AGENT_KEY,
  agentDisplayLabel,
  buildAgentBreadcrumb,
  computeTreeAggregateStats,
  filterAgentTree,
  findAgentNode,
  formatTokenCount,
} from "../model/agent-tree-model.js";
import type { ViewState, WebAgentNode, WebAgentTree } from "../model/types.js";
import {
  escapeHtml,
  formatDurationMs,
  highlightPlainText,
} from "../trajectory-format.js";

/** Renders the sidebar header title, close/collapse trigger, and aggregate stats pills. */
export function renderAgentSidebarMetaHtml(
  tree: WebAgentTree | null,
  state: ViewState,
): string {
  const stats = computeTreeAggregateStats(tree);
  const pills: string[] = [`<span>${stats.totalAgents} ${stats.totalAgents === 1 ? "agent" : "agents"}</span>`];
  if (stats.activeAgents > 0) {
    pills.push(`<span class="is-active">${stats.activeAgents} active</span>`);
  }
  if (stats.failedAgents > 0) {
    pills.push(`<span class="is-error">${stats.failedAgents} failed</span>`);
  }
  if (stats.totalTokens > 0n) {
    pills.push(`<span>${escapeHtml(formatTokenCount(stats.totalTokens))} tok</span>`);
  }

  return `
    <div class="agent-sidebar-title">
      <h2>Agents (${stats.totalAgents})</h2>
      <div class="topbar-actions">
        ${state.agentTreeLoading ? `<span class="muted">Syncing…</span>` : ""}
        <button
          class="icon-btn"
          type="button"
          data-action="toggle-agent-sidebar"
          title="Collapse agent sidebar"
          aria-label="Collapse agent sidebar"
        >&times;</button>
      </div>
    </div>
    <div class="agent-sidebar-stats">${pills.join("")}</div>
    ${state.agentTreeError !== null && state.agentTreeError !== undefined
      ? `<p class="error-copy">${escapeHtml(state.agentTreeError)}</p>`
      : ""}`;
}

/** Renders the recursive tree list (Root session + nested descendant subagents). */
export function renderAgentTreeListHtml(
  state: ViewState,
  tree: WebAgentTree | null,
  commsGraph: AgentCommsGraph | null,
): string {
  if (tree === null || tree.total_agents === 0) {
    return "";
  }
  const query = state.agentTreeQuery ?? "";
  const hasQuery = query.trim().length > 0;
  const visibleIds = filterAgentTree(tree, query);
  const collapsedIds = state.collapsedAgentIds ?? new Set<string>();
  const activeAgentId = state.activeAgentId ?? null;
  const rootClosed = state.commsSnapshots?.get(ROOT_AGENT_KEY)?.closed
    ?? (activeAgentId === null ? (state.snapshot?.closed ?? false) : tree.active_agents === 0);
  const rootCommsCount = commsGraph?.participants.find((p) => p.id === ROOT_AGENT_KEY);
  const rootTotalComms = (rootCommsCount?.sentCount ?? 0) + (rootCommsCount?.receivedCount ?? 0);

  const rootRow = `
    <div
      class="agent-tree-row is-root ${activeAgentId === null ? "is-active" : ""}"
      role="treeitem"
      tabindex="0"
      aria-selected="${activeAgentId === null}"
      data-action="navigate-agent"
      data-agent-id=""
    >
      <span class="agent-tree-toggle is-leaf" aria-hidden="true">&#9662;</span>
      <span class="agent-status-dot ${rootClosed ? "is-completed" : "is-running"}" aria-hidden="true"></span>
      <span class="agent-tree-content">
        <span class="agent-tree-headline">
          <span class="agent-tree-name">Root Session</span>
          <span class="agent-role-badge">root</span>
        </span>
        <span class="agent-tree-meta">
          <span>${tree.agents.length} direct ${tree.agents.length === 1 ? "child" : "children"}</span>
          ${rootTotalComms > 0 ? `<span>${rootTotalComms} comms</span>` : ""}
        </span>
      </span>
    </div>`;

  const commsByAgent = new Map<string, number>();
  if (commsGraph !== null) {
    for (const participant of commsGraph.participants) {
      if (participant.agentId !== null) {
        commsByAgent.set(participant.agentId, participant.sentCount + participant.receivedCount);
      }
    }
  }

  const branchHtml = tree.agents
    .filter((node) => !hasQuery || visibleIds.has(node.agent_id))
    .map((node) =>
      renderAgentTreeNode(node, activeAgentId, collapsedIds, visibleIds, hasQuery, query, commsByAgent),
    )
    .join("");

  if (hasQuery && branchHtml.length === 0) {
    return `
      ${rootRow}
      <div class="empty-state">
        <strong>No matching agents</strong>
        <p>No subagents matched &ldquo;${escapeHtml(query)}&rdquo;.</p>
      </div>`;
  }

  return `${rootRow}${branchHtml}`;
}

/**
 * Renders the complete collapsible `.agent-sidebar` when the session has subagents.
 * Returns an empty string when `tree` is null or has zero subagents so single-agent
 * sessions stay completely uncluttered.
 */
export function renderAgentSidebarHtml(
  state: ViewState,
  tree: WebAgentTree | null,
  commsGraph: AgentCommsGraph | null,
): string {
  if (tree === null || tree.total_agents === 0) {
    return "";
  }
  const openClass = state.agentDrawerOpen ? " is-open" : "";
  const query = state.agentTreeQuery ?? "";
  return `
    <aside class="agent-sidebar${openClass}" aria-label="Agent hierarchy">
      <div class="agent-sidebar-header">
        ${renderAgentSidebarMetaHtml(tree, state)}
        <input
          type="search"
          class="agent-tree-search"
          data-action="agent-tree-search"
          value="${escapeHtml(query)}"
          placeholder="Filter agents, roles, paths..."
          aria-label="Filter agents"
        />
      </div>
      <div class="agent-tree-list" role="tree" aria-label="Session agents">
        ${renderAgentTreeListHtml(state, tree, commsGraph)}
      </div>
    </aside>`;
}

/**
 * Renders the slim sticky `.agent-context-bar` containing the sidebar/drawer trigger,
 * hierarchical Root -> Child -> Grandchild breadcrumb, and Trajectory / Agent Comms switch.
 */
export function renderAgentContextBarHtml(
  state: ViewState,
  tree: WebAgentTree | null,
  commsGraph: AgentCommsGraph | null,
): string {
  const activeAgentId = state.activeAgentId ?? null;
  const totalAgents = tree?.total_agents ?? 0;
  if (totalAgents === 0 && activeAgentId === null) {
    return "";
  }

  const workspaceTab = state.workspaceTab ?? "trajectory";
  const crumbs = buildAgentBreadcrumb(tree, activeAgentId);
  const totalComms = commsGraph?.allEdges.length ?? 0;
  const activeAgents = tree?.active_agents ?? 0;
  const sidebarOpen = !(state.agentSidebarCollapsed ?? false) || (state.agentDrawerOpen ?? false);

  const crumbHtml = crumbs.map((crumb, index) => {
    const isLast = index === crumbs.length - 1;
    const sep = index > 0 ? `<span class="breadcrumb-sep" aria-hidden="true">&#8250;</span>` : "";
    const statusDot = crumb.status !== null
      ? `<span class="agent-status-dot is-${escapeHtml(crumb.status)}" aria-hidden="true"></span>`
      : "";
    const roleTag = crumb.role !== null
      ? `<span class="agent-role-badge">${escapeHtml(crumb.role)}</span>`
      : "";
    const idHint = crumb.agentId !== null && crumb.label !== crumb.agentId
      ? ` <span class="muted">(${escapeHtml(crumb.agentId)})</span>`
      : "";

    if (isLast) {
      return `
        ${sep}
        <span class="breadcrumb-current" aria-current="page">
          ${statusDot}
          <span>${escapeHtml(crumb.label)}${idHint}</span>
          ${roleTag}
        </span>`;
    }
    return `
      ${sep}
      <button
        type="button"
        class="breadcrumb-item"
        data-action="navigate-agent"
        data-agent-id="${escapeHtml(crumb.agentId ?? "")}"
      >
        ${statusDot}
        <span>${escapeHtml(crumb.label)}</span>
      </button>`;
  }).join("");

  return `
    <div class="agent-context-bar" role="region" aria-label="Agent navigation and workspace mode">
      ${totalAgents > 0 ? `
        <button
          type="button"
          class="agent-sidebar-trigger ${sidebarOpen ? "is-active" : ""}"
          data-action="toggle-agent-sidebar"
          aria-expanded="${sidebarOpen}"
          title="Toggle agent tree sidebar"
        >
          <span>Agents (${totalAgents})</span>
          ${activeAgents > 0 ? `<span class="agent-status-dot is-running" aria-hidden="true"></span>` : ""}
        </button>` : ""}
      <nav class="agent-breadcrumb" aria-label="Agent hierarchy breadcrumb">
        ${crumbHtml}
      </nav>
      <div class="workspace-mode-switch" role="tablist" aria-label="Workspace mode">
        <button
          type="button"
          role="tab"
          class="${workspaceTab === "trajectory" ? "is-active" : ""}"
          aria-selected="${workspaceTab === "trajectory"}"
          data-action="set-workspace-tab"
          data-workspace-tab="trajectory"
        >Trajectory</button>
        <button
          type="button"
          role="tab"
          class="${workspaceTab === "comms" ? "is-active" : ""}"
          aria-selected="${workspaceTab === "comms"}"
          data-action="set-workspace-tab"
          data-workspace-tab="comms"
        >Agent Comms <span class="comms-count-badge">${totalComms}</span></button>
      </div>
    </div>`;
}

/**
 * Renders the child provenance banner when viewing a subagent trajectory, showing
 * role/model/status/usage/paths, delegated task preview, and `← Back to Parent Spawn`.
 */
export function renderChildOriginBannerHtml(
  activeAgentId: string | null,
  tree: WebAgentTree | null,
  commsGraph: AgentCommsGraph | null,
): string {
  if (activeAgentId === null || activeAgentId.trim().length === 0) {
    return "";
  }

  const node = findAgentNode(tree, activeAgentId);
  const spawnOrigin = commsGraph?.spawnOriginByAgentId.get(activeAgentId) ?? null;
  const displayName = node !== null ? agentDisplayLabel(node) : (spawnOrigin?.name ?? activeAgentId);
  const role = node?.role ?? spawnOrigin?.role ?? null;
  const model = node?.model ?? null;
  const status = node?.status ?? null;
  const isFailed = status === "failed" || node?.diagnostic !== null;

  const backParentId = spawnOrigin !== null
    ? (spawnOrigin.parentAgentId ?? "")
    : (node?.parent_agent_id ?? "");
  const backRecordAttr = spawnOrigin !== null
    ? ` data-record-id="${escapeHtml(spawnOrigin.parentRecordId)}"`
    : "";
  const backLabel = spawnOrigin !== null
    ? "&#8592; Back to Parent Spawn"
    : backParentId.length > 0
      ? `&#8592; Back to ${escapeHtml(backParentId)}`
      : "&#8592; Back to Root";

  const metaPills: string[] = [];
  if (node !== null) {
    metaPills.push(`<span>${node.turns_used} ${node.turns_used === 1 ? "turn" : "turns"}</span>`);
    metaPills.push(`<span>${node.tool_calls} ${node.tool_calls === 1 ? "tool" : "tools"}</span>`);
    if (node.failed_tool_calls > 0) {
      metaPills.push(`<span class="is-error">${node.failed_tool_calls} failed</span>`);
    }
    if (node.usage !== null) {
      const cached = node.usage.cached_input_tokens !== null && node.usage.cached_input_tokens > 0n
        ? ` (${formatTokenCount(node.usage.cached_input_tokens)} cached)`
        : "";
      metaPills.push(`<span>${escapeHtml(formatTokenCount(node.usage.total_tokens))} tok${escapeHtml(cached)}</span>`);
    }
    if (node.elapsed_ms > 0n) {
      metaPills.push(`<span>${escapeHtml(formatDurationMs(node.elapsed_ms))}</span>`);
    }
    if (node.active_children > 0) {
      metaPills.push(`<span>${node.active_children} active ${node.active_children === 1 ? "child" : "children"}</span>`);
    }
  }

  const taskPrompt = spawnOrigin?.taskPrompt ?? (node !== null && node.summary.trim().length > 0 ? node.summary : null);
  const changedPaths = node?.changed_paths ?? [];
  const shownPaths = changedPaths.slice(0, 10);

  return `
    <section class="child-origin-banner ${isFailed ? "is-failed" : ""}" aria-label="Subagent provenance">
      <div class="child-origin-header">
        <div class="child-origin-meta">
          ${status !== null ? `<span class="agent-status-dot is-${escapeHtml(status)}" aria-hidden="true"></span>` : ""}
          <strong>${escapeHtml(displayName)}</strong>
          ${displayName !== activeAgentId ? `<code>${escapeHtml(activeAgentId)}</code>` : ""}
          ${role !== null ? `<span class="agent-role-badge">${escapeHtml(role)}</span>` : ""}
          ${model !== null ? `<span class="agent-model-tag">${escapeHtml(model)}</span>` : ""}
          ${status !== null ? `<span class="status-pill status-${escapeHtml(status)}">${escapeHtml(status)}</span>` : ""}
        </div>
        <button
          type="button"
          class="breadcrumb-back-btn"
          data-action="navigate-agent"
          data-agent-id="${escapeHtml(backParentId)}"${backRecordAttr}
        >${backLabel}</button>
      </div>
      ${metaPills.length > 0 ? `<div class="agent-tree-meta">${metaPills.join("")}</div>` : ""}
      ${node?.diagnostic !== null && node?.diagnostic !== undefined ? `
        <div class="diagnostic-banner" role="alert">
          <code>${escapeHtml(node.diagnostic.code)}</code>
          <p>${escapeHtml(node.diagnostic.message)}</p>
        </div>` : ""}
      ${taskPrompt !== null ? `<div class="child-origin-task">${escapeHtml(taskPrompt)}</div>` : ""}
      ${shownPaths.length > 0 ? `
        <div class="child-origin-paths" aria-label="Changed files">
          ${shownPaths.map((path) => `<code>${escapeHtml(path)}</code>`).join("")}
          ${changedPaths.length > shownPaths.length ? `<span class="muted">+${changedPaths.length - shownPaths.length} more</span>` : ""}
        </div>` : ""}
    </section>`;
}

function renderAgentTreeNode(
  node: WebAgentNode,
  activeAgentId: string | null,
  collapsedIds: ReadonlySet<string>,
  visibleIds: ReadonlySet<string>,
  hasQuery: boolean,
  query: string,
  commsByAgent: ReadonlyMap<string, number>,
): string {
  const visibleChildren = node.children.filter((child) => !hasQuery || visibleIds.has(child.agent_id));
  const hasChildren = node.children.length > 0;
  const isCollapsed = hasChildren && !hasQuery && collapsedIds.has(node.agent_id);
  const isActive = activeAgentId === node.agent_id;
  const isFailed = node.status === "failed" || node.diagnostic !== null;
  const label = agentDisplayLabel(node);
  const commsCount = commsByAgent.get(node.agent_id) ?? 0;

  const metaParts: string[] = [];
  if (node.tool_calls > 0) {
    metaParts.push(`<span>${node.tool_calls} ${node.tool_calls === 1 ? "tool" : "tools"}</span>`);
  }
  if (node.failed_tool_calls > 0) {
    metaParts.push(`<span class="is-error">${node.failed_tool_calls} err</span>`);
  }
  if (node.usage !== null && node.usage.total_tokens > 0n) {
    metaParts.push(`<span>${escapeHtml(formatTokenCount(node.usage.total_tokens))}</span>`);
  }
  if (node.elapsed_ms > 0n) {
    metaParts.push(`<span>${escapeHtml(formatDurationMs(node.elapsed_ms))}</span>`);
  }
  if (commsCount > 0) {
    metaParts.push(`<span>${commsCount} comms</span>`);
  }

  const rowClasses = [
    "agent-tree-row",
    isActive ? "is-active" : "",
    isFailed ? "is-failed" : "",
  ].filter((value) => value.length > 0).join(" ");

  const toggleControl = hasChildren
    ? `<button
        type="button"
        class="agent-tree-toggle ${isCollapsed ? "is-collapsed" : ""}"
        data-action="toggle-agent-node"
        data-agent-id="${escapeHtml(node.agent_id)}"
        aria-expanded="${!isCollapsed}"
        aria-label="${isCollapsed ? "Expand" : "Collapse"} children of ${escapeHtml(label)}"
      >&#9662;</button>`
    : `<span class="agent-tree-toggle is-leaf" aria-hidden="true">&#9662;</span>`;

  const childrenHtml = visibleChildren.length > 0
    ? `
      <div class="agent-tree-children" role="group">
        ${visibleChildren.map((child) =>
          renderAgentTreeNode(child, activeAgentId, collapsedIds, visibleIds, hasQuery, query, commsByAgent),
        ).join("")}
      </div>`
    : "";

  return `
    <div class="agent-tree-node ${isCollapsed ? "is-collapsed" : ""}" role="none">
      <div
        class="${rowClasses}"
        role="treeitem"
        tabindex="0"
        aria-selected="${isActive}"
        data-action="navigate-agent"
        data-agent-id="${escapeHtml(node.agent_id)}"
      >
        ${toggleControl}
        <span class="agent-status-dot is-${escapeHtml(node.status)}" aria-hidden="true"></span>
        <span class="agent-tree-content">
          <span class="agent-tree-headline">
            <span class="agent-tree-name">${highlightPlainText(label, query)}</span>
            ${node.role !== null ? `<span class="agent-role-badge">${highlightPlainText(node.role, query)}</span>` : ""}
            ${node.model !== null ? `<span class="agent-model-tag">${highlightPlainText(node.model, query)}</span>` : ""}
          </span>
          ${node.summary.trim().length > 0 ? `<span class="agent-tree-summary">${highlightPlainText(node.summary, query)}</span>` : ""}
          ${metaParts.length > 0 ? `<span class="agent-tree-meta">${metaParts.join("")}</span>` : ""}
        </span>
      </div>
      ${childrenHtml}
    </div>`;
}
