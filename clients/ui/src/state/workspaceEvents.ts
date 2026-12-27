// 高频工作区瞬态事件总线（后台任务变更通知）：绕过 Zustand 整树刷新以保持流畅。

import type { EventEnvelope } from "../protocol";

type WorkspaceEventListener = (env: EventEnvelope) => void;

const listeners = new Set<WorkspaceEventListener>();

export function isEphemeralWorkspaceEvent(env: EventEnvelope): boolean {
  return env.event.type === "bg_tasks_changed";
}

export function emitWorkspaceEvent(env: EventEnvelope) {
  for (const fn of listeners) {
    try {
      fn(env);
    } catch (err) {
      console.error("[workspaceEvents] 监听器异常", err);
    }
  }
}

export function onWorkspaceEvent(fn: WorkspaceEventListener): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}
