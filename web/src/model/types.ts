import type {
  Capabilities,
  SessionSummary,
  ToolSpec,
  TrajectoryLane,
  TrajectoryRecord,
  TrajectoryRecordKind,
  TrajectoryRecordStatus,
  TrajectorySnapshot,
  WebAgentNode,
  WebAgentStatus,
  WebAgentTree,
  WebAgentUsage,
  WebToolOutput,
  WireInteger,
} from "../trajectory-contract.js";
import type { BatchMeta, MessageGroup } from "../trajectory-message-model.js";
import type { EnhancedTimeline, TimelineScaleMode } from "../trajectory-timeline.js";

export type {
  Capabilities,
  SessionSummary,
  TimelineScaleMode,
  WebAgentNode,
  WebAgentStatus,
  WebAgentTree,
  WebAgentUsage,
  WebToolOutput,
};

export type ConnectionState = "connecting" | "live" | "resyncing" | "closed" | "error";
export type ViewMode = "sequence" | "turns" | "calls";
export type DensityMode = "compact" | "comfortable";
export type ThemeMode = "system" | "light" | "dark";
export type InspectorTab = "summary" | "payload" | "result" | "schema" | "timing";
export type ModalKind = "prompt" | "tools" | "shortcuts";
export type RecordRenderMode = "rendered" | "raw";
export type JsonViewMode = "tree" | "raw";
export type AppRoute = "session" | "directory";
export type WorkspaceTab = "trajectory" | "comms";
export type AgentCommKind =
  | "spawn"
  | "message"
  | "wait_result"
  | "notification"
  | "cancel"
  | "handoff";
export type CommsViewMode = "split" | "diagram" | "feed";

export const VIEW_MODES: readonly ViewMode[] = ["turns", "sequence", "calls"] as const;
export const DENSITY_MODES: readonly DensityMode[] = ["compact", "comfortable"] as const;
export const THEME_MODES: readonly ThemeMode[] = ["system", "light", "dark"] as const;
export const TIMELINE_SCALE_MODES: readonly TimelineScaleMode[] = ["sequence", "time"] as const;
export const INSPECTOR_TABS: readonly InspectorTab[] = [
  "summary",
  "payload",
  "result",
  "schema",
  "timing",
] as const;
export const WORKSPACE_TABS: readonly WorkspaceTab[] = ["trajectory", "comms"] as const;
export const AGENT_COMM_KINDS: readonly AgentCommKind[] = [
  "spawn",
  "message",
  "wait_result",
  "notification",
  "cancel",
  "handoff",
] as const;
export const COMMS_VIEW_MODES: readonly CommsViewMode[] = ["split", "diagram", "feed"] as const;

export interface AgentCommEdge {
  readonly id: string;
  readonly kind: AgentCommKind;
  readonly fromAgentId: string;
  readonly toAgentId: string;
  readonly ownerAgentId: string | null;
  readonly sourceRecordId: string;
  readonly sequence: WireInteger;
  readonly orderIndex: number;
  readonly title: string;
  readonly preview: string;
  readonly body: string;
  readonly status: string | null;
  readonly delivery: string | null;
  readonly role: string | null;
  readonly model: string | null;
  readonly changedPaths: readonly string[];
  readonly error: { readonly code: string; readonly message: string } | null;
  readonly rawJson: string | null;
}

export interface AgentCommsFilter {
  readonly agentId: string | null;
  readonly kinds: ReadonlySet<AgentCommKind>;
  readonly query: string;
}

export interface ParsedSubagentNotification {
  readonly agentId: string;
  readonly name: string | null;
  readonly role: string | null;
  readonly status: string;
  readonly model: string | null;
  readonly changedPaths: readonly string[];
  readonly failedToolCalls: number | null;
  readonly activeChildren: number | null;
  readonly error: string | null;
  readonly conclusion: string | null;
  readonly structuredOutput: string | null;
  readonly continueNote: string | null;
  readonly rawBlock: string;
}

export interface FilterState {
  readonly query: string;
  readonly lanes: readonly TrajectoryLane[];
  readonly statuses: readonly TrajectoryRecordStatus[];
  readonly kinds: readonly TrajectoryRecordKind[];
  readonly toolName: string | null;
  readonly errorsOnly: boolean;
}

export type ToolOutputFetchState =
  | { readonly status: "loading" }
  | { readonly status: "loaded"; readonly output: WebToolOutput }
  | { readonly status: "error"; readonly message: string };

export interface SessionStats {
  readonly totalRecords: number;
  readonly visibleRecords: number;
  readonly turnCount: number;
  readonly toolCallCount: number;
  readonly toolSucceededCount: number;
  readonly toolFailedCount: number;
  readonly toolRunningCount: number;
  readonly failedCount: number;
  readonly cancelledCount: number;
  readonly errorCount: number;
  readonly runningCount: number;
  readonly pendingCount: number;
  readonly compactionCount: number;
  readonly promptBlockCount: number;
  readonly toolSpecCount: number;
  readonly timedRecordCount: number;
  readonly startedAtMs: WireInteger | null;
  readonly finishedAtMs: WireInteger | null;
  readonly totalDurationMs: WireInteger | null;
}

export interface DerivedTrajectory {
  readonly revision: WireInteger;
  readonly sortedRecords: readonly TrajectoryRecord[];
  readonly recordById: ReadonlyMap<string, TrajectoryRecord>;
  readonly toolSpecByName: ReadonlyMap<string, ToolSpec>;
  readonly availableToolNames: readonly string[];
  readonly turnNumbers: ReadonlyMap<string, number>;
  readonly allGroups: readonly MessageGroup[];
  readonly visibleGroups: readonly MessageGroup[];
  readonly modeRecords: readonly TrajectoryRecord[];
  readonly visibleRecords: readonly TrajectoryRecord[];
  readonly visibleRecordIds: ReadonlySet<string>;
  readonly batchMap: ReadonlyMap<string, BatchMeta>;
  readonly childrenMap: ReadonlyMap<string, readonly string[]>;
  readonly errorRecordIds: readonly string[];
  readonly visibleErrorRecordIds: readonly string[];
  readonly stats: SessionStats;
  readonly timeline: EnhancedTimeline;
}

export interface ViewState {
  readonly route: AppRoute;
  readonly sessionId: string | null;
  readonly snapshot: TrajectorySnapshot | null;
  readonly sessions: readonly SessionSummary[];
  readonly sessionsError?: string | null;
  readonly sessionsLoading?: boolean;
  readonly capabilities: Capabilities | null;
  readonly selectedRecordId: string | null;
  readonly connection: ConnectionState;
  readonly errorMessage: string | null;
  readonly mode: ViewMode;
  readonly density: DensityMode;
  readonly theme: ThemeMode;
  readonly timelineScale: TimelineScaleMode;
  readonly timelineCollapsed: boolean;
  readonly inspectorTab: InspectorTab;
  readonly filter: FilterState;
  readonly followLive: boolean;
  readonly unreadCount: number;
  readonly collapsedTurns: ReadonlySet<string>;
  readonly inspectorWide: boolean;
  readonly inspectorSplitPercent: number;
  readonly inspectorDrawerOpen: boolean;
  readonly activeModal: ModalKind | null;
  readonly promptQuery: string;
  readonly toolCatalogQuery: string;
  readonly renderModeByRecord: ReadonlyMap<string, RecordRenderMode>;
  readonly jsonModeByRecord: ReadonlyMap<string, JsonViewMode>;
  readonly toolOutputs: ReadonlyMap<string, ToolOutputFetchState>;
  readonly visibleLimit: number;
  readonly toastMessage: string | null;
  readonly activeAgentId?: string | null;
  readonly agentTree?: WebAgentTree | null;
  readonly agentTreeLoading?: boolean;
  readonly agentTreeError?: string | null;
  readonly agentSidebarCollapsed?: boolean;
  readonly agentDrawerOpen?: boolean;
  readonly agentTreeQuery?: string;
  readonly collapsedAgentIds?: ReadonlySet<string>;
  readonly workspaceTab?: WorkspaceTab;
  readonly commsSnapshots?: ReadonlyMap<string, TrajectorySnapshot>;
  readonly commsLoading?: boolean;
  readonly commsFilter?: AgentCommsFilter;
  readonly selectedCommEdgeId?: string | null;
  readonly commsViewMode?: CommsViewMode;
}

export type ViewAction =
  | { readonly type: "refresh" }
  | { readonly type: "navigate_session"; readonly sessionId: string }
  | { readonly type: "navigate_directory" }
  | {
      readonly type: "select";
      readonly recordId: string;
      readonly focusLedger: boolean;
      readonly openDrawer?: boolean;
    }
  | { readonly type: "select_relative"; readonly delta: number }
  | { readonly type: "select_boundary"; readonly edge: "first" | "last" }
  | { readonly type: "jump_turn"; readonly direction: -1 | 1 }
  | { readonly type: "jump_error"; readonly direction: -1 | 1 }
  | { readonly type: "clear_selection" }
  | { readonly type: "set_mode"; readonly mode: ViewMode }
  | { readonly type: "set_density"; readonly density: DensityMode }
  | { readonly type: "set_theme"; readonly theme: ThemeMode }
  | { readonly type: "cycle_theme" }
  | { readonly type: "set_timeline_scale"; readonly scale: TimelineScaleMode }
  | { readonly type: "toggle_timeline" }
  | { readonly type: "set_tab"; readonly tab: InspectorTab }
  | { readonly type: "set_query"; readonly query: string }
  | { readonly type: "toggle_lane"; readonly lane: TrajectoryLane }
  | { readonly type: "toggle_status"; readonly status: TrajectoryRecordStatus }
  | { readonly type: "toggle_kind"; readonly kind: TrajectoryRecordKind }
  | { readonly type: "set_tool_filter"; readonly toolName: string | null }
  | { readonly type: "toggle_errors_only" }
  | { readonly type: "reset_filters" }
  | { readonly type: "toggle_turn_collapsed"; readonly turnKey: string }
  | { readonly type: "set_all_turns_collapsed"; readonly collapsed: boolean }
  | { readonly type: "set_follow_live"; readonly follow: boolean }
  | { readonly type: "toggle_follow_live" }
  | { readonly type: "jump_latest" }
  | { readonly type: "toggle_inspector_wide" }
  | { readonly type: "set_inspector_split"; readonly percent: number }
  | { readonly type: "set_inspector_drawer"; readonly open: boolean }
  | { readonly type: "open_modal"; readonly modal: ModalKind }
  | { readonly type: "close_modal" }
  | { readonly type: "set_prompt_query"; readonly query: string }
  | { readonly type: "set_tool_catalog_query"; readonly query: string }
  | { readonly type: "set_record_render_mode"; readonly recordId: string; readonly mode: RecordRenderMode }
  | { readonly type: "set_record_json_mode"; readonly recordId: string; readonly mode: JsonViewMode }
  | { readonly type: "load_tool_output"; readonly toolCallId: string }
  | { readonly type: "copy_text"; readonly text: string; readonly label: string }
  | { readonly type: "copy_permalink"; readonly recordId: string }
  | { readonly type: "export_json" }
  | { readonly type: "export_markdown" }
  | { readonly type: "load_more_records" }
  | { readonly type: "focus_search" }
  | { readonly type: "dismiss_toast" }
  | { readonly type: "navigate_agent"; readonly agentId: string | null; readonly selectRecordId?: string | null }
  | { readonly type: "refresh_agent_tree" }
  | { readonly type: "toggle_agent_sidebar" }
  | { readonly type: "set_agent_sidebar_collapsed"; readonly collapsed: boolean }
  | { readonly type: "set_agent_drawer"; readonly open: boolean }
  | { readonly type: "set_agent_tree_query"; readonly query: string }
  | { readonly type: "toggle_agent_node_collapsed"; readonly agentId: string }
  | { readonly type: "set_workspace_tab"; readonly tab: WorkspaceTab }
  | { readonly type: "set_comms_view_mode"; readonly mode: CommsViewMode }
  | { readonly type: "set_comms_agent_filter"; readonly agentId: string | null }
  | { readonly type: "toggle_comms_kind"; readonly kind: AgentCommKind }
  | { readonly type: "set_comms_query"; readonly query: string }
  | { readonly type: "reset_comms_filter" }
  | { readonly type: "select_comm_edge"; readonly edgeId: string | null }
  | { readonly type: "jump_to_comm_source"; readonly edgeId: string }
  | { readonly type: "jump_to_comm_agent"; readonly agentId: string | null };
