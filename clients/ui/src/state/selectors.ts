// 视图读取仓库的常用选择器（只订阅需要的那一小块，避免无关重绘）。

import { useMesh } from "./store";
import { EMPTY_TIMELINE } from "./timeline";
import type { ModelInfo, ProviderInfo, ProviderKind, QueuedMessage, Session, SlashCommand, Timeline } from "./types";

const NO_MODELS: ModelInfo[] = [];
const NO_QUEUE: QueuedMessage[] = [];
const NO_SLASH: SlashCommand[] = [];

export function useActiveSession(): Session | null {
  return useMesh((s) => s.sessions.find((x) => x.id === s.activeId) ?? null);
}

export function useSession(sessionId: string | null): Session | null {
  return useMesh((s) => (sessionId ? (s.sessions.find((x) => x.id === sessionId) ?? null) : null));
}

export function useProvider(kind: ProviderKind | undefined): ProviderInfo | null {
  return useMesh((s) => s.providers.find((p) => p.kind === kind) ?? null);
}

export function useModels(kind: ProviderKind | undefined): ModelInfo[] {
  return useMesh((s) => s.providers.find((p) => p.kind === kind)?.models ?? NO_MODELS);
}

export function useTimeline(sessionId: string | null): Timeline {
  return useMesh((s) => (sessionId ? (s.timelines[sessionId] ?? EMPTY_TIMELINE) : EMPTY_TIMELINE));
}

export function useQueue(sessionId: string | null): QueuedMessage[] {
  return useMesh((s) => (sessionId ? (s.queues[sessionId] ?? NO_QUEUE) : NO_QUEUE));
}

export function useSlash(sessionId: string | null): SlashCommand[] {
  return useMesh((s) => (sessionId ? (s.slash[sessionId] ?? NO_SLASH) : NO_SLASH));
}

export function isBusy(session: Session | null): boolean {
  return session?.status === "running" || session?.status === "waiting_approval";
}
