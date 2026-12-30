import type {
  WebAgentNode,
  WebAgentStatus,
  WebAgentTree,
} from "../trajectory-contract.js";
import { parseQueryTerms } from "./filter-model.js";

/** Canonical identifier representing the root session agent in graphs and maps. */
export const ROOT_AGENT_KEY = "root";

export interface FlatAgentEntry {
  readonly node: WebAgentNode;
  readonly depth: number;
  readonly parentId: string | null;
  readonly ancestorIds: readonly string[];
  readonly hasChildren: boolean;
}

export interface AgentBreadcrumbItem {
  readonly agentId: string | null;
  readonly label: string;
  readonly role: string | null;
  readonly status: WebAgentStatus | null;
}

export interface AgentTreeAggregateStats {
  readonly totalAgents: number;
  readonly activeAgents: number;
  readonly failedAgents: number;
  readonly totalToolCalls: number;
  readonly totalFailedToolCalls: number;
  readonly totalTokens: bigint;
  readonly cachedInputTokens: bigint;
}

/** Returns the preferred human-readable label for a subagent node. */
export function agentDisplayLabel(node: WebAgentNode): string {
  const displayName = node.display_name?.trim() ?? "";
  return displayName.length > 0 ? displayName : node.agent_id;
}

/** Flattens a hierarchical agent tree in deterministic DFS pre-order. */
export function flattenAgentTree(tree: WebAgentTree | null): readonly FlatAgentEntry[] {
  if (tree === null || tree.agents.length === 0) {
    return [];
  }
  const entries: FlatAgentEntry[] = [];
  const visited = new Set<string>();

  const walk = (nodes: readonly WebAgentNode[], ancestors: readonly string[]): void => {
    for (const node of nodes) {
      if (visited.has(node.agent_id)) {
        continue;
      }
      visited.add(node.agent_id);
      const immediateParent = ancestors.length > 0
        ? (ancestors[ancestors.length - 1] ?? null)
        : null;
      const depth = node.depth > 0 ? node.depth : ancestors.length + 1;
      entries.push({
        node,
        depth,
        parentId: node.parent_agent_id ?? immediateParent,
        ancestorIds: ancestors,
        hasChildren: node.children.length > 0,
      });
      if (node.children.length > 0) {
        walk(node.children, [...ancestors, node.agent_id]);
      }
    }
  };

  walk(tree.agents, []);
  return entries;
}

/** Indexes all agent nodes in the tree by `agent_id` in DFS order. */
export function indexAgentTree(tree: WebAgentTree | null): ReadonlyMap<string, WebAgentNode> {
  const map = new Map<string, WebAgentNode>();
  for (const entry of flattenAgentTree(tree)) {
    map.set(entry.node.agent_id, entry.node);
  }
  return map;
}

/** Finds a single agent node by `agent_id`, or `null` if absent. */
export function findAgentNode(tree: WebAgentTree | null, agentId: string): WebAgentNode | null {
  if (tree === null || agentId.length === 0) {
    return null;
  }
  const visited = new Set<string>();
  const search = (nodes: readonly WebAgentNode[]): WebAgentNode | null => {
    for (const node of nodes) {
      if (visited.has(node.agent_id)) {
        continue;
      }
      visited.add(node.agent_id);
      if (node.agent_id === agentId) {
        return node;
      }
      if (node.children.length > 0) {
        const found = search(node.children);
        if (found !== null) {
          return found;
        }
      }
    }
    return null;
  };
  return search(tree.agents);
}

/**
 * Builds the Root-to-active-agent navigation breadcrumb, resolving ancestors via
 * tree structure, `parent_agent_id` pointers, or dotted hierarchical IDs (`agent-1.1.2`).
 */
export function buildAgentBreadcrumb(
  tree: WebAgentTree | null,
  activeAgentId: string | null,
): readonly AgentBreadcrumbItem[] {
  const rootItem: AgentBreadcrumbItem = {
    agentId: null,
    label: "Root",
    role: null,
    status: null,
  };
  const trimmed = activeAgentId?.trim() ?? "";
  if (trimmed.length === 0 || trimmed === ROOT_AGENT_KEY) {
    return [rootItem];
  }

  const flat = flattenAgentTree(tree);
  const entryById = new Map<string, FlatAgentEntry>();
  for (const entry of flat) {
    entryById.set(entry.node.agent_id, entry);
  }

  const lineageIds = resolveLineageIds(trimmed, entryById);
  const items: AgentBreadcrumbItem[] = [rootItem];
  for (const id of lineageIds) {
    const entry = entryById.get(id);
    if (entry !== undefined) {
      items.push({
        agentId: entry.node.agent_id,
        label: agentDisplayLabel(entry.node),
        role: entry.node.role,
        status: entry.node.status,
      });
    } else {
      items.push({
        agentId: id,
        label: id,
        role: null,
        status: null,
      });
    }
  }
  return items;
}

/**
 * Filters the agent tree by search query, returning the set of visible `agent_id`s
 * (matching nodes plus all of their ancestors so tree paths remain navigable).
 */
export function filterAgentTree(
  tree: WebAgentTree | null,
  query: string,
): ReadonlySet<string> {
  const flat = flattenAgentTree(tree);
  if (flat.length === 0) {
    return new Set<string>();
  }
  const terms = parseQueryTerms(query);
  if (terms.length === 0) {
    return new Set<string>(flat.map((entry) => entry.node.agent_id));
  }

  const visible = new Set<string>();
  for (const entry of flat) {
    const corpus = buildAgentSearchCorpus(entry.node);
    if (!terms.every((term) => corpus.includes(term))) {
      continue;
    }
    visible.add(entry.node.agent_id);
    for (const ancestorId of entry.ancestorIds) {
      visible.add(ancestorId);
    }
  }
  return visible;
}

/** Aggregates counts and token usage across all agents in the tree. */
export function computeTreeAggregateStats(tree: WebAgentTree | null): AgentTreeAggregateStats {
  if (tree === null) {
    return {
      totalAgents: 0,
      activeAgents: 0,
      failedAgents: 0,
      totalToolCalls: 0,
      totalFailedToolCalls: 0,
      totalTokens: 0n,
      cachedInputTokens: 0n,
    };
  }
  const flat = flattenAgentTree(tree);
  let activeAgents = 0;
  let failedAgents = 0;
  let totalToolCalls = 0;
  let totalFailedToolCalls = 0;
  let totalTokens = 0n;
  let cachedInputTokens = 0n;

  for (const { node } of flat) {
    if (node.status === "queued" || node.status === "running") {
      activeAgents += 1;
    } else if (node.status === "failed") {
      failedAgents += 1;
    }
    totalToolCalls += node.tool_calls;
    totalFailedToolCalls += node.failed_tool_calls;
    if (node.usage !== null) {
      totalTokens += node.usage.total_tokens;
      if (node.usage.cached_input_tokens !== null) {
        cachedInputTokens += node.usage.cached_input_tokens;
      }
    }
  }

  return {
    totalAgents: flat.length > 0 ? flat.length : tree.total_agents,
    activeAgents: flat.length > 0 ? activeAgents : tree.active_agents,
    failedAgents,
    totalToolCalls,
    totalFailedToolCalls,
    totalTokens,
    cachedInputTokens,
  };
}

/** Formats a token count cleanly with compact SI suffixes (`5.1k`, `1.2M`, `3B`). */
export function formatTokenCount(tokens: bigint | number): string {
  const value = toNonNegativeBigInt(tokens);
  if (value < 1_000n) {
    return value.toString();
  }
  const units: readonly { readonly threshold: bigint; readonly suffix: string }[] = [
    { threshold: 1_000n, suffix: "k" },
    { threshold: 1_000_000n, suffix: "M" },
    { threshold: 1_000_000_000n, suffix: "B" },
    { threshold: 1_000_000_000_000n, suffix: "T" },
  ];

  for (let index = 0; index < units.length; index += 1) {
    const unit = units[index];
    if (unit === undefined) {
      break;
    }
    const nextUnit = units[index + 1];
    const scaledTenths = (value * 10n + unit.threshold / 2n) / unit.threshold;
    if (nextUnit !== undefined && scaledTenths >= 10_000n) {
      continue;
    }
    const whole = scaledTenths / 10n;
    const tenths = scaledTenths % 10n;
    return tenths === 0n
      ? `${whole.toString()}${unit.suffix}`
      : `${whole.toString()}.${tenths.toString()}${unit.suffix}`;
  }
  return value.toString();
}

function resolveLineageIds(
  targetId: string,
  entryById: ReadonlyMap<string, FlatAgentEntry>,
): readonly string[] {
  const targetEntry = entryById.get(targetId);
  if (targetEntry !== undefined) {
    if (targetEntry.ancestorIds.length > 0) {
      return [...targetEntry.ancestorIds, targetId];
    }
    if (targetEntry.parentId !== null) {
      const chain: string[] = [targetId];
      const seen = new Set<string>([targetId]);
      let currentParent: string | null = targetEntry.parentId;
      while (currentParent !== null && !seen.has(currentParent)) {
        seen.add(currentParent);
        chain.push(currentParent);
        const parentEntry = entryById.get(currentParent);
        if (parentEntry !== undefined) {
          if (parentEntry.ancestorIds.length > 0) {
            for (let idx = parentEntry.ancestorIds.length - 1; idx >= 0; idx -= 1) {
              const ancestor = parentEntry.ancestorIds[idx];
              if (ancestor !== undefined && !seen.has(ancestor)) {
                seen.add(ancestor);
                chain.push(ancestor);
              }
            }
            break;
          }
          currentParent = parentEntry.parentId;
        } else {
          const dotted = dottedPrefixes(currentParent);
          for (let idx = dotted.length - 2; idx >= 0; idx -= 1) {
            const prefix = dotted[idx];
            if (prefix !== undefined && !seen.has(prefix)) {
              seen.add(prefix);
              chain.push(prefix);
            }
          }
          break;
        }
      }
      chain.reverse();
      return chain;
    }
    return [targetId];
  }

  return dottedPrefixes(targetId);
}

function dottedPrefixes(agentId: string): readonly string[] {
  const parts = agentId.split(".").filter((part) => part.length > 0);
  if (parts.length <= 1) {
    return [agentId];
  }
  const prefixes: string[] = [];
  let acc = "";
  for (const part of parts) {
    acc = acc.length === 0 ? part : `${acc}.${part}`;
    prefixes.push(acc);
  }
  return prefixes;
}

function buildAgentSearchCorpus(node: WebAgentNode): string {
  const parts: string[] = [node.agent_id, node.status, node.summary];
  if (node.parent_agent_id !== null) {
    parts.push(node.parent_agent_id);
  }
  if (node.display_name !== null) {
    parts.push(node.display_name);
  }
  if (node.role !== null) {
    parts.push(node.role);
  }
  if (node.model !== null) {
    parts.push(node.model);
  }
  if (node.diagnostic !== null) {
    parts.push(node.diagnostic.code, node.diagnostic.message);
  }
  for (const path of node.changed_paths) {
    parts.push(path);
  }
  return parts.join(" ").toLocaleLowerCase();
}

function toNonNegativeBigInt(value: bigint | number): bigint {
  if (typeof value === "bigint") {
    return value <= 0n ? 0n : value;
  }
  if (!Number.isFinite(value) || value <= 0) {
    return 0n;
  }
  return BigInt(Math.round(value));
}
