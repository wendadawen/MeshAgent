// 多题提问草稿持久化（按 Hub + 会话 + 请求 ID 隔离，200ms 尾防抖落盘、写前重读合并与配额降级）。

import { useCallback, useSyncExternalStore } from "react";
import { sliceUtf16Safe } from "../lib/format";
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
const PERSIST_DEBOUNCE_MS = 200;
const MAX_ENTRIES = 50;
const MAX_TEXT_CHARS = 8_000;

interface StoredEntry {
  value: QuestionDraftValue;
  updatedAt: number;
}

const memory = new Map<string, StoredEntry>();
const listeners = new Set<() => void>();
const dirtyWrites = new Set<string>();
const pendingDeletes = new Map<string, number>();
let hydrated = false;
let lastRawStorage: string | null = null;
let dirtyPersist = false;
let priorityPersistKey: string | undefined;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let unloadBound = false;

const draftKey = (hubId: string | null, sessionId: string, requestId: string) =>
  JSON.stringify([hubId ?? "", sessionId, requestId]);

const hasContent = (v: QuestionDraftValue) =>
  v.singleDraft.length > 0 ||
  v.step > 0 ||
  Object.values(v.picked).some((arr) => arr.length > 0) ||
  Object.values(v.customs).some((s) => s.length > 0);

function clearTimer(): void {
  if (persistTimer === null) return;
  clearTimeout(persistTimer);
  persistTimer = null;
}

function sanitizeCustoms(raw: unknown): Record<string, string> {
  const customs: Record<string, string> = {};
  if (!raw || typeof raw !== "object") return customs;
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof v === "string" && v.length > 0) {
      const safe = sliceUtf16Safe(v, MAX_TEXT_CHARS);
      if (safe.length > 0) customs[k] = safe;
    }
  }
  return customs;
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
      if (!Array.isArray(v)) continue;
      const ids = v.filter((x): x is string => typeof x === "string" && x.length > 0);
      if (ids.length > 0) picked[k] = ids;
    }
  }
  const customs = sanitizeCustoms(obj.customs);
  const singleDraft =
    typeof obj.singleDraft === "string" ? sliceUtf16Safe(obj.singleDraft, MAX_TEXT_CHARS) : "";
  const value: QuestionDraftValue = { step, picked, customs, singleDraft };
  return hasContent(value) ? value : null;
}

function parseEntries(raw: string | null): Map<string, StoredEntry> {
  const out = new Map<string, StoredEntry>();
  const parsed = parseLocalRecord(raw);
  if (!parsed) return out;
  for (const [k, entry] of Object.entries(parsed)) {
    if (!entry || typeof entry !== "object") continue;
    const e = entry as Record<string, unknown>;
    const value = sanitizeDraft(e.value);
    if (value) {
      out.set(k, {
        value,
        updatedAt:
          typeof e.updatedAt === "number" && Number.isFinite(e.updatedAt) ? e.updatedAt : 0,
      });
    }
  }
  pruneByUpdatedAt(out, MAX_ENTRIES);
  return out;
}

function mergeExternalIntoMemory(raw: string | null): void {
  const external = parseEntries(raw);
  if (!dirtyPersist) {
    memory.clear();
    for (const [k, v] of external) memory.set(k, v);
    dirtyWrites.clear();
    pendingDeletes.clear();
    lastRawStorage = raw;
    return;
  }
  const merged = new Map<string, StoredEntry>();
  for (const k of new Set([...external.keys(), ...memory.keys()])) {
    const ext = external.get(k);
    const loc = memory.get(k);
    const delTs = pendingDeletes.get(k);
    if (dirtyWrites.has(k) && loc) {
      merged.set(k, !ext || loc.updatedAt >= ext.updatedAt ? loc : ext);
    } else if (ext && (delTs === undefined || ext.updatedAt > delTs)) {
      merged.set(k, ext);
    }
  }
  pruneByUpdatedAt(merged, MAX_ENTRIES);
  memory.clear();
  for (const [k, v] of merged) memory.set(k, v);
  if (raw === null && dirtyWrites.size === 0) {
    clearTimer();
    dirtyPersist = false;
    pendingDeletes.clear();
    priorityPersistKey = undefined;
  }
  lastRawStorage = raw;
}

function ensureSynced(): void {
  const raw = readLocalRaw(STORAGE_KEY);
  if (hydrated && raw === lastRawStorage) return;
  hydrated = true;
  mergeExternalIntoMemory(raw);
}

const emit = () => listeners.forEach((fn) => fn());
const subscribe = (fn: () => void) => (listeners.add(fn), () => listeners.delete(fn));

function writeMemoryWithQuotaFallback(priorityKey?: string): void {
  pruneByUpdatedAt(memory, MAX_ENTRIES);
  let written = writeLocalJson(STORAGE_KEY, memory.size === 0 ? null : Object.fromEntries(memory));
  if (written === false && memory.size > 0) {
    const shrink = new Map(memory);
    const sorted = [...shrink.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
    for (const [k] of sorted) {
      if (shrink.size <= 1) break;
      if (k === priorityKey) continue;
      shrink.delete(k);
      written = writeLocalJson(STORAGE_KEY, Object.fromEntries(shrink));
      if (written !== false) {
        memory.clear();
        for (const [sk, sv] of shrink) memory.set(sk, sv);
        break;
      }
    }
    if (written === false && shrink.size === 1) {
      const only = [...shrink.entries()][0];
      if (only) {
        const [onlyKey, onlyEntry] = only;
        const maxLen = Math.max(
          onlyEntry.value.singleDraft.length,
          ...Object.values(onlyEntry.value.customs).map((v) => v.length),
        );
        let limit = Math.floor(maxLen / 2);
        while (limit >= 1) {
          const trimmedValue: QuestionDraftValue = {
            ...onlyEntry.value,
            singleDraft: sliceUtf16Safe(onlyEntry.value.singleDraft, limit),
            customs: Object.fromEntries(
              Object.entries(onlyEntry.value.customs).map(([ck, cv]) => [
                ck,
                sliceUtf16Safe(cv, limit),
              ]),
            ),
          };
          shrink.set(onlyKey, { ...onlyEntry, value: trimmedValue });
          written = writeLocalJson(STORAGE_KEY, Object.fromEntries(shrink));
          if (written !== false) {
            memory.clear();
            memory.set(onlyKey, { ...onlyEntry, value: trimmedValue });
            break;
          }
          limit = Math.floor(limit / 2);
        }
      }
    }
  }
  if (written === false) return;
  lastRawStorage = written;
  dirtyPersist = false;
  dirtyWrites.clear();
  pendingDeletes.clear();
  priorityPersistKey = undefined;
}

/** 立即刷空提问草稿防抖队列：写前重读合并外部变更并执行配额降级，无脏变更时直接返回。 */
export function flushQuestionDrafts(): void {
  clearTimer();
  if (!dirtyPersist) return;
  const raw = readLocalRaw(STORAGE_KEY);
  if (raw !== lastRawStorage) mergeExternalIntoMemory(raw);
  writeMemoryWithQuotaFallback(priorityPersistKey);
}

function schedulePersist(priorityKey?: string): void {
  if (priorityKey) priorityPersistKey = priorityKey;
  if (typeof window === "undefined") {
    flushQuestionDrafts();
    return;
  }
  if (!unloadBound) {
    unloadBound = true;
    const onUnload = () => flushQuestionDrafts();
    window.addEventListener("pagehide", onUnload);
    window.addEventListener("beforeunload", onUnload);
  }
  clearTimer();
  persistTimer = setTimeout(() => {
    persistTimer = null;
    flushQuestionDrafts();
  }, PERSIST_DEBOUNCE_MS);
}

export function getQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): QuestionDraftValue {
  ensureSynced();
  return memory.get(draftKey(hubId, sessionId, requestId))?.value ?? EMPTY_QUESTION_DRAFT;
}

export function patchQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
  patch: Partial<QuestionDraftValue>,
): void {
  ensureSynced();
  const key = draftKey(hubId, sessionId, requestId);
  const prev = memory.get(key)?.value ?? EMPTY_QUESTION_DRAFT;
  const next: QuestionDraftValue = {
    step:
      patch.step !== undefined && Number.isFinite(patch.step)
        ? Math.max(0, Math.floor(patch.step))
        : prev.step,
    picked: patch.picked !== undefined ? patch.picked : prev.picked,
    customs: patch.customs !== undefined ? sanitizeCustoms(patch.customs) : prev.customs,
    singleDraft:
      patch.singleDraft !== undefined
        ? sliceUtf16Safe(patch.singleDraft, MAX_TEXT_CHARS)
        : prev.singleDraft,
  };
  if (!hasContent(next)) {
    if (!memory.has(key)) return;
    memory.delete(key);
    dirtyWrites.delete(key);
    pendingDeletes.set(key, Date.now());
  } else {
    memory.set(key, { value: next, updatedAt: Date.now() });
    dirtyWrites.add(key);
    pendingDeletes.delete(key);
    pruneByUpdatedAt(memory, MAX_ENTRIES);
  }
  dirtyPersist = true;
  schedulePersist(key);
  emit();
}

function clearQuestionDraft(hubId: string | null, sessionId: string, requestId: string): void {
  ensureSynced();
  const key = draftKey(hubId, sessionId, requestId);
  if (!memory.delete(key)) return;
  dirtyWrites.delete(key);
  pendingDeletes.set(key, Date.now());
  dirtyPersist = true;
  flushQuestionDrafts();
  emit();
}

export function clearQuestionDraftsForHub(hubId: string | null): void {
  if (!hubId) return;
  ensureSynced();
  let changed = false;
  const now = Date.now();
  for (const key of Array.from(memory.keys())) {
    try {
      const parsed: unknown = JSON.parse(key);
      if (Array.isArray(parsed) && parsed[0] === hubId) {
        memory.delete(key);
        dirtyWrites.delete(key);
        pendingDeletes.set(key, now);
        changed = true;
      }
    } catch {
      // 忽略异常键
    }
  }
  if (!changed) return;
  dirtyPersist = true;
  flushQuestionDrafts();
  emit();
}

export function resetQuestionDraftsForTest(): void {
  clearTimer();
  memory.clear();
  dirtyWrites.clear();
  pendingDeletes.clear();
  hydrated = false;
  lastRawStorage = null;
  dirtyPersist = false;
  priorityPersistKey = undefined;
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
