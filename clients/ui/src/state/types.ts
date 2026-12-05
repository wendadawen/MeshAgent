// 界面聚合模型：时间线条目与状态层对外类型。

import type {
  ApprovalDecision,
  ProviderInfo,
  ProviderKind,
  QueuedMessage,
  Session,
  SessionStatus,
  SlashCommand,
} from "../protocol";
import type { HostConnectionState, LocalDaemonStatus } from "../bridge/interface";

export type { ProviderInfo, ProviderKind, QueuedMessage, Session, SessionStatus, SlashCommand };

export type ThemeMode = "light" | "dark";

export interface ToolStep {
  callId: string;
  name: string;
  inputSummary: string;
  outputSummary: string | null;
  ok: boolean | null;
}

export type TimelineEntry =
  | { kind: "user"; key: string; seq: number; ts: number; text: string }
  | {
      kind: "assistant";
      key: string;
      seq: number;
      ts: number;
      turnId: string;
      thinking: string;
      body: string;
      tools: ToolStep[];
      error: string | null;
      live: boolean;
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
    }
  | { kind: "error"; key: string; seq: number; ts: number; text: string };

export interface NewSessionInput {
  provider: ProviderKind;
  model: string;
  cwd: string;
  permission: "auto" | "ask";
  title: string | null;
}

export interface MeshController {
  theme: ThemeMode;
  toggleTheme: () => void;
  daemon: LocalDaemonStatus;
  daemonBusy: boolean;
  toggleDaemon: () => Promise<void>;
  connection: HostConnectionState;
  capabilities: { canManageLocalDaemon: boolean };
  sessions: Session[];
  showArchived: boolean;
  setShowArchived: (archived: boolean) => void;
  query: string;
  setQuery: (query: string) => void;
  activeId: string | null;
  active: Session | null;
  selectSession: (sessionId: string) => void;
  timeline: TimelineEntry[];
  queue: QueuedMessage[];
  providers: ProviderInfo[];
  slash: SlashCommand[];
  notice: string | null;
  dismissNotice: () => void;
  createSession: (input: NewSessionInput) => Promise<void>;
  importTerminal: (provider: ProviderKind, externalId: string, cwd: string, title: string) => Promise<void>;
  listDirs: (path: string | null) => Promise<{ current: string; parent: string | null; entries: { name: string; path: string; is_dir: boolean }[] }>;
  listTerminal: (provider: ProviderKind) => Promise<{ external_id: string; provider: ProviderKind; cwd: string; title: string }[]>;
  send: (text: string, steer: boolean) => Promise<void>;
  cancelQueued: (queueId: string) => Promise<void>;
  interrupt: () => Promise<void>;
  decide: (approvalId: string, decision: ApprovalDecision) => Promise<void>;
  setModel: (model: string) => Promise<void>;
  setPermission: (permission: "auto" | "ask") => Promise<void>;
  rename: (title: string) => Promise<void>;
  archive: (archived: boolean) => Promise<void>;
  compact: () => Promise<void>;
  copyResume: () => Promise<void>;
}

export function messageOf(err: unknown): string {
  if (err instanceof Error && err.message) return err.message;
  if (typeof err === "string" && err) return err;
  return "操作失败";
}
