// 高频工作区瞬态事件总线（后台任务流、CDP 画面帧）：绕过 Zustand 整树刷新以保持流畅。

import type { EventEnvelope } from "../protocol";

type WorkspaceEventListener = (env: EventEnvelope) => void;

const listeners = new Set<WorkspaceEventListener>();

export function isEphemeralWorkspaceEvent(env: EventEnvelope): boolean {
  const t = env.event.type;
  return (
    t === "web_screencast_frame" ||
    t === "web_preview_failed" ||
    t === "web_targets_changed" ||
    t === "web_dialog_opening" ||
    t === "web_select_menu" ||
    t === "web_file_chooser" ||
    t === "web_agent_pointer" ||
    t === "bg_tasks_changed"
  );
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
