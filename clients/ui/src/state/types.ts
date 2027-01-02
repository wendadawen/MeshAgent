// 界面数据模型：由 Hub 事件折叠出的对话条目，以及只存在本 Link 的界面状态。

import type { NotifyTarget } from "../bridge/interface";
import type { AgentModelSelection } from "./modelPrefs";
import type {
  ApprovalDecision,
  ContextSample,
  DecisionActor,
  ErrorPayload,
  ImageAttachment,
  PermissionMode,
  ProviderKind,
  QuestionItem,
  QuestionOption,
  Session,
  SessionStatus,
  TurnUsage,
} from "../protocol";

export type {
  AutoCompactSpec,
  BgTaskInfo,
  ClaudeCacheTtl,
  ClaudeCacheTtlConfig,
  ExternalMcpServer,
  FileContent,
  FileEntry,
  FileSearchMatch,
  GitBranchDiff,
  GitBranchInfo,
  GitCommitDetail,
  GitCommitInfo,
  GitDiffCommitRef,
  GitDiffScope,
  GitDiffSource,
  GitFileChange,
  GitStatusFile,
  HubStorageCleanupResult,
  HubStorageStats,
  LinkInfo,
  ImageAttachment,
  ModelInfo,
  ModelPref,
  ModelPrefs,
  PermissionMode,
  ProviderInfo,
  ProviderKind,
  ProviderQuota,
  QueuedMessage,
  QuotaBucket,
  RemoteBrowserSnapshot,
  RemoteBrowserTab,
  Session,
  SessionProcessEntry,
  SessionProcessInfo,
  SessionSearchHit,
  SessionStatus,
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
  decision: ApprovalDecision | null;
  by: DecisionActor;
  resolvedAt: number | null;
  cancelled: boolean;
}

export interface QuestionPart {
  kind: "question";
  id: string;
  ts: number;
  items: QuestionItem[];
  deferred: boolean;
  answer: string | null;
  by: DecisionActor;
  awaitingParent?: boolean;
  answerPending?: boolean;
  resolvedAt: number | null;
  cancelled: boolean;
}

export type Part =
  | { kind: "steer"; id: string; text: string; images: ImageAttachment[]; ts: number }
  | { kind: "think"; id: string; text: string; ts: number }
  | { kind: "text"; id: string; text: string }
  | ToolPart
  | ApprovalPart
  | QuestionPart;

type TurnState = "live" | "done" | "stopped" | "error";

export interface StreamSample {
  ts: number;
  tokens: number;
}

/** 回合首输出锚点与流式块计数（支持跨页合并，缺数据时留空）。 */
export interface TurnTimingData {
  firstOutputAt: number | null;
  firstEstTokens: number;
  preBlocked: boolean;
  streamChunks: number;
}

/** 会话上下文用量变化采样点（直接复用协议定义，前后端零重复）。 */
export type ContextPoint = ContextSample;

export type OrphanDecision =
  | {
      kind: "approval";
      decision: ApprovalDecision;
      by: DecisionActor;
      resolvedAt: number;
    }
  | { kind: "question"; answer: string; by: DecisionActor; resolvedAt: number }
  | { kind: "delivery"; pending: boolean };

/** 跨页切分在废稿与流式回滚事件之间时暂存的未抵消字符数，向上翻页缝合时从较早页尾部扣减。 */
interface PendingRollback {
  text: number;
  think: number;
}

export interface TurnEntry {
  endSeq?: number;
  turnId?: string;
  /** 只有收到 turn_started 才有明确起点，不能把前一页的快照并入新轮次。 */
  hasStart?: boolean;
  /** 本轮产生新提交时的起止 Git 提交哈希（供变更卡精准回看提交 Diff）。 */
  gitBaseSha?: string;
  gitHeadSha?: string;
  kind: "turn";
  key: string;
  ts: number;
  parts: Part[];
  state: TurnState;
  error: ErrorPayload | null;
  /** 上游临时故障后 Hub 自动继续的时间；空表示本轮没在等待。 */
  resumeAt?: number | null;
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
  /** 跨页保留原始回滚顺序，不能按通道重排。 */
  rollbackSteps?: Array<{ kind: "text" | "think"; chars: number }>;
  /** 本轮内最后实测水位与压缩边界，区分缺测和零。 */
  measuredContext?: number;
  compactBoundary?: boolean;
  /** 跨页切分导致的未抵消流式草稿回滚字符数，等待向上翻页从较早页尾部抵消。 */
  pendingRollback?: PendingRollback;
}

export interface SwitchNoteMeta {
  provider: ProviderKind;
  model: string;
}

export type Entry =
  | { kind: "user"; key: string; ts: number; text: string; images: ImageAttachment[] }
  | TurnEntry
  | {
      kind: "note";
      key: string;
      ts: number;
      text: string;
      compactTo?: number;
      switched?: SwitchNoteMeta;
    }
  | { kind: "error"; key: string; ts: number; error: ErrorPayload };

export interface Timeline {
  /** 决策可能在原回合关闭后才抵达，不能寄存在另一回合。 */
  orphanDecisions?: Record<string, OrphanDecision>;
  contextSeq?: number;
  headContext?: number;
  headCompactBoundary?: boolean;
  entries: Entry[];
  /** 正在进行的回合在 entries 中的下标。 */
  open: number | null;
  /** 当前时间线已加载的最早事件序号（作为向前翻页游标）。 */
  firstSeq: number | null;
  lastSeq: number;
  /** 是否已向 Hub 拉取过初始历史。 */
  loaded: boolean;
  /** 来自离线快照，正文和图片可能被截短，只用于等待期间显示。 */
  fromCache?: true;
  /** 服务端是否还有更早的历史事件可向前加载。 */
  hasMore: boolean;
  /** 是否正在向前翻页加载更早消息。 */
  loadingMore: boolean;
  /** 最近一次向前翻页加载是否失败（阻止不足一屏自动补页死循环，重连或手动重试时清零）。 */
  loadEarlierFailed: boolean;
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
  /** 开头这段文字与前几张图来自一次未确认是否送达的发送；Hub 带回同一个键时从草稿里去掉。 */
  unsent?: { key: string; chars: number; images: number };
}

/** 每台 Hub 只有一份新建会话草稿，文字与图片存在 `drafts[key]`。 */
export interface NewChatDraft {
  key: typeof NEW_CHAT_KEY;
  /** 本次新建的身份，也是创建会话的幂等键；建成后换新。 */
  id: string;
  dir: string | null;
  noDir: boolean;
  selected?: AgentModelSelection;
  /** 按 provider 维度缓存本草稿页选过的模型与参数，切回原 provider 不丢失。 */
  selectedByProvider?: Partial<Record<ProviderKind, AgentModelSelection>>;
  permission?: PermissionMode;
}

export const NEW_CHAT_KEY = "new-chat";

/** 回合变更连续审阅清单中的单个文件条目。 */
export interface ReviewFileItem {
  path: string;
  added: number;
  removed: number;
  diff?: string;
}

/** 手机上从一个会话去另一个会话时离开的位置，返回时回到这里。 */
export interface ReturnPoint {
  sessionId: string;
  view: "chat" | "panel";
}

/** 跨页跳转进工作区「文件」或「Git」前记录的原始位置，用于返回键精准回到上一页。 */
export type WorkspaceReturnTarget =
  { kind: "chat"; prevTab: PanelTab } | { kind: "tab"; tab: PanelTab };

/** 跨组件请求在工作区「文件」标签页直接打开指定文件（可直达 Diff 审阅与本轮连续翻阅）或定位指定目录。 */
export interface FileOpenRequest {
  sessionId: string;
  path: string;
  kind?: "file" | "dir" | "search";
  line?: number;
  endLine?: number;
  initialDiff?: boolean;
  fallbackDiff?: string;
  gitBaseSha?: string;
  gitHeadSha?: string;
  reviewFiles?: ReviewFileItem[];
  reviewIndex?: number;
  returnTo?: WorkspaceReturnTarget;
  tick: number;
}

/** 跨组件请求在工作区「Git」标签页打开指定提交详情并可选聚焦单个文件。 */
export interface GitCommitRequest {
  sessionId: string;
  sha: string;
  filePath?: string;
  returnTo?: WorkspaceReturnTarget;
  tick: number;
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
  /** 通知点击定位目标（可选，兼容普通通知）。 */
  target?: NotifyTarget;
}

/** 供对话视图一次性消费的通知定位请求（定位完成或用户主动改选后即清空）。 */
export interface ActiveNotificationTarget extends NotifyTarget {
  id: number;
  sessionId: string;
}

export interface Toast {
  id: number;
  text: string;
  icon: ToastIcon;
  tone: ToastTone;
  /** 原始说明（错误提示可展开查看），没有时为空。 */
  detail: string;
  action?: { label: string; onClick: () => void };
  /** 下载进度：不自动消失，也不被新提示替换。 */
  pinned: boolean;
}

export type PanelTab = "files" | "git" | "tasks" | "collab" | "web";

export interface PanelState {
  open: boolean;
  tab: PanelTab;
}

export type PendingItem =
  | {
      kind: "approval";
      sessionId: string;
      ts: number;
      id: string;
      tool: string;
      command: string;
      reason: string | null;
    }
  | {
      kind: "question";
      sessionId: string;
      ts: number;
      id: string;
      items: QuestionItem[];
      deferred: boolean;
      prompt: string;
      options: QuestionOption[];
    };

export type NarrowView = "list" | "chat" | "panel";

/** 会话是否在等用户：待审批、待回答，或空闲但仍挂着异步提问。 */
export function needsUser(s: Pick<Session, "status" | "archived" | "pending_summary">): boolean {
  return !s.archived && (s.status === "waiting_approval" || Boolean(s.pending_summary));
}

/** 会话或子协作是否正处于活跃生成/等待审批态。 */
export function isStatusBusy(status: SessionStatus | undefined): boolean {
  return status === "running" || status === "waiting_approval";
}
