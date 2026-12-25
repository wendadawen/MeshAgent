// 空闲态在途发送消息的乐观展示切片与单会话发送串行队列（零状态层依赖）：
// 点下发送立刻在消息流底部显出气泡，严格按内容匹配真实 UserMessage 移除并加有界兜底超时。

import { create } from "zustand";
import type { ImageAttachment } from "./types";

interface PendingSendItem {
  key: string;
  sessionId: string;
  text: string;
  images: ImageAttachment[];
  ts: number;
}

const EMPTY_PENDING: readonly PendingSendItem[] = [];
const CLEANUP_FALLBACK_MS = 3000;

interface PendingSendsState {
  bySession: Record<string, PendingSendItem[]>;
}

const usePendingSendsStore = create<PendingSendsState>()(() => ({
  bySession: {},
}));

const cleanupTimers = new Map<string, ReturnType<typeof setTimeout>>();
const preDispatchChains = new Map<string, Promise<void>>();

function timerKey(sessionId: string, key: string) {
  return `${sessionId}\0${key}`;
}

function clearTimer(sessionId: string, key: string) {
  const tk = timerKey(sessionId, key);
  const handle = cleanupTimers.get(tk);
  if (handle !== undefined) {
    clearTimeout(handle);
    cleanupTimers.delete(tk);
  }
}

export function usePendingSends(sessionId: string): readonly PendingSendItem[] {
  return usePendingSendsStore((s) => s.bySession[sessionId] ?? EMPTY_PENDING);
}

/** 判断指定会话当前是否存在尚未消除的乐观发送气泡。 */
export function hasPendingSends(sessionId: string): boolean {
  return Boolean(usePendingSendsStore.getState().bySession[sessionId]?.length);
}

export function addPendingSend(item: PendingSendItem) {
  clearTimer(item.sessionId, item.key);
  usePendingSendsStore.setState((s) => {
    const prev = s.bySession[item.sessionId] ?? [];
    if (prev.some((x) => x.key === item.key)) return s;
    return {
      bySession: {
        ...s.bySession,
        [item.sessionId]: [...prev, item],
      },
    };
  });
}

export function removePendingSend(sessionId: string, key: string) {
  clearTimer(sessionId, key);
  usePendingSendsStore.setState((s) => {
    const prev = s.bySession[sessionId];
    if (!prev?.length) return s;
    const next = prev.filter((x) => x.key !== key);
    if (next.length === prev.length) return s;
    if (next.length === 0) {
      const { [sessionId]: _removed, ...rest } = s.bySession;
      return { bySession: rest };
    }
    return { bySession: { ...s.bySession, [sessionId]: next } };
  });
}

/** 服务端已接收非排队消息后保留乐观气泡直至真实 UserMessage 到达，并加有界兜底防永久残留。 */
export function schedulePendingSendCleanup(
  sessionId: string,
  key: string,
  ms = CLEANUP_FALLBACK_MS,
) {
  clearTimer(sessionId, key);
  const tk = timerKey(sessionId, key);
  cleanupTimers.set(
    tk,
    setTimeout(() => {
      cleanupTimers.delete(tk);
      removePendingSend(sessionId, key);
    }, ms),
  );
}

/** 仅当服务端 UserMessage 的正文与图片数精确命中时移除对应乐观气泡，绝不盲删队首他端/在途消息。 */
export function consumePendingSend(sessionId: string, text: string, imageCount: number) {
  let droppedKey: string | null = null;
  usePendingSendsStore.setState((s) => {
    const prev = s.bySession[sessionId];
    if (!prev?.length) return s;
    const matchIdx = prev.findIndex((x) => x.text === text && x.images.length === imageCount);
    if (matchIdx < 0) return s;
    droppedKey = prev[matchIdx]?.key ?? null;
    const next = prev.filter((_, idx) => idx !== matchIdx);
    if (next.length === 0) {
      const { [sessionId]: _removed, ...rest } = s.bySession;
      return { bySession: rest };
    }
    return { bySession: { ...s.bySession, [sessionId]: next } };
  });
  if (droppedKey) clearTimer(sessionId, droppedKey);
}

export function clearAllPendingSends() {
  for (const handle of cleanupTimers.values()) clearTimeout(handle);
  cleanupTimers.clear();
  preDispatchChains.clear();
  usePendingSendsStore.setState((s) =>
    Object.keys(s.bySession).length > 0 ? { bySession: {} } : s,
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
    const done = () => {
      if (settled) return;
      settled = true;
      window.clearTimeout(fallback);
      resolve();
    };
    const fallback = window.setTimeout(done, 64);
    window.requestAnimationFrame(() => {
      window.setTimeout(done, 0);
    });
  });
}
