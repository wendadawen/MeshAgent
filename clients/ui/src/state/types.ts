// 界面聚合模型：交错式时间线片段、本地草稿、未读与状态层对外类型。

import type {
  ApprovalDecision,
  DecisionActor,
  DeviceInfo,
  DeviceLevel,
  ImageAttachment,
  ModelInfo,
  ProviderInfo,
  ProviderKind,
  QuestionOption,
  QueuedMessage,
  Session,
  SessionStatus,
  SlashCommand,
  TurnUsage,
} from "../protocol";
import type { HostConnectionState, LocalDaemonStatus } from "../bridge/interface";

export type {
  ApprovalDecision,
  DecisionActor,
  DeviceInfo,
  DeviceLevel,
  ImageAttachment,
  ModelInfo,
  ProviderInfo,
  ProviderKind,
  QuestionOption,
  QueuedMessage,
  Session,
  SessionStatus,
  SlashCommand,
  TurnUsage,
};

export type ThemeMode = "light" | "dark";
export type ThemePref = "system" | "light" | "dark";

export interface ToolSegment {
  kind: "tool";
  callId: string;
  name: string;
  inputSummary: string;
  outputSummary: string | null;
  ok: boolean | null;
}

export type AssistantSegment =
  | { kind: "thinking"; id: string; text: string }
  | { kind: "text"; id: string; text: string }
  | ToolSegment;

export type TimelineEntry =
  | { kind: "user"; key: string; seq: number; ts: number; text: string; images: ImageAttachment[] }
  | { kind: "model_changed"; key: string; seq: number; ts: number; model: string; effort: string | null; fast: boolean }
  | {
      kind: "assistant";
      key: string;
      seq: number;
      ts: number;
      turnId: string;
      segments: AssistantSegment[];
      error: string | null;
      interrupted: boolean;
      live: boolean;
      durationMs: number;
      waitMs: number;
      model: string | null;
      usage: TurnUsage | null;
      finishedAt: number | null;
      retryText: string | null;
      retryImages: ImageAttachment[];
    }
  | {
      kind: "approval";
      key: string;
      seq: number;
      ts: number;
      approvalId: string;
      toolName: string;
      summary: string;
      detail: string | null;
      decision: ApprovalDecision | null;
      resolvedBy: DecisionActor;
    }
  | {
      kind: "question";
      key: string;
      seq: number;
      ts: number;
      questionId: string;
      prompt: string;
      options: QuestionOption[];
      answer: string | null;
      resolvedBy: DecisionActor;
    }
  | { kind: "error"; key: string; seq: number; ts: number; text: string };

export interface NewSessionInput {
  provider: ProviderKind;
  model: string;
  effort: string | null;
  fast: boolean;
  cwd: string | null;
  permission: "auto" | "ask";
  title: string | null;
}

export interface SessionDraft {
  text: string;
  images: ImageAttachment[];
}

export interface LastUsedPreset {
  provider: ProviderKind;
  model: string;
  effort: string | null;
  fast: boolean;
  permission: "auto" | "ask";
}

export interface MeshController {
  theme: ThemeMode;
  themePref: ThemePref;
  setThemePref: (pref: ThemePref) => void;
  fontScale: number;
  setFontScale: (scale: number) => void;
  sendKey: "enter" | "mod";
  setSendKey: (key: "enter" | "mod") => void;
  daemon: LocalDaemonStatus;
  daemonBusy: boolean;
  toggleDaemon: () => Promise<void>;
  connection: HostConnectionState;
  capabilities: { canManageLocalDaemon: boolean };
  sessions: Session[];
  archivedSessions: Session[];
  unreadIds: Set<string>;
  pinnedIds: Set<string>;
  togglePin: (sessionId: string) => void;
  query: string;
  setQuery: (query: string) => void;
  activeId: string | null;
  active: Session | null;
  selectSession: (sessionId: string) => void;
  timeline: TimelineEntry[];
  queue: QueuedMessage[];
  providers: ProviderInfo[];
  devices: DeviceInfo[];
  slash: SlashCommand[];
  notice: string | null;
  dismissNotice: () => void;
  notify: (message: string | null) => void;
  getDraft: (sessionId: string) => SessionDraft;
  setDraft: (sessionId: string, draft: SessionDraft) => void;
  lastPreset: LastUsedPreset;
  createSession: (input: NewSessionInput) => Promise<void>;
  listDirs: (
    path: string | null,
  ) => Promise<{ current: string; parent: string | null; entries: { name: string; path: string; is_dir: boolean }[] }>;
  send: (text: string, images: ImageAttachment[], steer: boolean) => Promise<void>;
  cancelQueued: (queueId: string) => Promise<void>;
  interrupt: () => Promise<void>;
  decide: (approvalId: string, decision: ApprovalDecision) => Promise<void>;
  answerQuestion: (questionId: string, answer: string) => Promise<void>;
  setModel: (model: string, effort: string | null, fast: boolean) => Promise<void>;
  setPermission: (permission: "auto" | "ask") => Promise<void>;
  rename: (title: string) => Promise<void>;
  archive: (archived: boolean, sessionId?: string) => Promise<void>;
  compact: () => Promise<void>;
  clear: () => Promise<void>;
  showHelp: () => void;
  refreshDevices: () => Promise<void>;
  createPairingCode: (level: DeviceLevel) => Promise<{ code: string; expiresAt: number }>;
  revokeDevice: (deviceId: string) => Promise<void>;
}

export function messageOf(err: unknown): string {
  if (err instanceof Error && err.message) return err.message;
  if (typeof err === "string" && err) return err;
  return "操作失败";
}
