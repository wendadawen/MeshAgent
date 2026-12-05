// Hub 数据与界面状态的唯一仓库，以及把实时事件批量合并进仓库的入口。

import { create } from "zustand";
import type { HostConnectionState, LocalDaemonStatus } from "../bridge/interface";
import type { EventEnvelope } from "../protocol";
import { applyEvent } from "./timeline";
import type {
  DeviceInfo,
  Draft,
  NarrowView,
  PanelState,
  ProviderInfo,
  QueuedMessage,
  Session,
  SlashCommand,
  Timeline,
  Toast,
  ToastIcon,
} from "./types";

export interface MeshState {
  hostId: string;
  connection: HostConnectionState;
  /** 最近一次连上的 Hub 名称（断线后仍保留，用于横幅与侧栏）。 */
  hubName: string;
  /** Hub 空闲休眠分钟数（0 表示不休眠），连上并拉取设置前为 null。 */
  idleMinutes: number | null;
  daemon: LocalDaemonStatus;
  daemonBusy: boolean;
  providers: ProviderInfo[];
  devices: DeviceInfo[];
  sessions: Session[];
  activeId: string | null;
  mode: "chat" | "settings";
  narrowView: NarrowView;
  unread: Record<string, true>;
  queues: Record<string, QueuedMessage[]>;
  runStartedAt: Record<string, number>;
  /** 只为打开过的会话维护时间线。 */
  timelines: Record<string, Timeline>;
  slash: Record<string, SlashCommand[]>;
  drafts: Record<string, Draft>;
  panels: Record<string, PanelState>;
  dialog: Dialog | null;
  lightbox: string | null;
  /** 每次递增都让输入框获得焦点。 */
  focusTick: number;
  toasts: Toast[];
  lastSeq: number;
}

export type Dialog =
  | { kind: "new"; dir: string | null; noDir: boolean }
  | { kind: "roster"; sessionId: string }
  | { kind: "addHub" };

export const useMesh = create<MeshState>()(() => ({
  hostId: "local",
  connection: { state: "disconnected" },
  hubName: "Hub",
  idleMinutes: null,
  daemon: { supported: false, running: false, wsUrl: null, nodeName: null },
  daemonBusy: false,
  providers: [],
  devices: [],
  sessions: [],
  activeId: null,
  mode: "chat",
  narrowView: "list",
  unread: {},
  queues: {},
  runStartedAt: {},
  timelines: {},
  slash: {},
  drafts: {},
  panels: {},
  dialog: null,
  lightbox: null,
  focusTick: 0,
  toasts: [],
  lastSeq: 0,
}));

const TOAST_MS = 2000;
const TOAST_MAX = 3;
let toastSeq = 0;

export function toast(text: string, icon: ToastIcon = "check") {
  const id = (toastSeq += 1);
  useMesh.setState((s) => ({ toasts: [...s.toasts, { id, text, icon }].slice(-TOAST_MAX) }));
  window.setTimeout(() => useMesh.setState((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })), TOAST_MS);
}

export function sortSessions(list: Session[]): Session[] {
  return [...list].sort((a, b) => b.updated_at - a.updated_at);
}

function upsert(list: Session[], session: Session): Session[] {
  return sortSessions([session, ...list.filter((s) => s.id !== session.id)]);
}

/** 正在加载历史的会话：先缓存期间到达的实时事件，历史到齐后再补上。 */
export const loadingBuffers = new Map<string, EventEnvelope[]>();

export function ingest(batch: EventEnvelope[]) {
  if (batch.length === 0) return;
  const notes: { text: string; icon: ToastIcon }[] = [];
  useMesh.setState((s) => {
    let { sessions, unread, queues, runStartedAt, timelines, lastSeq } = s;
    for (const env of batch) {
      lastSeq = Math.max(lastSeq, env.seq);
      const ev = env.event;
      const sid = env.session_id;
      if (ev.type === "session_updated") sessions = upsert(sessions, ev.session);
      if (!sid) continue;
      loadingBuffers.get(sid)?.push(env);
      const tl = timelines[sid];
      if (tl) timelines = { ...timelines, [sid]: applyEvent(tl, env) };
      const away = sid !== s.activeId || s.mode !== "chat";
      const title = sessions.find((x) => x.id === sid)?.title ?? "会话";
      if (ev.type === "queue_updated") {
        queues = { ...queues, [sid]: ev.queue };
      } else if (ev.type === "context_updated") {
        sessions = sessions.map((x) =>
          x.id === sid ? { ...x, context_used: ev.used, context_limit: ev.limit } : x,
        );
      } else if (ev.type === "turn_started") {
        runStartedAt = { ...runStartedAt, [sid]: env.ts };
      } else if (ev.type === "turn_finished") {
        const { [sid]: _done, ...rest } = runStartedAt;
        runStartedAt = rest;
        if (away && !ev.interrupted) {
          unread = { ...unread, [sid]: true };
          notes.push(ev.ok ? { text: `「${title}」已完成`, icon: "check" } : { text: `「${title}」出错`, icon: "alert" });
        }
      } else if (away && ev.type === "approval_requested") {
        notes.push({ text: `「${title}」等待审批`, icon: "alert" });
      } else if (away && ev.type === "question_requested") {
        notes.push({ text: `「${title}」等待回答`, icon: "alert" });
      }
    }
    return { sessions, unread, queues, runStartedAt, timelines, lastSeq };
  });
  for (const n of notes) toast(n.text, n.icon);
}
