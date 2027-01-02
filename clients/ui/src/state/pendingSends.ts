// 空闲态在途发送消息的乐观展示切片与单会话发送串行队列（零状态层依赖）：
// 点下发送立刻在消息流底部显出气泡，严格按内容匹配真实 UserMessage 移除并加有界兜底超时。

import { create } from "zustand";
import { useShallow } from "zustand/react/shallow";
import { isSafeKey, nullRecord, ownGet } from "../lib/utils";
import type { ImageAttachment } from "./types";

/** `send` 进消息流开新一轮；`steer` 插进当前轮；`queue` 进排队栏。 */
export type PendingSendMode = "send" | "steer" | "queue";

export interface PendingSend {
  key: string;
  sessionId: string;
  text: string;
  images: ImageAttachment[];
  ts: number;
  mode: PendingSendMode;
}

const CLEANUP_FALLBACK_MS = 3000;
const CLOCK_SKEW_TOLERANCE_MS = 5000;

interface PendingSendsState {
  bySession: Record<string, PendingSend[]>;
}

const usePendingSendsStore = create<PendingSendsState>()(() => ({
  bySession: nullRecord<PendingSend[]>(),
}));

const cleanupTimers = new Map<string, ReturnType<typeof setTimeout>>();
const preDispatchChains = new Map<string, Promise<void>>();
const removalListeners = new Set<(sessionId: string, item: PendingSend) => void>();

/** 订阅乐观发送因失败、取消或超时被移除（不含正常 consume），供仓库清理滞留的延迟消费项。 */
export function onPendingSendRemoved(
  listener: (sessionId: string, item: PendingSend) => void,
): () => void {
  removalListeners.add(listener);
  return () => {
    removalListeners.delete(listener);
  };
}

/** 生成图片列表指纹，便于仅图消息乱序到达时精准匹配对应乐观气泡。 */
export function computePendingImageDigest(images: readonly ImageAttachment[]): string {
  return images
    .map((img) => {
      const b64 = img.data_base64 ?? "";
      return `${img.mime_type}:${b64.length}:${b64.slice(0, 16)}:${b64.slice(-16)}`;
    })
    .join("|");
}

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

/** 判断指定会话当前是否存在尚未消除的乐观发送气泡。 */
export function hasPendingSends(sessionId: string): boolean {
  return Boolean(ownGet(usePendingSendsStore.getState().bySession, sessionId)?.length);
}

export function addPendingSend(item: PendingSend) {
  if (!isSafeKey(item.sessionId)) return;
  clearTimer(item.sessionId, item.key);
  usePendingSendsStore.setState((s) => {
    const prev = ownGet(s.bySession, item.sessionId) ?? [];
    if (prev.some((x) => x.key === item.key)) return s;
    return {
      bySession: Object.assign(nullRecord(), s.bySession, {
        [item.sessionId]: [...prev, item],
      }),
    };
  });
}

/** 更新一条待发消息：图片处理好后补进来，或 Hub 改为排队后换到排队栏。 */
export function updatePendingSend(
  sessionId: string,
  key: string,
  patch: Partial<Pick<PendingSend, "images" | "mode">>,
) {
  usePendingSendsStore.setState((s) => {
    const prev = ownGet(s.bySession, sessionId);
    if (!prev) return s;
    return {
      bySession: Object.assign(nullRecord(), s.bySession, {
        [sessionId]: prev.map((x) => (x.key === key ? { ...x, ...patch } : x)),
      }),
    };
  });
}

export function removePendingSend(sessionId: string, key: string) {
  clearTimer(sessionId, key);
  let removed: PendingSend | null = null;
  usePendingSendsStore.setState((s) => {
    const prev = ownGet(s.bySession, sessionId);
    if (!prev?.length) return s;
    const idx = prev.findIndex((x) => x.key === key);
    if (idx < 0) return s;
    removed = prev[idx] ?? null;
    const next = prev.filter((_, i) => i !== idx);
    if (next.length === 0) {
      const rest = Object.assign(nullRecord(), s.bySession);
      delete rest[sessionId];
      return { bySession: rest };
    }
    return { bySession: Object.assign(nullRecord(), s.bySession, { [sessionId]: next }) };
  });
  if (removed) {
    for (const listener of removalListeners) listener(sessionId, removed);
  }
}

/** 服务端已接收非排队消息后保留乐观气泡直至真实 UserMessage 到达，并加有界兜底防永久残留。 */
export function schedulePendingSendCleanup(
  sessionId: string,
  key: string,
  ms = CLEANUP_FALLBACK_MS,
) {
  clearTimer(sessionId, key);
  const exists = Boolean(
    ownGet(usePendingSendsStore.getState().bySession, sessionId)?.some((x) => x.key === key),
  );
  if (!exists) return;
  const tk = timerKey(sessionId, key);
  cleanupTimers.set(
    tk,
    setTimeout(() => {
      cleanupTimers.delete(tk);
      removePendingSend(sessionId, key);
    }, ms),
  );
}

/** 优先按幂等键或图片指纹精确匹配移除对应乐观气泡；冷加载时校验事件时间戳不早于发送时刻减去时钟偏差容差。 */
export function consumePendingSend(
  sessionId: string,
  text: string,
  imageCount: number,
  matchKey?: string,
  imageDigest?: string,
  eventTs?: number,
) {
  let droppedKey: string | null = null;
  usePendingSendsStore.setState((s) => {
    const prev = ownGet(s.bySession, sessionId);
    if (!prev?.length) return s;
    const withinSkew = (x: PendingSend) =>
      eventTs === undefined || eventTs >= x.ts - CLOCK_SKEW_TOLERANCE_MS;
    let matchIdx = -1;
    if (matchKey) {
      matchIdx = prev.findIndex((x) => x.key === matchKey);
    }
    if (matchIdx < 0 && imageDigest !== undefined) {
      matchIdx = prev.findIndex(
        (x) =>
          withinSkew(x) &&
          x.text === text &&
          x.images.length === imageCount &&
          computePendingImageDigest(x.images) === imageDigest,
      );
    }
    if (matchIdx < 0 && !matchKey && imageDigest === undefined) {
      matchIdx = prev.findIndex(
        (x) => withinSkew(x) && x.text === text && x.images.length === imageCount,
      );
    }
    if (matchIdx < 0) return s;
    droppedKey = prev[matchIdx]?.key ?? null;
    const next = prev.filter((_, idx) => idx !== matchIdx);
    if (next.length === 0) {
      const rest = Object.assign(nullRecord<PendingSend[]>(), s.bySession);
      delete rest[sessionId];
      return { bySession: rest };
    }
    return {
      bySession: Object.assign(nullRecord<PendingSend[]>(), s.bySession, { [sessionId]: next }),
    };
  });
  if (droppedKey) clearTimer(sessionId, droppedKey);
}

/** 清理单个会话的乐观发送气泡与在途兜底定时器（供会话删除或移除时调用）。 */
export function clearPendingSendsForSession(sessionId: string) {
  if (!isSafeKey(sessionId)) return;
  const prefix = `${sessionId}\0`;
  for (const [tk, handle] of Array.from(cleanupTimers.entries())) {
    if (tk.startsWith(prefix)) {
      clearTimeout(handle);
      cleanupTimers.delete(tk);
    }
  }
  preDispatchChains.delete(sessionId);
  usePendingSendsStore.setState((s) => {
    if (!ownGet(s.bySession, sessionId)) return s;
    const rest = Object.assign(nullRecord(), s.bySession);
    delete rest[sessionId];
    return { bySession: rest };
  });
}

export function clearAllPendingSends() {
  for (const handle of cleanupTimers.values()) clearTimeout(handle);
  cleanupTimers.clear();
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
