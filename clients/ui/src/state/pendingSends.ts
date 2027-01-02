// 本地待发消息与单会话发送串行队列（零状态层依赖）：
// 点下发送立刻可见，Hub 事件按发送键带回后精确核销。

import { create } from "zustand";
import { useShallow } from "zustand/react/shallow";
import { isSafeKey, nullRecord, ownGet } from "../lib/utils";
import type { EventEnvelope } from "../protocol";
import type { ImageAttachment } from "./types";

/** `send` 进消息流开新一轮；`steer` 插进当前轮；`queue` 进排队栏。 */
export type PendingSendMode = "send" | "steer" | "queue";

export interface PendingSend {
  /** 发送键，与 Hub 事件及排队条目里的 `send_key` 相同。 */
  key: string;
  sessionId: string;
  text: string;
  images: ImageAttachment[];
  ts: number;
  mode: PendingSendMode;
  /** Hub 已受理，只等对应事件到达。 */
  accepted?: boolean;
}

const usePendingSendsStore = create<{ bySession: Record<string, PendingSend[]> }>()(() => ({
  bySession: nullRecord<PendingSend[]>(),
}));

interface SentSteer {
  sessionId: string;
  draft: { text: string; images: ImageAttachment[] };
  turnId?: string;
}

/** 本机发出的插话原文，所在轮次结束前留着：模型没看到就退回输入框。 */
const sentSteers = new Map<string, SentSteer>();

export function rememberSteer(
  key: string,
  sessionId: string,
  text: string,
  images: ImageAttachment[],
) {
  sentSteers.set(key, { sessionId, draft: { text, images } });
}

export const forgetSteer = (key: string) => sentSteers.delete(key);

/** 按事件顺序核对本机插话，返回模型没看到、要退回输入框的原文。 */
export function takeUnseenSteers(events: readonly EventEnvelope[]): SentSteer["draft"][] {
  const unseen: SentSteer["draft"][] = [];
  if (sentSteers.size === 0) return unseen;
  for (const { event } of events) {
    if (event.type === "user_steered") {
      const sent = event.send_key ? sentSteers.get(event.send_key) : undefined;
      if (sent) sent.turnId = event.turn_id;
    } else if (event.type === "turn_finished") {
      for (const [key, sent] of sentSteers) {
        if (sent.turnId !== event.turn_id) continue;
        if (event.unseen_steers?.includes(key)) unseen.push(sent.draft);
        sentSteers.delete(key);
      }
    }
  }
  return unseen;
}

/** 请求在途的发送键，值为 Hub 事件是否已先于回包证实收到。 */
const inFlight = new Map<string, boolean>();
const preDispatchChains = new Map<string, Promise<void>>();

function editSession(sessionId: string, edit: (list: PendingSend[]) => PendingSend[]) {
  usePendingSendsStore.setState((s) => {
    const prev = ownGet(s.bySession, sessionId) ?? [];
    const next = edit(prev);
    if (next === prev) return s;
    const bySession = Object.assign(nullRecord<PendingSend[]>(), s.bySession);
    if (next.length > 0) bySession[sessionId] = next;
    else delete bySession[sessionId];
    return { bySession };
  });
}

const without = (match: (item: PendingSend) => boolean) => (list: PendingSend[]) =>
  list.some(match) ? list.filter((item) => !match(item)) : list;

export function pendingSendsOf(sessionId: string): readonly PendingSend[] {
  return ownGet(usePendingSendsStore.getState().bySession, sessionId) ?? [];
}

const usePendingOf = (sessionId: string, queued: boolean): readonly PendingSend[] =>
  usePendingSendsStore(
    useShallow((s) =>
      (ownGet(s.bySession, sessionId) ?? []).filter((x) => (x.mode === "queue") === queued),
    ),
  );

/** 消息流末尾要立即显示的待发消息（新一轮与插话）。 */
export const usePendingSends = (sessionId: string) => usePendingOf(sessionId, false);

/** 排队栏末尾要立即显示的待发消息，Hub 确认后由真实排队条目接替。 */
export const usePendingQueue = (sessionId: string) => usePendingOf(sessionId, true);

export function addPendingSend(item: PendingSend) {
  if (!isSafeKey(item.sessionId)) return;
  inFlight.set(item.key, false);
  editSession(item.sessionId, (list) =>
    list.some((x) => x.key === item.key) ? list : [...list, item],
  );
}

/** 更新仍在显示的待发消息：图片就绪、请求受理、Hub 改为排队。 */
export function patchPendingSend(
  sessionId: string,
  key: string,
  patch: Partial<Pick<PendingSend, "images" | "accepted" | "mode">>,
) {
  if (patch.accepted) inFlight.delete(key);
  editSession(sessionId, (list) =>
    list.some((x) => x.key === key)
      ? list.map((x) => (x.key === key ? { ...x, ...patch } : x))
      : list,
  );
}

/** 请求失败：撤下待发消息；返回 Hub 是否其实已收到。 */
export function failPendingSend(sessionId: string, key: string): boolean {
  const received = inFlight.get(key) === true;
  inFlight.delete(key);
  if (!received)
    editSession(
      sessionId,
      without((x) => x.key === key),
    );
  return received;
}

/** Hub 事件证实收到该发送键，在途请求随后即使超时也不算失败。 */
export function markSendReceived(key: string) {
  if (inFlight.has(key)) inFlight.set(key, true);
}

/** 对应的真实消息或排队条目已经可见，撤下待发消息。 */
export function dropPendingSends(sessionId: string, keys: ReadonlySet<string>) {
  editSession(
    sessionId,
    without((x) => keys.has(x.key)),
  );
}

/** 清理单个会话的待发消息（供会话删除时调用）。 */
export function clearPendingSendsForSession(sessionId: string) {
  preDispatchChains.delete(sessionId);
  for (const [key, sent] of sentSteers) if (sent.sessionId === sessionId) sentSteers.delete(key);
  editSession(
    sessionId,
    without(() => true),
  );
}

export function clearAllPendingSends() {
  inFlight.clear();
  sentSteers.clear();
  preDispatchChains.clear();
  usePendingSendsStore.setState((s) =>
    Object.keys(s.bySession).length > 0 ? { bySession: nullRecord() } : s,
  );
}

/** 仅串行化“大图让帧 → 发出 RPC”前置派发窗口：不阻塞在途 RPC 连发，同时防止纯文本在让帧期间反超乱序。 */
export function runWithPreDispatchGate<T>(
  sessionId: string,
  prepare: (() => Promise<void>) | null,
  dispatch: () => Promise<T>,
): Promise<T> {
  const prev = preDispatchChains.get(sessionId);
  if (!prev && !prepare) return dispatch();
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  const tail = gate.finally(() => {
    if (preDispatchChains.get(sessionId) === tail) preDispatchChains.delete(sessionId);
  });
  preDispatchChains.set(sessionId, tail);
  return (async () => {
    try {
      if (prev) await prev.catch(() => undefined);
      if (prepare) await prepare();
    } finally {
      release();
    }
    return dispatch();
  })();
}

/** 大图片 IPC 序列化前让出一次完整绘制周期，确保先呈现清空输入舱与乐观气泡再执行重序列化。 */
export const HEAVY_IMAGE_BASE64_CHARS = 64 * 1024;

export function afterNextPaint(): Promise<void> {
  if (typeof window === "undefined" || typeof window.requestAnimationFrame !== "function") {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    let settled = false;
    let rafId: number | null = null;
    let innerTimer: number | null = null;
    const done = () => {
      if (settled) return;
      settled = true;
      window.clearTimeout(fallback);
      if (rafId !== null) window.cancelAnimationFrame(rafId);
      if (innerTimer !== null) window.clearTimeout(innerTimer);
      resolve();
    };
    const fallback = window.setTimeout(done, 64);
    rafId = window.requestAnimationFrame(() => {
      rafId = null;
      innerTimer = window.setTimeout(() => {
        innerTimer = null;
        done();
      }, 0);
    });
  });
}
