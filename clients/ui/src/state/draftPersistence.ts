// 按 Hub 分桶的草稿文本持久化：仅存文字、有容量/条目上限、多窗增量合并与配额降级。

import { sliceUtf16Safe } from "../lib/format";
import {
  parseLocalRecord,
  readLocalRawResult,
  removeLocalRaw,
  writeLocalJson,
} from "./boundedStorage";

const DRAFTS_STORAGE_KEY = "meshagent:drafts:v1";
const PERSIST_DEBOUNCE_MS = 150;
const MAX_PERSISTED_HUBS = 10;
const MAX_PERSISTED_SESSIONS_PER_HUB = 30;
const MAX_PERSISTED_TEXT_CHARS = 64_000;
const MAX_PERSISTED_TOTAL_CHARS = 400_000;
const MAX_FUTURE_SKEW_MS = 86_400_000;

interface PersistedDraftEntry {
  text: string;
  updatedAt: number;
}
type PersistedHubBuckets = Record<string, Record<string, PersistedDraftEntry>>;

const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);
const nullRecord = <T>(): Record<string, T> => Object.create(null) as Record<string, T>;

let cachedBuckets: PersistedHubBuckets | null = null;
let lastRawStorage: string | null = null;
let lastFlushAt = 0;
let persistTimer: ReturnType<typeof setTimeout> | null = null;
let dirtyPersist = false;
let priorityPersistKey: string | undefined;
const dirtyWrites = new Set<string>();
const pendingDeletes = new Map<string, number>();
const listeners = new Set<() => void>();
let unloadBound = false;
let storageBound = false;

const delKey = (hub: string, sid: string) => JSON.stringify([hub, sid]);
const sanitizeUpdatedAt = (raw: unknown): number => {
  if (typeof raw !== "number" || !Number.isFinite(raw) || raw < 0) return 0;
  return raw <= Date.now() + MAX_FUTURE_SKEW_MS ? raw : 0;
};
const emit = () => listeners.forEach((fn) => fn());

/** 订阅跨标签页草稿变更（供已挂载输入框同步外部修改或清空）。 */
export function subscribePersistedDrafts(fn: () => void): () => void {
  ensureWindowListeners();
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

function clearTimer(): void {
  if (persistTimer === null) return;
  clearTimeout(persistTimer);
  persistTimer = null;
}

function ensureWindowListeners(): void {
  if (typeof window === "undefined") return;
  if (!unloadBound) {
    unloadBound = true;
    const onUnload = () => flushPersistedDrafts();
    window.addEventListener("pagehide", onUnload);
    window.addEventListener("beforeunload", onUnload);
  }
  if (!storageBound) {
    storageBound = true;
    window.addEventListener("storage", (event: StorageEvent) => {
      if (event.key !== null && event.key !== DRAFTS_STORAGE_KEY) return;
      const before = lastRawStorage;
      getPersistedBuckets();
      if (lastRawStorage !== before) emit();
    });
  }
}

function parsePersistedBuckets(raw: string | null): PersistedHubBuckets {
  const parsed = parseLocalRecord(raw);
  if (!parsed) return nullRecord<Record<string, PersistedDraftEntry>>();
  const out = nullRecord<Record<string, PersistedDraftEntry>>();
  for (const [hub, sessions] of Object.entries(parsed)) {
    if (!isSafeKey(hub) || !sessions || typeof sessions !== "object" || Array.isArray(sessions)) {
      continue;
    }
    const bucket = nullRecord<PersistedDraftEntry>();
    for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
      if (!isSafeKey(sid) || !entry || typeof entry !== "object" || Array.isArray(entry)) continue;
      const e = entry as Record<string, unknown>;
      if (typeof e.text === "string" && e.text.length > 0) {
        const text = sliceUtf16Safe(e.text, MAX_PERSISTED_TEXT_CHARS);
        if (!text) continue;
        // 拒绝 JSON 溢出数（Infinity/NaN/负数/远未来时间戳），防止覆写最新草稿或阻断 LRU 淘汰。
        const updatedAt = sanitizeUpdatedAt(e.updatedAt);
        bucket[sid] = { text, updatedAt };
      }
    }
    if (Object.keys(bucket).length > 0) out[hub] = bucket;
  }
  return out;
}

/** 仅对本窗未落盘的 dirtyWrites 执行本地覆盖，且若上一份磁盘快照已存在而外部明确删掉了该键则不复活旧草稿。 */
function mergePersistedBuckets(
  external: PersistedHubBuckets,
  local: PersistedHubBuckets,
  prevDisk: PersistedHubBuckets,
): PersistedHubBuckets {
  const out = nullRecord<Record<string, PersistedDraftEntry>>();
  for (const hub of new Set([...Object.keys(external), ...Object.keys(local)])) {
    if (!isSafeKey(hub)) continue;
    const extB = external[hub];
    const locB = local[hub];
    const prevB = prevDisk[hub];
    const merged = nullRecord<PersistedDraftEntry>();
    const sids = new Set([...Object.keys(extB ?? {}), ...Object.keys(locB ?? {})]);
    for (const sid of sids) {
      if (!isSafeKey(sid)) continue;
      const key = delKey(hub, sid);
      const extE = extB?.[sid];
      const locE = locB?.[sid];
      const prevE = prevB?.[sid];
      const delTs = pendingDeletes.get(key);
      if (dirtyWrites.has(key) && locE) {
        if (!extE && prevE) {
          // 磁盘先前存在该草稿、而外部快照现已将其移除（如另一标签页已发送或清空），不凭旧防抖写复活。
          dirtyWrites.delete(key);
          continue;
        }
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
  ensureWindowListeners();
  const read = readLocalRawResult(DRAFTS_STORAGE_KEY);
  // 瞬态读取异常（如 SecurityError）绝不能折叠为 null 清空内存草稿。
  if (!read.ok) {
    return (cachedBuckets ??= nullRecord<Record<string, PersistedDraftEntry>>());
  }
  const raw = read.value;
  if (cachedBuckets !== null && raw === lastRawStorage) return cachedBuckets;
  const external = parsePersistedBuckets(raw);
  if (cachedBuckets !== null && dirtyPersist) {
    // 外部删除或清空键（raw === null）时按 {} 与本地未落盘编辑合并，仅保住本窗新建未上盘的 dirtyWrites。
    cachedBuckets = mergePersistedBuckets(
      external,
      cachedBuckets,
      parsePersistedBuckets(lastRawStorage),
    );
    if (raw === null && dirtyWrites.size === 0) {
      // 存储已为空且本窗仅剩待删标记时无需再刷盘，同步归零防抖基线避免单测清库后残留脏态。
      clearTimer();
      dirtyPersist = false;
      pendingDeletes.clear();
      priorityPersistKey = undefined;
      lastFlushAt = 0;
    }
  } else {
    clearTimer();
    dirtyPersist = false;
    dirtyWrites.clear();
    pendingDeletes.clear();
    priorityPersistKey = undefined;
    if (raw === null) lastFlushAt = 0;
    cachedBuckets = external;
  }
  lastRawStorage = raw;
  return cachedBuckets;
}

function pruneBuckets(buckets: PersistedHubBuckets, priorityKey?: string): PersistedHubBuckets {
  const hubStats: Array<{ hub: string; latest: number }> = [];
  let total = 0;
  const all: Array<{
    hub: string;
    sid: string;
    updatedAt: number;
    len: number;
    protected: boolean;
  }> = [];
  for (const [hub, sessions] of Object.entries(buckets)) {
    const kept = Object.entries(sessions)
      .sort((a, b) => {
        const ap = priorityKey && delKey(hub, a[0]) === priorityKey ? 1 : 0;
        const bp = priorityKey && delKey(hub, b[0]) === priorityKey ? 1 : 0;
        if (ap !== bp) return bp - ap;
        return b[1].updatedAt - a[1].updatedAt;
      })
      .slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
    if (kept.length === 0) {
      delete buckets[hub];
      continue;
    }
    const nextBucket = nullRecord<PersistedDraftEntry>();
    for (const [sid, entry] of kept) nextBucket[sid] = entry;
    buckets[hub] = nextBucket;
    hubStats.push({ hub, latest: kept[0]?.[1].updatedAt ?? 0 });
  }
  if (hubStats.length > MAX_PERSISTED_HUBS) {
    hubStats.sort((a, b) => b.latest - a.latest);
    for (const drop of hubStats.slice(MAX_PERSISTED_HUBS)) delete buckets[drop.hub];
  }
  for (const [hub, sessions] of Object.entries(buckets)) {
    for (const [sid, entry] of Object.entries(sessions)) {
      total += entry.text.length;
      all.push({
        hub,
        sid,
        updatedAt: entry.updatedAt,
        len: entry.text.length,
        protected: Boolean(priorityKey && delKey(hub, sid) === priorityKey),
      });
    }
  }
  if (total > MAX_PERSISTED_TOTAL_CHARS) {
    all.sort((a, b) => {
      if (a.protected !== b.protected) return a.protected ? 1 : -1;
      return a.updatedAt - b.updatedAt;
    });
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

function dropOldestDraft(buckets: PersistedHubBuckets, priorityKey?: string): boolean {
  let oldest: { hub: string; sid: string; updatedAt: number } | null = null;
  for (const [hub, sessions] of Object.entries(buckets)) {
    for (const [sid, entry] of Object.entries(sessions)) {
      // 配额淘汰保护刚编辑的草稿，同毫秒时间戳下绝不误清当前输入。
      if (priorityKey && delKey(hub, sid) === priorityKey) continue;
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

function writePersistedBuckets(buckets: PersistedHubBuckets, priorityKey?: string): void {
  const pruned = pruneBuckets(buckets, priorityKey);
  cachedBuckets = pruned;
  let written = writeLocalJson(
    DRAFTS_STORAGE_KEY,
    Object.keys(pruned).length === 0 ? null : pruned,
  );
  let degraded = false;
  if (written === false && countDrafts(pruned) > 0) {
    // 写盘失败（常见于配额不足）时仅在落盘副本上淘汰旧草稿/折半截断，绝不反向覆写活内存中的草稿。
    const shrink = nullRecord<Record<string, PersistedDraftEntry>>();
    for (const [hub, sessions] of Object.entries(pruned)) {
      shrink[hub] = Object.assign(nullRecord<PersistedDraftEntry>(), sessions);
    }
    while (countDrafts(shrink) > 1 && dropOldestDraft(shrink, priorityKey)) {
      written = writeLocalJson(DRAFTS_STORAGE_KEY, shrink);
      if (written !== false) {
        degraded = true;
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
            degraded = true;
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
  if (degraded) return;
  dirtyPersist = false;
  dirtyWrites.clear();
  pendingDeletes.clear();
  priorityPersistKey = undefined;
}

/** 立即刷空防抖合并队列，将最新内存镜像写入 localStorage；无本窗脏变更时直接返回，绝不复活他窗已删草稿。 */
export function flushPersistedDrafts(): void {
  clearTimer();
  if (!dirtyPersist || !cachedBuckets) return;
  const read = readLocalRawResult(DRAFTS_STORAGE_KEY);
  if (read.ok && read.value !== lastRawStorage) {
    cachedBuckets = mergePersistedBuckets(
      parsePersistedBuckets(read.value),
      cachedBuckets,
      parsePersistedBuckets(lastRawStorage),
    );
    lastRawStorage = read.value;
  }
  writePersistedBuckets(cachedBuckets, priorityPersistKey);
}

function schedulePersistFlush(): void {
  if (typeof window === "undefined") return;
  ensureWindowListeners();
  const now = Date.now();
  const elapsed = now >= lastFlushAt ? now - lastFlushAt : PERSIST_DEBOUNCE_MS;
  if (persistTimer === null && (lastFlushAt === 0 || elapsed >= PERSIST_DEBOUNCE_MS)) {
    if (cachedBuckets) writePersistedBuckets(cachedBuckets, priorityPersistKey);
    return;
  }
  clearTimer();
  persistTimer = setTimeout(() => {
    persistTimer = null;
    flushPersistedDrafts();
  }, PERSIST_DEBOUNCE_MS);
}

export function persistHubDraft(hubId: string | null, sessionId: string, text: string): void {
  if (!hubId || !sessionId || !isSafeKey(hubId) || !isSafeKey(sessionId)) return;
  const buckets = getPersistedBuckets();
  const key = delKey(hubId, sessionId);
  if (!text) {
    const bucket = buckets[hubId];
    if (!bucket || !(sessionId in bucket)) return;
    delete bucket[sessionId];
    if (Object.keys(bucket).length === 0) delete buckets[hubId];
    dirtyWrites.delete(key);
    pendingDeletes.set(key, Date.now());
    if (priorityPersistKey === key) priorityPersistKey = undefined;
  } else {
    const safeText = sliceUtf16Safe(text, MAX_PERSISTED_TEXT_CHARS);
    if (!safeText) return;
    const bucket = buckets[hubId] ?? nullRecord<PersistedDraftEntry>();
    bucket[sessionId] = {
      text: safeText,
      updatedAt: Date.now(),
    };
    buckets[hubId] = bucket;
    dirtyWrites.add(key);
    pendingDeletes.delete(key);
    priorityPersistKey = key;
  }
  dirtyPersist = true;
  schedulePersistFlush();
}

export function loadPersistedHubDraft(hubId: string | null, sessionId: string): string {
  if (!hubId || !sessionId || !isSafeKey(hubId) || !isSafeKey(sessionId)) return "";
  return getPersistedBuckets()[hubId]?.[sessionId]?.text ?? "";
}

export function clearPersistedDraftsForHub(hubId: string): void {
  if (!hubId || !isSafeKey(hubId)) return;
  const buckets = getPersistedBuckets();
  const existing = buckets[hubId];
  if (!existing) return;
  clearTimer();
  const now = Date.now();
  for (const sid of Object.keys(existing)) {
    const key = delKey(hubId, sid);
    dirtyWrites.delete(key);
    pendingDeletes.set(key, now);
    if (priorityPersistKey === key) priorityPersistKey = undefined;
  }
  delete buckets[hubId];
  dirtyPersist = true;
  writePersistedBuckets(buckets, priorityPersistKey);
}

/** 仅供测试清理内存脏态与持久化存储，避免用例间残留未刷盘草稿串扰。 */
export function resetPersistedDraftsForTest(): void {
  clearTimer();
  cachedBuckets = null;
  lastRawStorage = null;
  lastFlushAt = 0;
  dirtyPersist = false;
  priorityPersistKey = undefined;
  dirtyWrites.clear();
  pendingDeletes.clear();
  removeLocalRaw(DRAFTS_STORAGE_KEY);
}
