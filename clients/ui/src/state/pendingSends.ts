// 空闲态在途发送消息的乐观展示切片（零状态层依赖）：点下发送立刻在消息流底部显出气泡，
// 收到服务端真实 UserMessage 或 RPC 结束时原子移除，避免移动端发图时出现空白等待感。

import { create } from "zustand";
import type { ImageAttachment } from "./types";

export interface PendingSendItem {
  key: string;
  sessionId: string;
  text: string;
  images: ImageAttachment[];
  ts: number;
}

const EMPTY_PENDING: readonly PendingSendItem[] = [];

interface PendingSendsState {
  bySession: Record<string, PendingSendItem[]>;
}

const usePendingSendsStore = create<PendingSendsState>()(() => ({
  bySession: {},
}));

export function usePendingSends(sessionId: string): readonly PendingSendItem[] {
  return usePendingSendsStore((s) => s.bySession[sessionId] ?? EMPTY_PENDING);
}

export function addPendingSend(item: PendingSendItem) {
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

export function consumePendingSend(sessionId: string, text: string, imageCount: number) {
  usePendingSendsStore.setState((s) => {
    const prev = s.bySession[sessionId];
    if (!prev?.length) return s;
    const matchIdx = prev.findIndex((x) => x.text === text && x.images.length === imageCount);
    const dropIdx = matchIdx >= 0 ? matchIdx : 0;
    const next = prev.filter((_, idx) => idx !== dropIdx);
    if (next.length === 0) {
      const { [sessionId]: _removed, ...rest } = s.bySession;
      return { bySession: rest };
    }
    return { bySession: { ...s.bySession, [sessionId]: next } };
  });
}

export function clearAllPendingSends() {
  usePendingSendsStore.setState((s) =>
    Object.keys(s.bySession).length > 0 ? { bySession: {} } : s,
  );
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
