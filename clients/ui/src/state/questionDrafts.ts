// 多题提问草稿持久化（按 Hub + 会话 + 请求 ID 隔离，切会话或刷新后保留未提交答案）。

import { useCallback, useSyncExternalStore } from "react";
import {
  parseLocalRecord,
  pruneByUpdatedAt,
  readLocalRaw,
  removeLocalRaw,
  writeLocalJson,
} from "./boundedStorage";

interface QuestionDraftValue {
  step: number;
  picked: Record<string, string[]>;
  customs: Record<string, string>;
  singleDraft: string;
}

const EMPTY_QUESTION_DRAFT: QuestionDraftValue = {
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

const draftKey = (hubId: string | null, sessionId: string, requestId: string) =>
  JSON.stringify([hubId ?? "", sessionId, requestId]);

const hasContent = (v: QuestionDraftValue) =>
  v.singleDraft.length > 0 ||
  v.step > 0 ||
  Object.values(v.picked).some((arr) => arr.length > 0) ||
  Object.values(v.customs).some((s) => s.length > 0);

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
      if (!Array.isArray(v)) continue;
      const ids = v.filter((x): x is string => typeof x === "string" && x.length > 0);
      if (ids.length > 0) picked[k] = ids;
    }
  }
  const customs: Record<string, string> = {};
  if (obj.customs && typeof obj.customs === "object") {
    for (const [k, v] of Object.entries(obj.customs as Record<string, unknown>)) {
      if (typeof v === "string" && v.length > 0) customs[k] = v.slice(0, MAX_TEXT_CHARS);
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
  const parsed = parseLocalRecord(readLocalRaw(STORAGE_KEY));
  if (!parsed) return;
  for (const [k, entry] of Object.entries(parsed)) {
    if (!entry || typeof entry !== "object") continue;
    const e = entry as Record<string, unknown>;
    const value = sanitizeDraft(e.value);
    if (value)
      memory.set(k, { value, updatedAt: typeof e.updatedAt === "number" ? e.updatedAt : 0 });
  }
  pruneByUpdatedAt(memory, MAX_ENTRIES);
}

const emit = () => listeners.forEach((fn) => fn());
const subscribe = (fn: () => void) => (listeners.add(fn), () => listeners.delete(fn));
const persist = () =>
  writeLocalJson(STORAGE_KEY, memory.size === 0 ? null : Object.fromEntries(memory));

export function getQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): QuestionDraftValue {
  ensureHydrated();
  return memory.get(draftKey(hubId, sessionId, requestId))?.value ?? EMPTY_QUESTION_DRAFT;
}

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
    pruneByUpdatedAt(memory, MAX_ENTRIES);
  }
  persist();
  emit();
}

function clearQuestionDraft(hubId: string | null, sessionId: string, requestId: string): void {
  ensureHydrated();
  if (!memory.delete(draftKey(hubId, sessionId, requestId))) return;
  persist();
  emit();
}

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

export function resetQuestionDraftsForTest(): void {
  memory.clear();
  hydrated = false;
  removeLocalRaw(STORAGE_KEY);
  emit();
}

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
