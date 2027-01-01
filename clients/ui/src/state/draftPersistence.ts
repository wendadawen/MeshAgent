// 按 Hub 分桶的草稿文本持久化：仅存文字、有容量/条目上限、多窗增量合并与配额降级。

import { sliceUtf16Safe } from "../lib/format";
import { isSafeKey, nullRecord } from "../lib/utils";
import {
  createBoundedRecordStore,
  parseLocalRecord,
  sanitizeUpdatedAt,
  type TimedEntry,
} from "./boundedStorage";

const DRAFTS_STORAGE_KEY = "meshagent:drafts:v1";
const PERSIST_DEBOUNCE_MS = 150;
const MAX_PERSISTED_HUBS = 10;
const MAX_PERSISTED_SESSIONS_PER_HUB = 30;
const MAX_PERSISTED_TEXT_CHARS = 64_000;
const MAX_PERSISTED_TOTAL_CHARS = 400_000;

interface PersistedDraftEntry {
  text: string;
  updatedAt: number;
}
type PersistedHubBuckets = Record<string, Record<string, PersistedDraftEntry>>;

const entryKey = (hub: string, sid: string) => JSON.stringify([hub, sid]);

function parseKey(key: string): [string, string] | null {
  try {
    const parsed: unknown = JSON.parse(key);
    if (
      Array.isArray(parsed) &&
      parsed.length === 2 &&
      typeof parsed[0] === "string" &&
      typeof parsed[1] === "string" &&
      isSafeKey(parsed[0]) &&
      isSafeKey(parsed[1])
    ) {
      return [parsed[0], parsed[1]];
    }
  } catch {
    // 忽略损坏键
  }
  return null;
}

function parseRaw(raw: string | null): Map<string, TimedEntry<string>> {
  const out = new Map<string, TimedEntry<string>>();
  const parsed = parseLocalRecord(raw);
  if (!parsed) return out;
  for (const [hub, sessions] of Object.entries(parsed)) {
    if (!isSafeKey(hub) || !sessions || typeof sessions !== "object" || Array.isArray(sessions)) {
      continue;
    }
    for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
      if (!isSafeKey(sid) || !entry || typeof entry !== "object" || Array.isArray(entry)) continue;
      const e = entry as Record<string, unknown>;
      if (typeof e.text !== "string" || e.text.length === 0) continue;
      const text = sliceUtf16Safe(e.text, MAX_PERSISTED_TEXT_CHARS);
      if (!text) continue;
      out.set(entryKey(hub, sid), { value: text, updatedAt: sanitizeUpdatedAt(e.updatedAt) });
    }
  }
  return out;
}

function serialize(map: Map<string, TimedEntry<string>>): PersistedHubBuckets | null {
  const buckets = nullRecord<Record<string, PersistedDraftEntry>>();
  for (const [key, entry] of map) {
    const pair = parseKey(key);
    if (!pair) continue;
    const [hub, sid] = pair;
    const bucket = buckets[hub] ?? (buckets[hub] = nullRecord<PersistedDraftEntry>());
    bucket[sid] = { text: entry.value, updatedAt: entry.updatedAt };
  }
  return Object.keys(buckets).length > 0 ? buckets : null;
}

function prune(map: Map<string, TimedEntry<string>>, priorityKey?: string): void {
  const byHub = new Map<string, Array<{ key: string; entry: TimedEntry<string> }>>();
  for (const [key, entry] of map) {
    const pair = parseKey(key);
    if (!pair) {
      map.delete(key);
      continue;
    }
    const list = byHub.get(pair[0]) ?? [];
    list.push({ key, entry });
    byHub.set(pair[0], list);
  }
  const hubStats: Array<{ hub: string; latest: number; keys: string[] }> = [];
  for (const [hub, list] of byHub) {
    list.sort((a, b) => {
      const ap = a.key === priorityKey ? 1 : 0;
      const bp = b.key === priorityKey ? 1 : 0;
      if (ap !== bp) return bp - ap;
      return b.entry.updatedAt - a.entry.updatedAt;
    });
    for (const drop of list.slice(MAX_PERSISTED_SESSIONS_PER_HUB)) map.delete(drop.key);
    const kept = list.slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
    hubStats.push({
      hub,
      latest: kept[0]?.entry.updatedAt ?? 0,
      keys: kept.map((item) => item.key),
    });
  }
  if (hubStats.length > MAX_PERSISTED_HUBS) {
    hubStats.sort((a, b) => b.latest - a.latest);
    for (const drop of hubStats.slice(MAX_PERSISTED_HUBS)) {
      for (const k of drop.keys) map.delete(k);
    }
  }
  let total = 0;
  const all: Array<{ key: string; updatedAt: number; len: number; protected: boolean }> = [];
  for (const [key, entry] of map) {
    total += entry.value.length;
    all.push({
      key,
      updatedAt: entry.updatedAt,
      len: entry.value.length,
      protected: key === priorityKey,
    });
  }
  if (total > MAX_PERSISTED_TOTAL_CHARS) {
    all.sort((a, b) =>
      a.protected !== b.protected ? (a.protected ? 1 : -1) : a.updatedAt - b.updatedAt,
    );
    for (const item of all) {
      if (total <= MAX_PERSISTED_TOTAL_CHARS) break;
      map.delete(item.key);
      total -= item.len;
    }
  }
}

const store = createBoundedRecordStore<string>({
  storageKey: DRAFTS_STORAGE_KEY,
  debounceMs: PERSIST_DEBOUNCE_MS,
  leadingFlush: true,
  parseRaw,
  serialize,
  prune,
  shrinkSingle(value, attempt) {
    const limit = Math.floor(value.length / 2 ** attempt);
    if (limit < 1) return null;
    const safe = sliceUtf16Safe(value, limit);
    return safe.length > 0 ? safe : null;
  },
});

/** 订阅跨标签页草稿变更（供已挂载输入框同步外部修改或清空）。 */
export const subscribePersistedDrafts = (fn: () => void): (() => void) => store.subscribe(fn);

/** 立即刷空防抖合并队列，将最新内存镜像写入 localStorage；无本窗脏变更时直接返回，绝不复活他窗已删草稿。 */
export const flushPersistedDrafts = (): void => store.flush();

export function persistHubDraft(hubId: string | null, sessionId: string, text: string): void {
  if (!hubId || !sessionId || !isSafeKey(hubId) || !isSafeKey(sessionId)) return;
  const key = entryKey(hubId, sessionId);
  if (!text) {
    store.delete(key, false);
    return;
  }
  const safeText = sliceUtf16Safe(text, MAX_PERSISTED_TEXT_CHARS);
  if (!safeText) return;
  store.set(key, safeText);
}

export function loadPersistedHubDraft(hubId: string | null, sessionId: string): string {
  if (!hubId || !sessionId || !isSafeKey(hubId) || !isSafeKey(sessionId)) return "";
  return store.get(entryKey(hubId, sessionId)) ?? "";
}

export function clearPersistedDraftsForHub(hubId: string): void {
  if (!hubId || !isSafeKey(hubId)) return;
  store.deleteWhere((key) => parseKey(key)?.[0] === hubId, true);
}

/** 仅供测试清理内存脏态与持久化存储，避免用例间残留未刷盘草稿串扰。 */
export const resetPersistedDraftsForTest = (): void => store.resetForTest();
