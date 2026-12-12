// 界面数据模型：由 Hub 事件折叠出的对话条目，以及只存在本 Link 的界面状态。

import type {
  ApprovalDecision,
  CdpTargetInfo,
  ContextSample,
  DecisionActor,
  ErrorPayload,
  ImageAttachment,
  NativeAgentProgress,
  ProviderKind,
  QuestionItem,
  QuestionOption,
  TurnUsage,
} from "../protocol";

export type {
  ApprovalDecision,
  ApprovalRequest,
  AutoCompactSpec,
  BgTaskInfo,
  BgTaskKind,
  BgTaskStatus,
  CdpTargetInfo,
  ContextResetKind,
  ContextSample,
  DecisionActor,
  ExternalMcpServer,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  GitFileChange,
  GitStatusFile,
  LinkInfo,
  LinkLevel,
  ImageAttachment,
  ModelInfo,
  PermissionMode,
  ProviderInfo,
  ProviderKind,
  ProviderQuota,
  QuestionItem,
  QuestionOption,
  QueuedMessage,
  QuotaBucket,
  QuotaSource,
  RosterRow,
  Session,
  SessionProcessEntry,
  SessionProcessInfo,
  SessionRoster,
  SessionStats,
  SessionStatus,
  TurnUsage,
  WebBrowserInfo,
  WebCdpInputEvent,
  WebCdpNavAction,
  WebDownloadInfo,
} from "../protocol";

export interface ToolPart {
  kind: "tool";
  id: string;
  name: string;
  input: string;
  output: string | null;
  ok: boolean | null;
  startedAt: number;
  durationMs: number | null;
}

export interface ApprovalPart {
  kind: "approval";
  id: string;
  ts: number;
  tool: string;
  command: string;
  reason: string | null;
  history?: boolean;
  historySourceId?: string;
  decision: ApprovalDecision | null;
  by: DecisionActor;
  awaitingParent?: boolean;
  resolvedAt: number | null;
  cancelled: boolean;
}

export interface QuestionPart {
  kind: "question";
  id: string;
  ts: number;
  prompt: string;
  options: QuestionOption[];
  items: QuestionItem[];
  deferred: boolean;
  answer: string | null;
  by: DecisionActor;
  awaitingParent?: boolean;
  resolvedAt: number | null;
  cancelled: boolean;
}

export type Part =
  | { kind: "steer"; id: string; text: string; images: ImageAttachment[]; ts: number }
  | { kind: "think"; id: string; text: string }
  | { kind: "text"; id: string; text: string }
  | ToolPart
  | ApprovalPart
  | QuestionPart;

export type TurnState = "live" | "done" | "stopped" | "error";

export interface StreamSample {
  ts: number;
  tokens: number;
}

export type FirstOutputKind = "think" | "text";

/** 单个回合折叠事件流时记录的原始时间锚点与流式统计（支持跨页无损缝合）。 */
export interface TurnTimingData {
  /** 首个有效流式输出（思考或可见正文）的事件时间戳。 */
  firstOutputAt: number | null;
  /** 首个有效流式输出类型（区分首思考与首正文）。 */
  firstOutputKind: FirstOutputKind | null;
  /** 首个有效正文输出（text_delta）的事件时间戳。 */
  firstTextAt: number | null;
  /** 最近一次有效流式输出的事件时间戳。 */
  lastOutputAt: number | null;
  /** 首个有效流式输出块的估算 token 数（用于跨页接缝合并）。 */
  firstOutputEstTokens: number;
  /** 首个有效流式输出前是否已出现工具、审批、提问或插话。 */
  interruptedBeforeFirstOutput: boolean;
  /** 最近一次有效流式输出后是否出现工具、审批、提问或插话。 */
  interruptedAfterLastOutput: boolean;
  /** 有效流式输出块计数（忽略空白与控制前缀）。 */
  streamChunks: number;
  /** 全部有效流式输出块的估算 token 总和（含首块）。 */
  totalEstTokens: number;
}

/** 会话上下文用量变化采样点（直接复用协议定义，前后端零重复）。 */
export type ContextPoint = ContextSample;

export type OrphanDecision =
  | {
      kind: "approval";
      decision: ApprovalDecision;
      historySourceId?: string;
      by: DecisionActor;
      resolvedAt: number;
    }
  | { kind: "question"; answer: string; by: DecisionActor; resolvedAt: number }
  | { kind: "escalated" };

export interface TurnEntry {
  turnId?: string;
  /** 只有收到 turn_started 才有明确起点，不能把前一页的快照并入新轮次。 */
  hasStart?: boolean;
  kind: "turn";
  key: string;
  ts: number;
  parts: Part[];
  /** 本轮最后一次完整快照，不作为正文或执行步骤。未上报和明确的空快照须区分。 */
  nativeAgents?: NativeAgentProgress[];
  state: TurnState;
  error: ErrorPayload | null;
  finishedAt: number | null;
  durationMs: number;
  waitMs: number;
  provider: ProviderKind | null;
  model: string | null;
  usage: TurnUsage | null;
  retry: { text: string; images: ImageAttachment[] } | null;
  /** 压缩上下文的回合（没有对应的用户消息），记录开始时的上下文用量。 */
  compactFrom: number | null;
  /** 累计活跃吐字耗时（毫秒，剔除工具执行与等待人工空窗）。 */
  genMs: number;
  /** 累计流式估算输出 token 数（按中英文混合规则统计思考与正文增量）。 */
  genEstTokens: number;
  /** 最近一次收到流式吐字增量块的时间戳（用于累计活跃吐字耗时）。 */
  lastStreamAt: number | null;
  /** 最近 2.5 秒的滑动窗口吐字样本（用于实时 `~tok/s` 速度显示）。 */
  streamSamples: StreamSample[];
  /** 回合性能观测锚点（可选，兼容历史构造的测试对象）。 */
  timing?: TurnTimingData;
  /** 跨页切分在请求与裁决之间时暂存的孤立审批/提问终态，等待向上翻页缝合。 */
  orphanDecisions?: Record<string, OrphanDecision>;
}

export interface SwitchNoteMeta {
  provider: ProviderKind;
  model: string;
  handoffPath: string | null;
  hasContext: boolean;
  resumed: boolean;
}

export type Entry =
  | { kind: "user"; key: string; ts: number; text: string; images: ImageAttachment[] }
  | TurnEntry
  | { kind: "note"; key: string; ts: number; text: string; switched?: SwitchNoteMeta }
  | { kind: "error"; key: string; ts: number; error: ErrorPayload };

export interface Timeline {
  entries: Entry[];
  /** 正在进行的回合在 entries 中的下标。 */
  open: number | null;
  /** 当前时间线已加载的最早事件序号（作为向前翻页游标）。 */
  firstSeq: number | null;
  lastSeq: number;
  /** 「新消息」提示游标，原生子代理快照只推进去重游标 lastSeq。 */
  lastChatSeq: number;
  /** 是否已向 Hub 拉取过初始历史。 */
  loaded: boolean;
  /** 本时间线是否已触达清屏边界（触达后不再向前翻页）。 */
  cleared: boolean;
  /** 服务端是否还有更早的历史事件可向前加载。 */
  hasMore: boolean;
  /** 是否正在向前翻页加载更早消息。 */
  loadingMore: boolean;
  lastUser: { text: string; images: ImageAttachment[] } | null;
  userPending: boolean;
  context: number | null;
  /** 本会话上下文长度变化序列（由 Hub 权威下发并叠加实时增量）。 */
  contextHistory: ContextPoint[];
  contextPeak: number;
  contextCompactions: number;
  /** 会话已完成回合总数（来自 Hub 全量统计 + 实时增量，不受分页视口影响）。 */
  turnCount: number;
  /** 会话累计 token 用量（来自 Hub 全量统计 + 实时增量）。 */
  totalUsage: TurnUsage;
  /** 会话是否包含任何真实 token 统计。 */
  hasUsage: boolean;
  /** 已并入统计与曲线基线的最新事件序号（防重算、防漏算）。 */
  statsSeq: number;
  /** 当前统计与曲线是否已由 Hub 权威全量基线初始化（向上翻页时不再重复叠加）。 */
  statsAuthoritative: boolean;
}

export interface Draft {
  text: string;
  images: ImageAttachment[];
}

export type ToastIcon = "check" | "copy" | "alert" | "monitor";
export type ToastTone = "info" | "error";

/** 值得提醒用户的会话动静；由连接层按偏好经系统通知与提示音分发。 */
export interface Alert {
  title: string;
  kind: "done" | "failed" | "approval" | "question";
  error: ErrorPayload | null;
  /** 用户此刻没在看这个会话。 */
  away: boolean;
}

export interface Toast {
  id: number;
  text: string;
  icon: ToastIcon;
  tone: ToastTone;
  /** 原始说明（错误提示可展开查看），没有时为空。 */
  detail: string;
  action?: { label: string; onClick: () => void };
}

export type PanelTab = string;

export interface PanelTabItem {
  id: string;
  title: string;
  /** 绑定到 Hub 宿主机 Chrome 的真实页面目标（与工作区顶栏网页标签一一对应）。 */
  cdpTarget?: CdpTargetInfo;
  /** 该网页标签所在的 Chrome CDP 调试端口。 */
  cdpPort?: number;
}

export interface PanelState {
  open: boolean;
  tab: PanelTab;
  tabs: PanelTabItem[];
}

export type PendingItem =
  | { kind: "history"; sessionId: string; ts: number; id: string }
  | {
      kind: "approval";
      sessionId: string;
      ts: number;
      id: string;
      command: string;
      reason: string | null;
    }
  | {
      kind: "question";
      sessionId: string;
      ts: number;
      id: string;
      prompt: string;
      options: QuestionOption[];
    };

export type NarrowView = "list" | "chat" | "panel";
