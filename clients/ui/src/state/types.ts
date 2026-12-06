// 界面数据模型：由 Hub 事件折叠出的对话条目，以及只存在本 Link 的界面状态。

import type {
  ApprovalDecision,
  DecisionActor,
  ErrorPayload,
  ImageAttachment,
  QuestionOption,
  TurnUsage,
} from "../protocol";

export type {
  ApprovalDecision,
  DecisionActor,
  LinkInfo,
  LinkLevel,
  ImageAttachment,
  ModelInfo,
  PermissionMode,
  ProviderInfo,
  ProviderKind,
  QuestionOption,
  QueuedMessage,
  Session,
  SessionStatus,
  TurnUsage,
} from "../protocol";

/** 斜杠命令（全部由界面自己执行，不经过 Hub）。 */
export interface SlashCommand {
  name: string;
  description: string;
}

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
  prompt: string;
  options: QuestionOption[];
  answer: string | null;
  by: DecisionActor;
  resolvedAt: number | null;
  cancelled: boolean;
}

export type Part =
  | { kind: "think"; id: string; text: string }
  | { kind: "text"; id: string; text: string }
  | ToolPart
  | ApprovalPart
  | QuestionPart;

export type TurnState = "live" | "done" | "stopped" | "error";

export interface TurnEntry {
  kind: "turn";
  key: string;
  ts: number;
  parts: Part[];
  state: TurnState;
  error: ErrorPayload | null;
  finishedAt: number | null;
  durationMs: number;
  waitMs: number;
  model: string | null;
  usage: TurnUsage | null;
  retry: { text: string; images: ImageAttachment[] } | null;
  /** 压缩上下文的回合（没有对应的用户消息），记录开始时的上下文用量。 */
  compactFrom: number | null;
}

export type Entry =
  | { kind: "user"; key: string; ts: number; text: string; images: ImageAttachment[] }
  | TurnEntry
  | { kind: "model"; key: string; ts: number; model: string; effort: string | null; fast: boolean }
  | { kind: "note"; key: string; ts: number; text: string }
  | { kind: "error"; key: string; ts: number; error: ErrorPayload };

export interface Timeline {
  entries: Entry[];
  /** 正在进行的回合在 entries 中的下标。 */
  open: number | null;
  lastSeq: number;
  lastUser: { text: string; images: ImageAttachment[] } | null;
  userPending: boolean;
  context: number | null;
}

export interface Draft {
  text: string;
  images: ImageAttachment[];
}

export type ToastIcon = "check" | "copy" | "alert" | "monitor";

/** 值得提醒用户的会话动静；由连接层弹系统通知与应用内提示。 */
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
  /** 原始说明（错误提示可展开查看），没有时为空。 */
  detail: string;
}

export type PanelTab = "files" | "git" | "bg" | string;

export interface PanelTabItem {
  id: string;
  type: "term" | "web";
  title: string;
}

export interface PanelState {
  open: boolean;
  tab: PanelTab;
  tabs: PanelTabItem[];
}

export type PendingItem =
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
