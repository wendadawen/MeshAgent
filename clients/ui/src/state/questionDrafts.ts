// 多题提问草稿持久化（按 Hub + 会话 + 请求 ID 隔离，200ms 尾防抖落盘、写前重读合并与配额降级）。

import { useCallback, useSyncExternalStore } from "react";
import { sliceUtf16Safe } from "../lib/format";
import {
  parseLocalRecord,
  readLocalRawResult,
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
  picked: Object.create(null) as Record<string, string[]>,
  customs: Object.create(null) as Record<string, string>,
  singleDraft: "",
};
const STORAGE_KEY = "meshagent:question_drafts:v1";
const PERSIST_DEBOUNCE_MS = 200;
const MAX_ENTRIES = 50;
const MAX_TEXT_CHARS = 8_000;
const MAX_PICKED_KEYS = 50;
const MAX_PICKED_IDS = 50;
const MAX_PICKED_ID_CHARS = 256;
const MAX_FUTURE_SKEW_MS = 86_400_000;
const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);
const nullRecord = <T>(): Record<string, T> => Object.create(null) as Record<string, T>;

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
let storageBound = false;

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

function pruneEntriesPreserving(
  map: Map<string, StoredEntry>,
  maxEntries: number,
  protectedKey?: string,
): void {
  if (map.size <= maxEntries) return;
  // 时钟回拨或同毫秒写入时优先保留当前编辑键，绝不淘汰刚录入的回答。
  const sorted = [...map.entries()].sort((a, b) => {
    const ap = a[0] === protectedKey ? 1 : 0;
    const bp = b[0] === protectedKey ? 1 : 0;
    if (ap !== bp) return ap - bp;
    return a[1].updatedAt - b[1].updatedAt;
  });
  for (let i = 0; i < sorted.length - maxEntries; i += 1) {
    const item = sorted[i];
    if (item) map.delete(item[0]);
  }
}

function sanitizePicked(raw: unknown): Record<string, string[]> {
  const picked = nullRecord<string[]>();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return picked;
  let keyCount = 0;
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (keyCount >= MAX_PICKED_KEYS) break;
    if (!isSafeKey(k) || !Array.isArray(v)) continue;
    const ids = v
      .filter(
        (x): x is string =>
          typeof x === "string" && x.length > 0 && x.length <= MAX_PICKED_ID_CHARS,
      )
      .slice(0, MAX_PICKED_IDS);
    if (ids.length > 0) {
      picked[k] = ids;
      keyCount += 1;
    }
  }
  return picked;
}

function sanitizeCustoms(raw: unknown): Record<string, string> {
  const customs = nullRecord<string>();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return customs;
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (!isSafeKey(k)) continue;
    if (typeof v === "string" && v.length > 0) {
      const safe = sliceUtf16Safe(v, MAX_TEXT_CHARS);
      if (safe.length > 0) customs[k] = safe;
    }
  }
  return customs;
}

function sanitizeDraft(raw: unknown): QuestionDraftValue | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const step =
    typeof obj.step === "number" && Number.isFinite(obj.step) && obj.step >= 0
      ? Math.floor(obj.step)
      : 0;
  const picked = sanitizePicked(obj.picked);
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
    if (!isSafeKey(k) || !entry || typeof entry !== "object" || Array.isArray(entry)) continue;
    const e = entry as Record<string, unknown>;
    const value = sanitizeDraft(e.value);
    if (value) {
      const updatedAt =
        typeof e.updatedAt === "number" &&
        Number.isFinite(e.updatedAt) &&
        e.updatedAt >= 0 &&
        e.updatedAt <= Date.now() + MAX_FUTURE_SKEW_MS
          ? e.updatedAt
          : 0;
      out.set(k, { value, updatedAt });
    }
  }
  pruneEntriesPreserving(out, MAX_ENTRIES);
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
  pruneEntriesPreserving(merged, MAX_ENTRIES, priorityPersistKey);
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

function ensureWindowListeners(): void {
  if (typeof window === "undefined") return;
  if (!unloadBound) {
    unloadBound = true;
    const onUnload = () => flushQuestionDrafts();
    window.addEventListener("pagehide", onUnload);
    window.addEventListener("beforeunload", onUnload);
  }
  if (!storageBound) {
    storageBound = true;
    window.addEventListener("storage", (event: StorageEvent) => {
      if (event.key !== null && event.key !== STORAGE_KEY) return;
      const read = readLocalRawResult(STORAGE_KEY);
      if (!read.ok) return;
      if (hydrated && read.value === lastRawStorage) return;
      hydrated = true;
      mergeExternalIntoMemory(read.value);
      emit();
    });
  }
}

function ensureSynced(): void {
  ensureWindowListeners();
  const read = readLocalRawResult(STORAGE_KEY);
  // 瞬态读取异常绝不能折叠为 null 清空内存中的提问草稿。
  if (!read.ok) return;
  if (hydrated && read.value === lastRawStorage) return;
  hydrated = true;
  mergeExternalIntoMemory(read.value);
}

const emit = () => listeners.forEach((fn) => fn());
const subscribe = (fn: () => void) => (listeners.add(fn), () => listeners.delete(fn));

function writeMemoryWithQuotaFallback(priorityKey?: string): void {
  pruneEntriesPreserving(memory, MAX_ENTRIES, priorityKey);
  let written = writeLocalJson(STORAGE_KEY, memory.size === 0 ? null : Object.fromEntries(memory));
  let degraded = false;
  if (written === false && memory.size > 0) {
    // 配额不足时仅对落盘副本淘汰/折半截断，绝不反向覆写活内存，保住用户当前完整回答。
    const shrink = new Map(memory);
    const sorted = [...shrink.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
    for (const [k] of sorted) {
      if (shrink.size <= 1) break;
      if (k === priorityKey) continue;
      shrink.delete(k);
      written = writeLocalJson(STORAGE_KEY, Object.fromEntries(shrink));
      if (written !== false) {
        degraded = true;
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
          const trimmedCustoms = nullRecord<string>();
          for (const [ck, cv] of Object.entries(onlyEntry.value.customs)) {
            const safe = sliceUtf16Safe(cv, limit);
            if (safe.length > 0) trimmedCustoms[ck] = safe;
          }
          const trimmedValue: QuestionDraftValue = {
            ...onlyEntry.value,
            singleDraft: sliceUtf16Safe(onlyEntry.value.singleDraft, limit),
            customs: trimmedCustoms,
          };
          // 跳过折半截断代理对后变成空串的僵尸条目。
          if (!hasContent(trimmedValue)) break;
          shrink.set(onlyKey, { ...onlyEntry, value: trimmedValue });
          written = writeLocalJson(STORAGE_KEY, Object.fromEntries(shrink));
          if (written !== false) {
            degraded = true;
            break;
          }
          limit = Math.floor(limit / 2);
        }
      }
    }
  }
  if (written === false) return;
  lastRawStorage = written;
  if (degraded) return;
  dirtyPersist = false;
  dirtyWrites.clear();
  pendingDeletes.clear();
  priorityPersistKey = undefined;
}

/** 立即刷空提问草稿防抖队列：写前重读合并外部变更并执行配额降级，无脏变更时直接返回。 */
export function flushQuestionDrafts(): void {
  clearTimer();
  if (!dirtyPersist) return;
  const read = readLocalRawResult(STORAGE_KEY);
  if (read.ok && read.value !== lastRawStorage) mergeExternalIntoMemory(read.value);
  writeMemoryWithQuotaFallback(priorityPersistKey);
}

function schedulePersist(priorityKey?: string): void {
  if (priorityKey) priorityPersistKey = priorityKey;
  if (typeof window === "undefined") {
    flushQuestionDrafts();
    return;
  }
  ensureWindowListeners();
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
    picked: patch.picked !== undefined ? sanitizePicked(patch.picked) : prev.picked,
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
    pruneEntriesPreserving(memory, MAX_ENTRIES, key);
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

export function clearQuestionDraftsForSession(hubId: string | null, sessionId: string): void {
  if (!sessionId) return;
  const targetHub = hubId ?? "";
  ensureSynced();
  let changed = false;
  const now = Date.now();
  for (const key of Array.from(memory.keys())) {
    try {
      const parsed: unknown = JSON.parse(key);
      if (Array.isArray(parsed) && parsed[0] === targetHub && parsed[1] === sessionId) {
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
