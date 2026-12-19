// 按 Hub 分桶的草稿文本持久化：仅存文字、有容量/条目上限、外部并发改写按 updatedAt 合并与异常降级。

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
const pendingDeletes = new Map<string, number>();
let unloadBound = false;

const delKey = (hub: string, sid: string) => `${hub}\0${sid}`;

function safeGetStorage(): string | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage.getItem(DRAFTS_STORAGE_KEY);
  } catch {
    return null;
  }
}

function parsePersistedBuckets(raw: string | null): PersistedHubBuckets {
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") return {};
    const out: PersistedHubBuckets = {};
    for (const [hub, sessions] of Object.entries(parsed as Record<string, unknown>)) {
      if (!sessions || typeof sessions !== "object") continue;
      const bucket: Record<string, PersistedDraftEntry> = {};
      for (const [sid, entry] of Object.entries(sessions as Record<string, unknown>)) {
        if (!entry || typeof entry !== "object") continue;
        const e = entry as Record<string, unknown>;
        if (typeof e.text === "string" && e.text.length > 0) {
          bucket[sid] = {
            text: e.text.slice(0, MAX_PERSISTED_TEXT_CHARS),
            updatedAt: typeof e.updatedAt === "number" ? e.updatedAt : 0,
          };
        }
      }
      if (Object.keys(bucket).length > 0) out[hub] = bucket;
    }
    return out;
  } catch {
    return {};
  }
}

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
      const extE = extB[sid];
      const locE = locB[sid];
      const delTs = pendingDeletes.get(delKey(hub, sid));
      if (extE && locE) merged[sid] = locE.updatedAt >= extE.updatedAt ? locE : extE;
      else if (locE) merged[sid] = locE;
      else if (extE && (delTs === undefined || extE.updatedAt > delTs)) merged[sid] = extE;
    }
    if (Object.keys(merged).length > 0) out[hub] = merged;
  }
  return out;
}

function getPersistedBuckets(): PersistedHubBuckets {
  const raw = safeGetStorage();
  if (cachedBuckets !== null && raw === lastRawStorage) return cachedBuckets;
  const external = parsePersistedBuckets(raw);
  // 外部改写 storage 且本地有未落盘写入时按 updatedAt 合并，避免吞掉新草稿；外部清空（raw===null）直接重置镜像。
  if (cachedBuckets !== null && dirtyPersist && raw !== null) {
    cachedBuckets = mergePersistedBuckets(external, cachedBuckets);
  } else {
    if (persistTimer !== null) {
      clearTimeout(persistTimer);
      persistTimer = null;
    }
    dirtyPersist = false;
    pendingDeletes.clear();
    cachedBuckets = external;
  }
  lastRawStorage = raw;
  return cachedBuckets;
}

function pruneBuckets(buckets: PersistedHubBuckets): PersistedHubBuckets {
  const hubStats: Array<{ hub: string; latest: number }> = [];
  for (const [hub, sessions] of Object.entries(buckets)) {
    const entries = Object.entries(sessions).sort((a, b) => b[1].updatedAt - a[1].updatedAt);
    const kept = entries.slice(0, MAX_PERSISTED_SESSIONS_PER_HUB);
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
  let total = 0;
  const all: Array<{ hub: string; sid: string; updatedAt: number; len: number }> = [];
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

function writePersistedBuckets(buckets: PersistedHubBuckets): void {
  if (typeof window === "undefined") return;
  try {
    const pruned = pruneBuckets(buckets);
    cachedBuckets = pruned;
    if (Object.keys(pruned).length === 0) {
      window.localStorage.removeItem(DRAFTS_STORAGE_KEY);
      lastRawStorage = null;
    } else {
      const serialized = JSON.stringify(pruned);
      window.localStorage.setItem(DRAFTS_STORAGE_KEY, serialized);
      lastRawStorage = serialized;
    }
    dirtyPersist = false;
    pendingDeletes.clear();
    lastFlushAt = Date.now();
  } catch {
    // 浏览器配额超限或隐私模式禁写时保留 dirtyPersist 与内存镜像，防止下次读取用旧 storage 覆盖丢草稿。
  }
}

/** 立即刷空防抖合并队列，将最新内存镜像写入 localStorage；若外部改写则按 updatedAt 合并后再落盘。 */
export function flushPersistedDrafts(): void {
  if (persistTimer !== null) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  if (!cachedBuckets) return;
  const raw = safeGetStorage();
  if (raw !== lastRawStorage) {
    if (raw === null) {
      cachedBuckets = null;
      lastRawStorage = null;
      dirtyPersist = false;
      pendingDeletes.clear();
      return;
    }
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
  // 首写或超过节流间隔时立即前缘落盘，窗口内连写合并为单次尾缘整包序列化。
  if (
    persistTimer === null &&
    (lastRawStorage === null || now - lastFlushAt >= PERSIST_DEBOUNCE_MS)
  ) {
    if (cachedBuckets) writePersistedBuckets(cachedBuckets);
    return;
  }
  if (persistTimer !== null) clearTimeout(persistTimer);
  persistTimer = setTimeout(() => {
    persistTimer = null;
    flushPersistedDrafts();
  }, PERSIST_DEBOUNCE_MS);
}

/** 按 Hub 持久化单条会话文字草稿（内存镜像立即可读，防抖合并整包落盘）；空文本清理对应条目。 */
export function persistHubDraft(hubId: string | null, sessionId: string, text: string): void {
  if (!hubId || !sessionId) return;
  const buckets = getPersistedBuckets();
  if (!text) {
    const bucket = buckets[hubId];
    if (!bucket || !(sessionId in bucket)) return;
    delete bucket[sessionId];
    if (Object.keys(bucket).length === 0) delete buckets[hubId];
    pendingDeletes.set(delKey(hubId, sessionId), Date.now());
    dirtyPersist = true;
    schedulePersistFlush();
    return;
  }
  const bucket = buckets[hubId] ?? {};
  bucket[sessionId] = {
    text: text.slice(0, MAX_PERSISTED_TEXT_CHARS),
    updatedAt: Date.now(),
  };
  buckets[hubId] = bucket;
  pendingDeletes.delete(delKey(hubId, sessionId));
  dirtyPersist = true;
  schedulePersistFlush();
}

/** 读取指定 Hub + 会话的已持久化文字草稿（缺失或异常返回空串）。 */
export function loadPersistedHubDraft(hubId: string | null, sessionId: string): string {
  if (!hubId || !sessionId) return "";
  return getPersistedBuckets()[hubId]?.[sessionId]?.text ?? "";
}

/** 清理指定 Hub 的全部持久化草稿分桶并立即同步落盘，防删除后刷新复活。 */
export function clearPersistedDraftsForHub(hubId: string): void {
  if (!hubId) return;
  const buckets = getPersistedBuckets();
  if (!(hubId in buckets)) return;
  if (persistTimer !== null) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  delete buckets[hubId];
  writePersistedBuckets(buckets);
}
