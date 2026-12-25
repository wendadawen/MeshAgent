// 按 Hub 分桶的草稿文本持久化：仅存文字、有容量/条目上限、多窗增量合并与配额降级。

import { sliceUtf16Safe } from "../lib/format";
import { parseLocalRecord, readLocalRaw, removeLocalRaw, writeLocalJson } from "./boundedStorage";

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

let cachedBuckets: PersistedHubBuckets | null = null;
let lastRawStorage: string | null = null;
let lastFlushAt = 0;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let dirtyPersist = false;
const dirtyWrites = new Set<string>();
const pendingDeletes = new Map<string, number>();
let unloadBound = false;

const delKey = (hub: string, sid: string) => `${hub}\0${sid}`;

function clearTimer(): void {
  if (persistTimer === null) return;
  clearTimeout(persistTimer);
  persistTimer = null;
}

function parsePersistedBuckets(raw: string | null): PersistedHubBuckets {
  const parsed = parseLocalRecord(raw);
  if (!parsed) return {};
  const out: PersistedHubBuckets = {};
  for (const [hub, sessions] of Object.entries(parsed)) {
    if (!sessions || typeof sessions !== "object") continue;
    const bucket: Record<string, PersistedDraftEntry> = {};
    for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
      if (!entry || typeof entry !== "object") continue;
      const e = entry as Record<string, unknown>;
      if (typeof e.text === "string" && e.text.length > 0) {
        bucket[sid] = {
          text: sliceUtf16Safe(e.text, MAX_PERSISTED_TEXT_CHARS),
          updatedAt: typeof e.updatedAt === "number" ? e.updatedAt : 0,
        };
      }
    }
    if (Object.keys(bucket).length > 0) out[hub] = bucket;
  }
  return out;
}

/** 仅对本窗未落盘的 dirtyWrites 执行本地覆盖，绝不复活其他窗口已删除的干净草稿。 */
function mergePersistedBuckets(
  external: PersistedHubBuckets,
  local: PersistedHubBuckets,
): PersistedHubBuckets {
  const out: PersistedHubBuckets = {};
  for (const hub of new Set([...Object.keys(external), ...Object.keys(local)])) {
    const extB = external[hub] ?? {};
    const locB = local[hub] ?? {};
    const merged: Record<string, PersistedDraftEntry> = {};
    for (const sid of new Set([...Object.keys(extB), ...Object.keys(locB)])) {
      const key = delKey(hub, sid);
      const extE = extB[sid];
      const locE = locB[sid];
      const delTs = pendingDeletes.get(key);
      if (dirtyWrites.has(key) && locE) {
        merged[sid] = !extE || locE.updatedAt >= extE.updatedAt ? locE : extE;
      } else if (extE && (delTs === undefined || extE.updatedAt > delTs)) {
        merged[sid] = extE;
      }
    }
    if (Object.keys(merged).length > 0) out[hub] = merged;
  }
  return out;
}

function getPersistedBuckets(): PersistedHubBuckets {
  const raw = readLocalRaw(DRAFTS_STORAGE_KEY);
  if (cachedBuckets !== null && raw === lastRawStorage) return cachedBuckets;
  const external = parsePersistedBuckets(raw);
  if (cachedBuckets !== null && dirtyPersist) {
    // 外部删除或清空键（raw === null）时按 {} 与本地未落盘编辑合并，仅保住本窗 dirtyWrites。
    cachedBuckets = mergePersistedBuckets(external, cachedBuckets);
    if (raw === null && dirtyWrites.size === 0) {
      // 存储已为空且本窗仅剩待删标记时无需再刷盘，同步归零防抖基线避免单测清库后残留脏态。
      clearTimer();
      dirtyPersist = false;
      pendingDeletes.clear();
      lastFlushAt = 0;
    }
  } else {
    clearTimer();
    dirtyPersist = false;
    dirtyWrites.clear();
    pendingDeletes.clear();
    if (raw === null) lastFlushAt = 0;
    cachedBuckets = external;
  }
  lastRawStorage = raw;
  return cachedBuckets;
}

function pruneBuckets(buckets: PersistedHubBuckets): PersistedHubBuckets {
  const hubStats: Array<{ hub: string; latest: number }> = [];
  let total = 0;
  const all: Array<{ hub: string; sid: string; updatedAt: number; len: number }> = [];
  for (const [hub, sessions] of Object.entries(buckets)) {
    const kept = Object.entries(sessions)
      .sort((a, b) => b[1].updatedAt - a[1].updatedAt)
      .slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
    if (kept.length === 0) {
      delete buckets[hub];
      continue;
    }
    buckets[hub] = Object.fromEntries(kept);
    hubStats.push({ hub, latest: kept[0]?.[1].updatedAt ?? 0 });
  }
  if (hubStats.length > MAX_PERSISTED_HUBS) {
    hubStats.sort((a, b) => b.latest - a.latest);
    for (const drop of hubStats.slice(MAX_PERSISTED_HUBS)) delete buckets[drop.hub];
  }
  for (const [hub, sessions] of Object.entries(buckets)) {
    for (const [sid, entry] of Object.entries(sessions)) {
      total += entry.text.length;
      all.push({ hub, sid, updatedAt: entry.updatedAt, len: entry.text.length });
    }
  }
  if (total > MAX_PERSISTED_TOTAL_CHARS) {
    all.sort((a, b) => a.updatedAt - b.updatedAt);
    for (const item of all) {
      if (total <= MAX_PERSISTED_TOTAL_CHARS) break;
      const bucket = buckets[item.hub];
      if (!bucket) continue;
      delete bucket[item.sid];
      total -= item.len;
      if (Object.keys(bucket).length === 0) delete buckets[item.hub];
    }
  }
  return buckets;
}

function countDrafts(buckets: PersistedHubBuckets): number {
  let count = 0;
  for (const sessions of Object.values(buckets)) count += Object.keys(sessions).length;
  return count;
}

function dropOldestDraft(buckets: PersistedHubBuckets): boolean {
  let oldest: { hub: string; sid: string; updatedAt: number } | null = null;
  for (const [hub, sessions] of Object.entries(buckets)) {
    for (const [sid, entry] of Object.entries(sessions)) {
      if (!oldest || entry.updatedAt < oldest.updatedAt) {
        oldest = { hub, sid, updatedAt: entry.updatedAt };
      }
    }
  }
  if (!oldest) return false;
  const bucket = buckets[oldest.hub];
  if (!bucket) return false;
  delete bucket[oldest.sid];
  if (Object.keys(bucket).length === 0) delete buckets[oldest.hub];
  return true;
}

function writePersistedBuckets(buckets: PersistedHubBuckets): void {
  const pruned = pruneBuckets(buckets);
  cachedBuckets = pruned;
  let written = writeLocalJson(
    DRAFTS_STORAGE_KEY,
    Object.keys(pruned).length === 0 ? null : pruned,
  );
  if (written === false && countDrafts(pruned) > 0) {
    // 写盘失败（常见于配额不足）时在副本上按 updatedAt 由旧到新淘汰旧草稿并重试，尽量保住最新输入。
    const shrink: PersistedHubBuckets = {};
    for (const [hub, sessions] of Object.entries(pruned)) shrink[hub] = { ...sessions };
    while (countDrafts(shrink) > 1 && dropOldestDraft(shrink)) {
      written = writeLocalJson(DRAFTS_STORAGE_KEY, shrink);
      if (written !== false) {
        cachedBuckets = shrink;
        break;
      }
    }
    // 仅剩 1 条仍超配额时逐步折半截断文本重试，尽量保住前缀内容而非整条丢失。
    if (written === false && countDrafts(shrink) === 1) {
      const hub = Object.keys(shrink)[0];
      const sid = hub ? Object.keys(shrink[hub]!)[0] : undefined;
      const entry = hub && sid ? shrink[hub]![sid] : undefined;
      if (hub && sid && entry) {
        let limit = Math.floor(entry.text.length / 2);
        while (limit >= 1) {
          const safeText = sliceUtf16Safe(entry.text, limit);
          if (!safeText) break;
          shrink[hub]![sid] = { ...entry, text: safeText };
          written = writeLocalJson(DRAFTS_STORAGE_KEY, shrink);
          if (written !== false) {
            cachedBuckets = shrink;
            break;
          }
          limit = Math.floor(limit / 2);
        }
      }
    }
  }
  // 无论写盘成功与否均刷新 lastFlushAt，避免配额不足时退化为每次按键同步重试去防抖。
  lastFlushAt = Date.now();
  if (written === false) return;
  lastRawStorage = written;
  dirtyPersist = false;
  dirtyWrites.clear();
  pendingDeletes.clear();
}

/** 立即刷空防抖合并队列，将最新内存镜像写入 localStorage；无本窗脏变更时直接返回，绝不复活他窗已删草稿。 */
export function flushPersistedDrafts(): void {
  clearTimer();
  if (!dirtyPersist || !cachedBuckets) return;
  const raw = readLocalRaw(DRAFTS_STORAGE_KEY);
  if (raw !== lastRawStorage) {
    cachedBuckets = mergePersistedBuckets(parsePersistedBuckets(raw), cachedBuckets);
    lastRawStorage = raw;
  }
  writePersistedBuckets(cachedBuckets);
}

function schedulePersistFlush(): void {
  if (typeof window === "undefined") return;
  if (!unloadBound) {
    unloadBound = true;
    const onUnload = () => flushPersistedDrafts();
    window.addEventListener("pagehide", onUnload);
    window.addEventListener("beforeunload", onUnload);
  }
  const now = Date.now();
  const elapsed = now >= lastFlushAt ? now - lastFlushAt : PERSIST_DEBOUNCE_MS;
  if (persistTimer === null && (lastFlushAt === 0 || elapsed >= PERSIST_DEBOUNCE_MS)) {
    if (cachedBuckets) writePersistedBuckets(cachedBuckets);
    return;
  }
  clearTimer();
  persistTimer = setTimeout(() => {
    persistTimer = null;
    flushPersistedDrafts();
  }, PERSIST_DEBOUNCE_MS);
}

export function persistHubDraft(hubId: string | null, sessionId: string, text: string): void {
  if (!hubId || !sessionId) return;
  const buckets = getPersistedBuckets();
  const key = delKey(hubId, sessionId);
  if (!text) {
    const bucket = buckets[hubId];
    if (!bucket || !(sessionId in bucket)) return;
    delete bucket[sessionId];
    if (Object.keys(bucket).length === 0) delete buckets[hubId];
    dirtyWrites.delete(key);
    pendingDeletes.set(key, Date.now());
  } else {
    const bucket = buckets[hubId] ?? {};
    bucket[sessionId] = {
      text: sliceUtf16Safe(text, MAX_PERSISTED_TEXT_CHARS),
      updatedAt: Date.now(),
    };
    buckets[hubId] = bucket;
    dirtyWrites.add(key);
    pendingDeletes.delete(key);
  }
  dirtyPersist = true;
  schedulePersistFlush();
}

export function loadPersistedHubDraft(hubId: string | null, sessionId: string): string {
  return hubId && sessionId ? (getPersistedBuckets()[hubId]?.[sessionId]?.text ?? "") : "";
}

export function clearPersistedDraftsForHub(hubId: string): void {
  if (!hubId) return;
  const buckets = getPersistedBuckets();
  const existing = buckets[hubId];
  if (!existing) return;
  clearTimer();
  const now = Date.now();
  for (const sid of Object.keys(existing)) {
    const key = delKey(hubId, sid);
    dirtyWrites.delete(key);
    pendingDeletes.set(key, now);
  }
  delete buckets[hubId];
  dirtyPersist = true;
  writePersistedBuckets(buckets);
}

/** 仅供测试清理内存脏态与持久化存储，避免用例间残留未刷盘草稿串扰。 */
export function resetPersistedDraftsForTest(): void {
  clearTimer();
  cachedBuckets = null;
  lastRawStorage = null;
  lastFlushAt = 0;
  dirtyPersist = false;
  dirtyWrites.clear();
  pendingDeletes.clear();
  removeLocalRaw(DRAFTS_STORAGE_KEY);
}
