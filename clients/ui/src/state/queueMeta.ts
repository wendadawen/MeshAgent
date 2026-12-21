// 排队队列搁置态纯状态切片（零状态层依赖，防止 state/ 模块环依赖）。

import { create } from "zustand";

interface QueueMetaState {
  held: Record<string, boolean>;
}

const useQueueMetaStore = create<QueueMetaState>()(() => ({
  held: {},
}));

/** 读取指定会话的排队队列当前是否处于搁置态。 */
export function useQueueHeld(sessionId: string): boolean {
  return useQueueMetaStore((s) => Boolean(s.held[sessionId]));
}

export function setQueueHeld(sessionId: string, held: boolean) {
  useQueueMetaStore.setState((s) => {
    const prev = Boolean(s.held[sessionId]);
    if (prev === held) return s;
    if (!held) {
      const { [sessionId]: _removed, ...rest } = s.held;
      return { held: rest };
    }
    return { held: { ...s.held, [sessionId]: true } };
  });
}

export function clearQueueHeld() {
  useQueueMetaStore.setState((s) => (Object.keys(s.held).length ? { held: {} } : s));
}
