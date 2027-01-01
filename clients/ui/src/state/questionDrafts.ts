// 多题提问草稿持久化（按 Hub + 会话 + 请求 ID 隔离，200ms 尾防抖落盘、写前重读合并与配额降级）。

import { useCallback, useSyncExternalStore } from "react";
import { sliceUtf16Safe } from "../lib/format";
import { isSafeKey, nullRecord } from "../lib/utils";
import {
  createBoundedRecordStore,
  parseLocalRecord,
  sanitizeUpdatedAt,
  type TimedEntry,
} from "./boundedStorage";

interface QuestionDraftValue {
  step: number;
  picked: Record<string, string[]>;
  customs: Record<string, string>;
  singleDraft: string;
}

const EMPTY_QUESTION_DRAFT: QuestionDraftValue = {
  step: 0,
  picked: nullRecord<string[]>(),
  customs: nullRecord<string>(),
  singleDraft: "",
};
const STORAGE_KEY = "meshagent:question_drafts:v1";
const PERSIST_DEBOUNCE_MS = 200;
const MAX_ENTRIES = 50;
const MAX_TEXT_CHARS = 8_000;
const MAX_PICKED_KEYS = 50;
const MAX_PICKED_IDS = 50;
const MAX_PICKED_ID_CHARS = 256;

const draftKey = (hubId: string | null, sessionId: string, requestId: string) =>
  JSON.stringify([hubId ?? "", sessionId, requestId]);

const hasContent = (v: QuestionDraftValue) =>
  v.singleDraft.length > 0 ||
  v.step > 0 ||
  Object.values(v.picked).some((arr) => arr.length > 0) ||
  Object.values(v.customs).some((s) => s.length > 0);

function pruneEntries(map: Map<string, TimedEntry<QuestionDraftValue>>, protectedKey?: string) {
  if (map.size <= MAX_ENTRIES) return;
  // 时钟回拨或同毫秒写入时优先保留当前编辑键，绝不淘汰刚录入的回答。
  const sorted = [...map.entries()].sort((a, b) => {
    const ap = a[0] === protectedKey ? 1 : 0;
    const bp = b[0] === protectedKey ? 1 : 0;
    if (ap !== bp) return ap - bp;
    return a[1].updatedAt - b[1].updatedAt;
  });
  for (let i = 0; i < sorted.length - MAX_ENTRIES; i += 1) {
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
    if (!isSafeKey(k) || typeof v !== "string" || v.length === 0) continue;
    const safe = sliceUtf16Safe(v, MAX_TEXT_CHARS);
    if (safe.length > 0) customs[k] = safe;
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
  const value: QuestionDraftValue = {
    step,
    picked: sanitizePicked(obj.picked),
    customs: sanitizeCustoms(obj.customs),
    singleDraft:
      typeof obj.singleDraft === "string" ? sliceUtf16Safe(obj.singleDraft, MAX_TEXT_CHARS) : "",
  };
  return hasContent(value) ? value : null;
}

function parseRaw(raw: string | null): Map<string, TimedEntry<QuestionDraftValue>> {
  const out = new Map<string, TimedEntry<QuestionDraftValue>>();
  const parsed = parseLocalRecord(raw);
  if (!parsed) return out;
  for (const [k, entry] of Object.entries(parsed)) {
    if (!isSafeKey(k) || !entry || typeof entry !== "object" || Array.isArray(entry)) continue;
    const e = entry as Record<string, unknown>;
    const value = sanitizeDraft(e.value);
    if (value) out.set(k, { value, updatedAt: sanitizeUpdatedAt(e.updatedAt) });
  }
  pruneEntries(out);
  return out;
}

const store = createBoundedRecordStore<QuestionDraftValue>({
  storageKey: STORAGE_KEY,
  debounceMs: PERSIST_DEBOUNCE_MS,
  leadingFlush: false,
  parseRaw,
  serialize: (map) => (map.size === 0 ? null : Object.fromEntries(map)),
  prune: pruneEntries,
  shrinkSingle(value, attempt) {
    const maxLen = Math.max(
      value.singleDraft.length,
      ...Object.values(value.customs).map((v) => v.length),
    );
    const limit = Math.floor(maxLen / 2 ** attempt);
    if (limit < 1) return null;
    const trimmedCustoms = nullRecord<string>();
    for (const [ck, cv] of Object.entries(value.customs)) {
      const safe = sliceUtf16Safe(cv, limit);
      if (safe.length > 0) trimmedCustoms[ck] = safe;
    }
    const trimmed: QuestionDraftValue = {
      ...value,
      singleDraft: sliceUtf16Safe(value.singleDraft, limit),
      customs: trimmedCustoms,
    };
    return hasContent(trimmed) ? trimmed : null;
  },
});

/** 立即刷空提问草稿防抖队列：写前重读合并外部变更并执行配额降级，无脏变更时直接返回。 */
export const flushQuestionDrafts = (): void => store.flush();

export function getQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): QuestionDraftValue {
  return store.get(draftKey(hubId, sessionId, requestId)) ?? EMPTY_QUESTION_DRAFT;
}

export function patchQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
  patch: Partial<QuestionDraftValue>,
): void {
  const key = draftKey(hubId, sessionId, requestId);
  const prev = store.get(key) ?? EMPTY_QUESTION_DRAFT;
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
  if (!hasContent(next)) store.delete(key, false);
  else store.set(key, next);
}

function clearQuestionDraft(hubId: string | null, sessionId: string, requestId: string): void {
  store.delete(draftKey(hubId, sessionId, requestId), true);
}

function matchesPrefix(key: string, hub: string, sessionId?: string): boolean {
  try {
    const parsed: unknown = JSON.parse(key);
    return (
      Array.isArray(parsed) &&
      parsed[0] === hub &&
      (sessionId === undefined || parsed[1] === sessionId)
    );
  } catch {
    return false;
  }
}

export function clearQuestionDraftsForSession(hubId: string | null, sessionId: string): void {
  if (!sessionId) return;
  store.deleteWhere((key) => matchesPrefix(key, hubId ?? "", sessionId), true);
}

export function clearQuestionDraftsForHub(hubId: string | null): void {
  if (!hubId) return;
  store.deleteWhere((key) => matchesPrefix(key, hubId), true);
}

export const resetQuestionDraftsForTest = (): void => store.resetForTest();

export function useQuestionDraft(
  hubId: string | null,
  sessionId: string,
  requestId: string,
): [QuestionDraftValue, (patch: Partial<QuestionDraftValue>) => void, () => void] {
  const key = draftKey(hubId, sessionId, requestId);
  const value = useSyncExternalStore(
    store.subscribe,
    () => store.getCached(key) ?? EMPTY_QUESTION_DRAFT,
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
