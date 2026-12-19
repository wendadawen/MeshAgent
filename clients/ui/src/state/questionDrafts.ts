// 多题提问草稿持久化（按 Hub + 会话 + 请求 ID 隔离，切会话或刷新后保留未提交答案）。

import { useCallback, useSyncExternalStore } from "react";

export interface QuestionDraftValue {
  step: number;
  picked: Record<string, string[]>;
  customs: Record<string, string>;
  singleDraft: string;
}

export const EMPTY_QUESTION_DRAFT: QuestionDraftValue = {
  step: 0,
  picked: {},
  customs: {},
  singleDraft: "",
};

const STORAGE_KEY = "meshagent:question_drafts:v1";
const MAX_ENTRIES = 50;
const MAX_TEXT_CHARS = 8_000;

interface StoredEntry {
  value: QuestionDraftValue;
  updatedAt: number;
}

const memory = new Map<string, StoredEntry>();
const listeners = new Set<() => void>();
let hydrated = false;

function draftKey(hubId: string | null, sessionId: string, requestId: string): string {
  return JSON.stringify([hubId ?? "", sessionId, requestId]);
}

function hasContent(v: QuestionDraftValue): boolean {
  if (v.singleDraft.length > 0 || v.step > 0) return true;
  if (Object.values(v.picked).some((arr) => arr.length > 0)) return true;
  if (Object.values(v.customs).some((s) => s.length > 0)) return true;
  return false;
}

function sanitizeDraft(raw: unknown): QuestionDraftValue | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const step =
    typeof obj.step === "number" && Number.isFinite(obj.step) && obj.step >= 0
      ? Math.floor(obj.step)
      : 0;
  const picked: Record<string, string[]> = {};
  if (obj.picked && typeof obj.picked === "object") {
    for (const [k, v] of Object.entries(obj.picked as Record<string, unknown>)) {
      if (Array.isArray(v)) {
        const ids = v.filter((x): x is string => typeof x === "string" && x.length > 0);
        if (ids.length > 0) picked[k] = ids;
      }
    }
  }
  const customs: Record<string, string> = {};
  if (obj.customs && typeof obj.customs === "object") {
    for (const [k, v] of Object.entries(obj.customs as Record<string, unknown>)) {
      if (typeof v === "string" && v.length > 0) {
        customs[k] = v.slice(0, MAX_TEXT_CHARS);
      }
    }
  }
  const singleDraft =
    typeof obj.singleDraft === "string" ? obj.singleDraft.slice(0, MAX_TEXT_CHARS) : "";
  const value: QuestionDraftValue = { step, picked, customs, singleDraft };
  return hasContent(value) ? value : null;
}

function ensureHydrated(): void {
  if (hydrated) return;
  hydrated = true;
  if (typeof window === "undefined") return;
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return;
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return;
    for (const [k, entry] of Object.entries(parsed as Record<string, unknown>)) {
      if (!entry || typeof entry !== "object") continue;
      const e = entry as Record<string, unknown>;
      const value = sanitizeDraft(e.value);
      const updatedAt = typeof e.updatedAt === "number" ? e.updatedAt : 0;
      if (value) memory.set(k, { value, updatedAt });
    }
    trimEntries();
  } catch {
    // 隐私模式或损坏缓存静默忽略，仅保留内存态。
  }
}

function trimEntries(): void {
  if (memory.size <= MAX_ENTRIES) return;
  const sorted = [...memory.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
  const dropCount = sorted.length - MAX_ENTRIES;
  for (let i = 0; i < dropCount; i += 1) {
    const item = sorted[i];
    if (item) memory.delete(item[0]);
  }
}

function persist(): void {
  if (typeof window === "undefined") return;
  try {
    if (memory.size === 0) {
      window.localStorage.removeItem(STORAGE_KEY);
      return;
    }
    const payload: Record<string, StoredEntry> = {};
    for (const [k, v] of memory.entries()) payload[k] = v;
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(payload));
  } catch {
    // localStorage 满额或不可用时静默降级为内存态。
  }
}

function emit(): void {
  for (const fn of listeners) fn();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** 读取指定提问请求的草稿快照（无记录时返回稳定空对象引用）。 */
export function getQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): QuestionDraftValue {
  ensureHydrated();
  return memory.get(draftKey(hubId, sessionId, requestId))?.value ?? EMPTY_QUESTION_DRAFT;
}

/** 局部更新提问草稿并同步落盘；若内容清空则移除记录避免脏残留。 */
export function patchQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
  patch: Partial<QuestionDraftValue>,
): void {
  ensureHydrated();
  const key = draftKey(hubId, sessionId, requestId);
  const prev = memory.get(key)?.value ?? EMPTY_QUESTION_DRAFT;
  const next: QuestionDraftValue = {
    step: patch.step !== undefined ? Math.max(0, Math.floor(patch.step)) : prev.step,
    picked: patch.picked !== undefined ? patch.picked : prev.picked,
    customs: patch.customs !== undefined ? patch.customs : prev.customs,
    singleDraft:
      patch.singleDraft !== undefined
        ? patch.singleDraft.slice(0, MAX_TEXT_CHARS)
        : prev.singleDraft,
  };
  if (!hasContent(next)) {
    if (!memory.has(key)) return;
    memory.delete(key);
  } else {
    memory.set(key, { value: next, updatedAt: Date.now() });
    trimEntries();
  }
  persist();
  emit();
}

/** 提交或取消提问后清除对应草稿。 */
export function clearQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): void {
  ensureHydrated();
  const key = draftKey(hubId, sessionId, requestId);
  if (!memory.delete(key)) return;
  persist();
  emit();
}

/** 移除 Hub 时清理归属该 Hub 的全部提问草稿。 */
export function clearQuestionDraftsForHub(hubId: string | null): void {
  if (!hubId) return;
  ensureHydrated();
  let changed = false;
  for (const key of Array.from(memory.keys())) {
    try {
      const parsed: unknown = JSON.parse(key);
      if (Array.isArray(parsed) && parsed[0] === hubId) {
        memory.delete(key);
        changed = true;
      }
    } catch {
      // 忽略异常键
    }
  }
  if (!changed) return;
  persist();
  emit();
}

/** 测试辅助：重置内存与持久化缓存。 */
export function resetQuestionDraftsForTest(): void {
  memory.clear();
  hydrated = false;
  if (typeof window !== "undefined") {
    try {
      window.localStorage.removeItem(STORAGE_KEY);
    } catch {
      // 忽略
    }
  }
  emit();
}

/** 订阅单个提问请求的草稿与更新回调。 */
export function useQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): [QuestionDraftValue, (patch: Partial<QuestionDraftValue>) => void, () => void] {
  const value = useSyncExternalStore(
    subscribe,
    () => getQuestionDraft(hubId, sessionId, requestId),
    () => EMPTY_QUESTION_DRAFT,
  );
  const patch = useCallback(
    (next: Partial<QuestionDraftValue>) => patchQuestionDraft(hubId, sessionId, requestId, next),
    [hubId, sessionId, requestId],
  );
  const clear = useCallback(
    () => clearQuestionDraft(hubId, sessionId, requestId),
    [hubId, sessionId, requestId],
  );
  return [value, patch, clear];
}
