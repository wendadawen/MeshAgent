// IndexedDB 分层离线缓存：按 hubId 保存会话列表壳，按 (hubId, sessionId) 保存精简时间线快照。
// 内置 schemaVersion 校验与损坏自愈、有界 LRU 淘汰、体积截断与无 IndexedDB 环境静默降级。

import { cleanId } from "./format";
import type { Entry, ImageAttachment, Part, Session, Timeline, TurnEntry } from "./types";

export const CACHE_DB_NAME = "meshagent-offline-cache";
export const CACHE_SCHEMA_VERSION = 1;

const SHELL_STORE = "shells";
const TIMELINE_STORE = "timelines";

const MAX_SESSIONS_IN_SHELL = 200;
const MAX_TIMELINES_PER_HUB = 16;
const MAX_TOTAL_TIMELINES = 32;
const MAX_TIMELINE_ENTRIES = 60;
const MAX_IMAGE_BASE64_CHARS = 1024;
const MAX_TEXT_CHARS = 8192;
const MAX_SERIALIZED_BYTES = 256 * 1024;

const SHELL_WRITE_DEBOUNCE_MS = 250;
const TIMELINE_WRITE_DEBOUNCE_MS = 350;

export interface HubShellSnapshot {
  schemaVersion: number;
  hubId: string;
  sessions: Session[];
  lastActiveId: string | null;
  updatedAt: number;
}

export interface TimelineSnapshot {
  schemaVersion: number;
  key: string;
  hubId: string;
  sessionId: string;
  timeline: Timeline;
  updatedAt: number;
}

export interface TimelineSnapshotMeta {
  key: string;
  hubId: string;
  sessionId: string;
  updatedAt: number;
}

export interface OfflineCacheBackend {
  readShell(hubId: string): Promise<HubShellSnapshot | null>;
  writeShell(snapshot: HubShellSnapshot): Promise<void>;
  readTimeline(hubId: string, sessionId: string): Promise<TimelineSnapshot | null>;
  writeTimeline(snapshot: TimelineSnapshot): Promise<void>;
  listTimelineMeta(hubId?: string): Promise<TimelineSnapshotMeta[]>;
  deleteTimeline(key: string): Promise<void>;
  deleteHub(hubId: string): Promise<void>;
  clearAll(): Promise<void>;
}

const timelineKey = (hubId: string, sessionId: string) => `${hubId}\0${sessionId}`;

const NOOP_BACKEND: OfflineCacheBackend = {
  readShell: async () => null,
  writeShell: async () => undefined,
  readTimeline: async () => null,
  writeTimeline: async () => undefined,
  listTimelineMeta: async () => [],
  deleteTimeline: async () => undefined,
  deleteHub: async () => undefined,
  clearAll: async () => undefined,
};

function requestToPromise<T>(req: IDBRequest<T>): Promise<T> {
  return new Promise((res, rej) => {
    req.onsuccess = () => res(req.result);
    req.onerror = () => rej(req.error ?? new Error("IndexedDB request failed"));
  });
}

function txDone(tx: IDBTransaction): Promise<void> {
  return new Promise((res, rej) => {
    tx.oncomplete = () => res();
    tx.onerror = () => rej(tx.error ?? new Error("IndexedDB transaction failed"));
    tx.onabort = () => rej(tx.error ?? new Error("IndexedDB transaction aborted"));
  });
}

function deleteDatabase(factory: IDBFactory, name: string): Promise<void> {
  return new Promise((resolve) => {
    try {
      const req = factory.deleteDatabase(name);
      req.onsuccess = req.onerror = req.onblocked = () => resolve();
    } catch {
      resolve();
    }
  });
}

function openIndexedDb(factory: IDBFactory, name: string, version: number): Promise<IDBDatabase> {
  return new Promise((res, rej) => {
    const req = factory.open(name, version);
    req.onupgradeneeded = () => {
      const db = req.result;
      for (const s of Array.from(db.objectStoreNames)) db.deleteObjectStore(s);
      db.createObjectStore(SHELL_STORE, { keyPath: "hubId" });
      const tl = db.createObjectStore(TIMELINE_STORE, { keyPath: "key" });
      tl.createIndex("hubId", "hubId", { unique: false });
      tl.createIndex("updatedAt", "updatedAt", { unique: false });
    };
    req.onsuccess = () => res(req.result);
    req.onerror = () => rej(req.error ?? new Error("IndexedDB open failed"));
    req.onblocked = () => rej(new Error("IndexedDB open blocked"));
  });
}

/** 创建基于浏览器原生 IndexedDB 的后端；异常或版本冲突时自动清库重建一次，失败静默降级。 */
export function createIndexedDbBackend(
  factory?: IDBFactory,
  dbName = CACHE_DB_NAME,
  version = CACHE_SCHEMA_VERSION,
): OfflineCacheBackend {
  const idb = factory ?? (typeof globalThis !== "undefined" ? globalThis.indexedDB : undefined);
  if (!idb) return NOOP_BACKEND;
  let dbPromise: Promise<IDBDatabase | null> | null = null;
  let disabled = false;

  const openOnce = async () => {
    const db = await openIndexedDb(idb, dbName, version);
    db.onversionchange = () => {
      db.close();
      dbPromise = null;
    };
    return db;
  };
  const ensureDb = async () => {
    if (disabled) return null;
    if (!dbPromise) {
      dbPromise = openOnce().catch(async () => {
        await deleteDatabase(idb, dbName);
        return openOnce().catch(() => ((disabled = true), null));
      });
    }
    return dbPromise;
  };
  const withDb = async <T>(fallback: T, run: (db: IDBDatabase) => Promise<T>): Promise<T> => {
    try {
      const db = await ensureDb();
      return db ? await run(db) : fallback;
    } catch {
      return fallback;
    }
  };
  const get = <T>(store: string, key: string) =>
    withDb<T | null>(null, async (db) => {
      const val = await requestToPromise(
        db.transaction(store, "readonly").objectStore(store).get(key),
      );
      return (val as T | undefined) ?? null;
    });
  const put = (store: string, val: unknown) =>
    withDb<void>(undefined, async (db) => {
      const tx = db.transaction(store, "readwrite");
      tx.objectStore(store).put(val);
      await txDone(tx);
    });

  return {
    readShell: (hubId) => get<HubShellSnapshot>(SHELL_STORE, hubId),
    writeShell: (snapshot) => put(SHELL_STORE, snapshot),
    readTimeline: (hubId, sid) => get<TimelineSnapshot>(TIMELINE_STORE, timelineKey(hubId, sid)),
    writeTimeline: (snapshot) => put(TIMELINE_STORE, snapshot),
    listTimelineMeta: (hubId) =>
      withDb<TimelineSnapshotMeta[]>([], async (db) => {
        const store = db.transaction(TIMELINE_STORE, "readonly").objectStore(TIMELINE_STORE);
        const rows = (await requestToPromise(
          hubId ? store.index("hubId").getAll(hubId) : store.getAll(),
        )) as TimelineSnapshot[];
        return rows.map(({ key, hubId: h, sessionId, updatedAt }) => ({
          key,
          hubId: h,
          sessionId,
          updatedAt,
        }));
      }),
    deleteTimeline: (key) =>
      withDb<void>(undefined, async (db) => {
        const tx = db.transaction(TIMELINE_STORE, "readwrite");
        tx.objectStore(TIMELINE_STORE).delete(key);
        await txDone(tx);
      }),
    deleteHub: (hubId) =>
      withDb<void>(undefined, async (db) => {
        const tx = db.transaction([SHELL_STORE, TIMELINE_STORE], "readwrite");
        tx.objectStore(SHELL_STORE).delete(hubId);
        const tlStore = tx.objectStore(TIMELINE_STORE);
        for (const k of await requestToPromise(tlStore.index("hubId").getAllKeys(hubId))) {
          tlStore.delete(k);
        }
        await txDone(tx);
      }),
    clearAll: async () => {
      if (dbPromise) {
        (await dbPromise.catch(() => null))?.close();
        dbPromise = null;
      }
      await deleteDatabase(idb, dbName);
    },
  };
}

/** 供单测注入的内存缓存后端，完整模拟分层读写、分桶清理与 schemaVersion 升级场景。 */
export function createMemoryOfflineCacheBackend(): OfflineCacheBackend & {
  shells: Map<string, unknown>;
  timelines: Map<string, unknown>;
} {
  const shells = new Map<string, unknown>();
  const timelines = new Map<string, unknown>();
  const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
  return {
    shells,
    timelines,
    readShell: async (h) => (shells.has(h) ? (clone(shells.get(h)) as HubShellSnapshot) : null),
    writeShell: async (s) => void shells.set(s.hubId, clone(s)),
    readTimeline: async (h, s) => {
      const k = timelineKey(h, s);
      return timelines.has(k) ? (clone(timelines.get(k)) as TimelineSnapshot) : null;
    },
    writeTimeline: async (s) => void timelines.set(s.key, clone(s)),
    listTimelineMeta: async (hubId) =>
      Array.from(timelines.values()).flatMap((raw) => {
        if (!raw || typeof raw !== "object") return [];
        const r = raw as Partial<TimelineSnapshot>;
        if (
          typeof r.key !== "string" ||
          typeof r.hubId !== "string" ||
          (hubId && r.hubId !== hubId)
        )
          return [];
        return [
          {
            key: r.key,
            hubId: r.hubId,
            sessionId: String(r.sessionId ?? ""),
            updatedAt: Number(r.updatedAt ?? 0),
          },
        ];
      }),
    deleteTimeline: async (k) => void timelines.delete(k),
    deleteHub: async (h) => {
      shells.delete(h);
      for (const k of Array.from(timelines.keys())) if (k.startsWith(`${h}\0`)) timelines.delete(k);
    },
    clearAll: async () => {
      shells.clear();
      timelines.clear();
    },
  };
}

let activeBackend: OfflineCacheBackend | null = null;
const shellTimers = new Map<string, ReturnType<typeof setTimeout>>();
const pendingShells = new Map<string, () => Promise<void>>();
const timelineTimers = new Map<string, ReturnType<typeof setTimeout>>();
const pendingTimelines = new Map<string, () => Promise<void>>();

function backend(): OfflineCacheBackend {
  if (!activeBackend) activeBackend = createIndexedDbBackend();
  return activeBackend;
}

export function setOfflineCacheBackend(custom: OfflineCacheBackend | null) {
  cancelAllCacheWrites();
  activeBackend = custom;
}

function truncateText(text: string, limit = MAX_TEXT_CHARS): string {
  return text.length > limit ? `${text.slice(0, limit)}…` : text;
}

function compactImages(images: ImageAttachment[]): ImageAttachment[] {
  return images.map((img) =>
    img.data_base64.length > MAX_IMAGE_BASE64_CHARS ? { ...img, data_base64: "" } : img,
  );
}

function compactPart(part: Part): Part {
  switch (part.kind) {
    case "steer":
      return { ...part, text: truncateText(part.text), images: compactImages(part.images) };
    case "text":
    case "think":
      return { ...part, text: truncateText(part.text) };
    case "tool":
      return {
        ...part,
        input: truncateText(part.input),
        output: part.output === null ? null : truncateText(part.output),
      };
    case "approval":
      return { ...part, command: truncateText(part.command) };
    case "question":
      return part;
  }
}

function compactEntry(entry: Entry): Entry {
  if (entry.kind === "user") {
    return { ...entry, text: truncateText(entry.text), images: compactImages(entry.images) };
  }
  if (entry.kind === "note") {
    return { ...entry, text: truncateText(entry.text) };
  }
  if (entry.kind === "turn") {
    const turn: TurnEntry = {
      ...entry,
      parts: entry.parts.map(compactPart),
      retry: entry.retry
        ? { text: truncateText(entry.retry.text), images: compactImages(entry.retry.images) }
        : null,
      streamSamples: [],
    };
    return turn;
  }
  return entry;
}

function sliceTimelineTail(entries: Entry[], open: number | null, maxCount: number) {
  if (entries.length <= maxCount) return { entries, open, trimmed: false };
  const drop = entries.length - maxCount;
  const nextOpen = open !== null && open >= drop ? open - drop : null;
  return { entries: entries.slice(drop), open: nextOpen, trimmed: true };
}

/** 精简时间线以便安全落盘：保留最近 N 条、剥离超大图片与冗长输出、标记 loaded=false 待连上后换真源。 */
export function compactTimelineForCache(timeline: Timeline): Timeline | null {
  const compacted = timeline.entries.map(compactEntry);
  let sliced = sliceTimelineTail(compacted, timeline.open, MAX_TIMELINE_ENTRIES);
  const build = (): Timeline => ({
    ...timeline,
    entries: sliced.entries,
    open: sliced.open,
    loaded: false,
    loadingMore: false,
    loadEarlierFailed: false,
    hasMore: timeline.hasMore || sliced.trimmed,
    lastUser: timeline.lastUser
      ? {
          text: truncateText(timeline.lastUser.text),
          images: compactImages(timeline.lastUser.images),
        }
      : null,
    contextHistory: timeline.contextHistory.slice(-40),
  });
  let candidate = build();
  // 超出单会话字节预算时从头部逐步裁减旧条目，绝不撑爆移动端存储配额。
  while (sliced.entries.length > 0) {
    let size = 0;
    try {
      size = JSON.stringify(candidate).length * 2;
    } catch {
      return null;
    }
    if (size <= MAX_SERIALIZED_BYTES) return candidate;
    const nextCount = Math.max(0, Math.floor(sliced.entries.length / 2));
    if (nextCount === 0) return null;
    sliced = sliceTimelineTail(sliced.entries, sliced.open, nextCount);
    candidate = build();
  }
  return null;
}

function isValidShellSnapshot(raw: unknown, hubId: string): raw is HubShellSnapshot {
  if (!raw || typeof raw !== "object") return false;
  const rec = raw as Partial<HubShellSnapshot>;
  return (
    rec.schemaVersion === CACHE_SCHEMA_VERSION &&
    rec.hubId === hubId &&
    Array.isArray(rec.sessions) &&
    typeof rec.updatedAt === "number"
  );
}

function isValidTimelineSnapshot(
  raw: unknown,
  hubId: string,
  sessionId: string,
): raw is TimelineSnapshot {
  if (!raw || typeof raw !== "object") return false;
  const rec = raw as Partial<TimelineSnapshot>;
  return (
    rec.schemaVersion === CACHE_SCHEMA_VERSION &&
    rec.hubId === hubId &&
    rec.sessionId === sessionId &&
    typeof rec.updatedAt === "number" &&
    Boolean(rec.timeline && typeof rec.timeline === "object" && Array.isArray(rec.timeline.entries))
  );
}

async function evictOverflowTimelines(hubId: string) {
  const store = backend();
  const hubMeta = (await store.listTimelineMeta(hubId)).sort((a, b) => b.updatedAt - a.updatedAt);
  for (const stale of hubMeta.slice(MAX_TIMELINES_PER_HUB)) {
    await store.deleteTimeline(stale.key);
  }
  const allMeta = (await store.listTimelineMeta()).sort((a, b) => b.updatedAt - a.updatedAt);
  for (const stale of allMeta.slice(MAX_TOTAL_TIMELINES)) {
    await store.deleteTimeline(stale.key);
  }
}

export async function readShellCache(hubId: string | null): Promise<HubShellSnapshot | null> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return null;
  const store = backend();
  const raw = await store.readShell(cleanHub);
  if (raw === null) return null;
  if (!isValidShellSnapshot(raw, cleanHub)) {
    // 发现 schemaVersion 过期或结构损坏时自动清空重建，避免冷启卡死。
    await store.clearAll();
    return null;
  }
  return raw;
}

export async function readTimelineCache(
  hubId: string | null,
  sessionId: string | null,
): Promise<TimelineSnapshot | null> {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid) return null;
  const store = backend();
  const raw = await store.readTimeline(cleanHub, cleanSid);
  if (raw === null) return null;
  if (!isValidTimelineSnapshot(raw, cleanHub, cleanSid)) {
    await store.clearAll();
    return null;
  }
  return {
    ...raw,
    timeline: { ...raw.timeline, loaded: false, loadingMore: false, loadEarlierFailed: false },
  };
}

export async function writeShellCacheNow(
  hubId: string | null,
  sessions: Session[],
  lastActiveId: string | null,
): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  await backend().writeShell({
    schemaVersion: CACHE_SCHEMA_VERSION,
    hubId: cleanHub,
    sessions: sessions.slice(0, MAX_SESSIONS_IN_SHELL),
    lastActiveId: cleanId(lastActiveId) ?? null,
    updatedAt: Date.now(),
  });
}

export async function writeTimelineCacheNow(
  hubId: string | null,
  sessionId: string | null,
  timeline: Timeline,
): Promise<void> {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid || !timeline.loaded) return;
  const compact = compactTimelineForCache(timeline);
  if (!compact) return;
  await backend().writeTimeline({
    schemaVersion: CACHE_SCHEMA_VERSION,
    key: timelineKey(cleanHub, cleanSid),
    hubId: cleanHub,
    sessionId: cleanSid,
    timeline: compact,
    updatedAt: Date.now(),
  });
  await evictOverflowTimelines(cleanHub);
}

function clearTimerMap(timers: Map<string, ReturnType<typeof setTimeout>>, prefix?: string) {
  for (const [key, timer] of Array.from(timers.entries())) {
    if (!prefix || key === prefix || key.startsWith(`${prefix}\0`)) {
      clearTimeout(timer);
      timers.delete(key);
    }
  }
}

function clearPendingMap(map: Map<string, () => Promise<void>>, prefix?: string) {
  for (const key of Array.from(map.keys())) {
    if (!prefix || key === prefix || key.startsWith(`${prefix}\0`)) map.delete(key);
  }
}

function scheduleDebounced(
  timers: Map<string, ReturnType<typeof setTimeout>>,
  pending: Map<string, () => Promise<void>>,
  key: string,
  delayMs: number,
  task: () => Promise<void>,
) {
  const prev = timers.get(key);
  if (prev) clearTimeout(prev);
  pending.set(key, task);
  timers.set(
    key,
    setTimeout(() => {
      timers.delete(key);
      pending.delete(key);
      void task();
    }, delayMs),
  );
}

/** 防抖写入会话列表壳缓存，避免高频实时事件阻塞主线程。 */
export function scheduleShellCacheWrite(
  hubId: string | null,
  sessions: Session[],
  lastActiveId: string | null,
) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  scheduleDebounced(shellTimers, pendingShells, cleanHub, SHELL_WRITE_DEBOUNCE_MS, () =>
    writeShellCacheNow(cleanHub, sessions, lastActiveId),
  );
}

/** 防抖写入单个会话的精简时间线快照缓存。 */
export function scheduleTimelineCacheWrite(
  hubId: string | null,
  sessionId: string | null,
  timeline: Timeline,
) {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid || !timeline.loaded) return;
  scheduleDebounced(
    timelineTimers,
    pendingTimelines,
    timelineKey(cleanHub, cleanSid),
    TIMELINE_WRITE_DEBOUNCE_MS,
    () => writeTimelineCacheNow(cleanHub, cleanSid, timeline),
  );
}

/** 取消指定 Hub 的在途防抖写入任务（切 Hub 或删除 Hub 时调用）。 */
export function cancelHubCacheWrites(hubId: string | null) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  clearTimerMap(shellTimers, cleanHub);
  clearPendingMap(pendingShells, cleanHub);
  clearTimerMap(timelineTimers, cleanHub);
  clearPendingMap(pendingTimelines, cleanHub);
}

export function cancelAllCacheWrites() {
  clearTimerMap(shellTimers);
  clearPendingMap(pendingShells);
  clearTimerMap(timelineTimers);
  clearPendingMap(pendingTimelines);
}

/** 立即刷空全部在途防抖写入（单测或退出前无需固定 sleep）。 */
export async function flushOfflineCacheWrites(): Promise<void> {
  const tasks = [...pendingShells.values(), ...pendingTimelines.values()];
  cancelAllCacheWrites();
  await Promise.all(tasks.map((fn) => fn()));
}

/** 清理指定 Hub 的全部持久化离线缓存分桶。 */
export async function clearHubOfflineCache(hubId: string | null): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  cancelHubCacheWrites(cleanHub);
  await backend().deleteHub(cleanHub);
}

export const OFFLINE_CACHE_LIMITS = {
  MAX_TIMELINES_PER_HUB,
  MAX_TOTAL_TIMELINES,
  MAX_TIMELINE_ENTRIES,
  MAX_TEXT_CHARS,
  MAX_IMAGE_BASE64_CHARS,
  MAX_SERIALIZED_BYTES,
} as const;
