// IndexedDB 分层离线缓存：按 hubId 保存会话列表壳，按 (hubId, sessionId) 保存精简时间线快照。
// 内置 schemaVersion 校验与损坏自愈、有界 LRU 淘汰、体积截断与无 IndexedDB 环境静默降级。

import { cleanId } from "./format";
import type { Entry, ImageAttachment, Part, Session, Timeline, TurnEntry } from "./types";

export const CACHE_DB_NAME = "meshagent-offline-cache";
export const CACHE_SCHEMA_VERSION = 2;

const SHELL_STORE = "shells";
const TIMELINE_STORE = "timelines";
const TIMELINE_META_STORE = "timeline_meta";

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

const noop = async () => undefined;
const NOOP_BACKEND: OfflineCacheBackend = {
  readShell: async () => null,
  writeShell: noop,
  readTimeline: async () => null,
  writeTimeline: noop,
  listTimelineMeta: async () => [],
  deleteTimeline: noop,
  deleteHub: noop,
  clearAll: noop,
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
    tx.onerror = tx.onabort = () => rej(tx.error ?? new Error("IndexedDB transaction failed"));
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
      const meta = db.createObjectStore(TIMELINE_META_STORE, { keyPath: "key" });
      meta.createIndex("hubId", "hubId", { unique: false });
      meta.createIndex("updatedAt", "updatedAt", { unique: false });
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
  const rw = (stores: string[], run: (tx: IDBTransaction) => Promise<void> | void) =>
    withDb<void>(undefined, async (db) => {
      const tx = db.transaction(stores, "readwrite");
      await run(tx);
      await txDone(tx);
    });

  return {
    readShell: (hubId) => get<HubShellSnapshot>(SHELL_STORE, hubId),
    writeShell: (snapshot) =>
      rw([SHELL_STORE], (tx) => void tx.objectStore(SHELL_STORE).put(snapshot)),
    readTimeline: (hubId, sid) => get<TimelineSnapshot>(TIMELINE_STORE, timelineKey(hubId, sid)),
    writeTimeline: (s) =>
      rw([TIMELINE_STORE, TIMELINE_META_STORE], (tx) => {
        tx.objectStore(TIMELINE_STORE).put(s);
        tx.objectStore(TIMELINE_META_STORE).put({
          key: s.key,
          hubId: s.hubId,
          sessionId: s.sessionId,
          updatedAt: s.updatedAt,
        });
      }),
    listTimelineMeta: (hubId) =>
      withDb<TimelineSnapshotMeta[]>([], async (db) => {
        const s = db.transaction(TIMELINE_META_STORE, "readonly").objectStore(TIMELINE_META_STORE);
        const rows = (await requestToPromise(
          hubId ? s.index("hubId").getAll(hubId) : s.getAll(),
        )) as TimelineSnapshotMeta[];
        return rows.map((r) => ({
          key: r.key,
          hubId: r.hubId,
          sessionId: r.sessionId,
          updatedAt: r.updatedAt,
        }));
      }),
    deleteTimeline: (key) =>
      rw([TIMELINE_STORE, TIMELINE_META_STORE], (tx) => {
        tx.objectStore(TIMELINE_STORE).delete(key);
        tx.objectStore(TIMELINE_META_STORE).delete(key);
      }),
    deleteHub: (hubId) =>
      rw([SHELL_STORE, TIMELINE_STORE, TIMELINE_META_STORE], async (tx) => {
        tx.objectStore(SHELL_STORE).delete(hubId);
        for (const name of [TIMELINE_STORE, TIMELINE_META_STORE]) {
          const store = tx.objectStore(name);
          for (const k of await requestToPromise(store.index("hubId").getAllKeys(hubId))) {
            store.delete(k);
          }
        }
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
        const r = raw && typeof raw === "object" ? (raw as Partial<TimelineSnapshot>) : null;
        if (!r || typeof r.key !== "string" || typeof r.hubId !== "string") return [];
        if (hubId && r.hubId !== hubId) return [];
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
    clearAll: async () => (shells.clear(), timelines.clear()),
  };
}

interface DebouncedWrite {
  hubId: string;
  timer: ReturnType<typeof setTimeout>;
  task: () => Promise<void>;
}

let activeBackend: OfflineCacheBackend | null = null;
const pendingWrites = new Map<string, DebouncedWrite>();
/** 按 Hub 维护写入代际号与在途写集合，阻断删除后异步写回复活已删 Hub。 */
const hubWriteGen = new Map<string, number>();
const inFlightWrites = new Map<string, Set<Promise<unknown>>>();

const getHubGen = (hubId: string) => hubWriteGen.get(hubId) ?? 0;

function trackHubWrite(hubId: string, run: (gen: number) => Promise<void>): Promise<void> {
  const gen = getHubGen(hubId);
  const bucket = inFlightWrites.get(hubId) ?? new Set<Promise<unknown>>();
  inFlightWrites.set(hubId, bucket);
  const task = run(gen).finally(() => {
    bucket.delete(task);
    if (bucket.size === 0) inFlightWrites.delete(hubId);
  });
  bucket.add(task);
  return task;
}

const backend = (): OfflineCacheBackend => (activeBackend ??= createIndexedDbBackend());

export function setOfflineCacheBackend(custom: OfflineCacheBackend | null) {
  cancelAllCacheWrites();
  hubWriteGen.clear();
  activeBackend = custom;
}

const truncateText = (text: string, limit = MAX_TEXT_CHARS) =>
  text.length > limit ? `${text.slice(0, limit)}…` : text;

const compactImages = (images: ImageAttachment[]) =>
  images.filter(
    (img) => img.data_base64.length > 0 && img.data_base64.length <= MAX_IMAGE_BASE64_CHARS,
  );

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
  if (entry.kind === "user")
    return { ...entry, text: truncateText(entry.text), images: compactImages(entry.images) };
  if (entry.kind === "note") return { ...entry, text: truncateText(entry.text) };
  if (entry.kind !== "turn") return entry;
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

function sliceTimelineTail(entries: Entry[], open: number | null, maxCount: number) {
  if (entries.length <= maxCount) return { entries, open, trimmed: false };
  const drop = entries.length - maxCount;
  return {
    entries: entries.slice(drop),
    open: open !== null && open >= drop ? open - drop : null,
    trimmed: true,
  };
}

function firstSeqOf(entries: Entry[]): number | null {
  for (const e of entries) {
    const seq = Number(/^[a-z]+(\d+)$/.exec(e.key)?.[1] ?? 0);
    if (Number.isSafeInteger(seq) && seq > 0) return seq;
  }
  return null;
}

/** 精简时间线以便安全落盘：保留最近 N 条、剔除超大图片与冗长输出、裁头时同步更新 firstSeq 并标记 loaded=false。 */
export function compactTimelineForCache(timeline: Timeline): Timeline | null {
  const compacted = timeline.entries.map(compactEntry);
  let sliced = sliceTimelineTail(compacted, timeline.open, MAX_TIMELINE_ENTRIES);
  const lastUser = timeline.lastUser
    ? {
        text: truncateText(timeline.lastUser.text),
        images: compactImages(timeline.lastUser.images),
      }
    : null;
  const contextHistory = timeline.contextHistory.slice(-40);
  const build = (): Timeline => ({
    ...timeline,
    entries: sliced.entries,
    open: sliced.open,
    firstSeq: sliced.trimmed ? firstSeqOf(sliced.entries) : timeline.firstSeq,
    loaded: false,
    loadingMore: false,
    loadEarlierFailed: false,
    hasMore: timeline.hasMore || sliced.trimmed,
    lastUser,
    contextHistory,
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
    const nextCount = Math.floor(sliced.entries.length / 2);
    if (nextCount === 0) return null;
    sliced = sliceTimelineTail(sliced.entries, sliced.open, nextCount);
    candidate = build();
  }
  return null;
}

function isValidShellSnapshot(raw: unknown, hubId: string): raw is HubShellSnapshot {
  const r = raw && typeof raw === "object" ? (raw as Partial<HubShellSnapshot>) : null;
  return Boolean(
    r &&
    r.schemaVersion === CACHE_SCHEMA_VERSION &&
    r.hubId === hubId &&
    Array.isArray(r.sessions) &&
    typeof r.updatedAt === "number",
  );
}

function isValidTimelineSnapshot(
  raw: unknown,
  hubId: string,
  sessionId: string,
): raw is TimelineSnapshot {
  const r = raw && typeof raw === "object" ? (raw as Partial<TimelineSnapshot>) : null;
  return Boolean(
    r &&
    r.schemaVersion === CACHE_SCHEMA_VERSION &&
    r.hubId === hubId &&
    r.sessionId === sessionId &&
    typeof r.updatedAt === "number" &&
    r.timeline &&
    typeof r.timeline === "object" &&
    Array.isArray(r.timeline.entries),
  );
}

async function evictOverflowTimelines(hubId: string) {
  const store = backend();
  const all = (await store.listTimelineMeta()).sort((a, b) => b.updatedAt - a.updatedAt);
  const drop = new Set(
    all
      .filter((m) => m.hubId === hubId)
      .slice(MAX_TIMELINES_PER_HUB)
      .map((m) => m.key),
  );
  for (const stale of all.filter((m) => !drop.has(m.key)).slice(MAX_TOTAL_TIMELINES))
    drop.add(stale.key);
  for (const key of drop) await store.deleteTimeline(key);
}

export async function readShellCache(hubId: string | null): Promise<HubShellSnapshot | null> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return null;
  const raw = await backend().readShell(cleanHub);
  if (raw === null) return null;
  if (!isValidShellSnapshot(raw, cleanHub)) return (await backend().clearAll(), null);
  return raw;
}

export async function readTimelineCache(
  hubId: string | null,
  sessionId: string | null,
): Promise<TimelineSnapshot | null> {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid) return null;
  const raw = await backend().readTimeline(cleanHub, cleanSid);
  if (raw === null) return null;
  if (!isValidTimelineSnapshot(raw, cleanHub, cleanSid)) return (await backend().clearAll(), null);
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
  await trackHubWrite(cleanHub, async (gen) => {
    if (getHubGen(cleanHub) !== gen) return;
    await backend().writeShell({
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: cleanHub,
      sessions: sessions.slice(0, MAX_SESSIONS_IN_SHELL),
      lastActiveId: cleanId(lastActiveId) ?? null,
      updatedAt: Date.now(),
    });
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
  await trackHubWrite(cleanHub, async (gen) => {
    if (getHubGen(cleanHub) !== gen) return;
    await backend().writeTimeline({
      schemaVersion: CACHE_SCHEMA_VERSION,
      key: timelineKey(cleanHub, cleanSid),
      hubId: cleanHub,
      sessionId: cleanSid,
      timeline: compact,
      updatedAt: Date.now(),
    });
    if (getHubGen(cleanHub) !== gen) return;
    await evictOverflowTimelines(cleanHub);
  });
}

function scheduleDebounced(key: string, hubId: string, delayMs: number, task: () => Promise<void>) {
  const prev = pendingWrites.get(key);
  if (prev) clearTimeout(prev.timer);
  pendingWrites.set(key, {
    hubId,
    task,
    timer: setTimeout(() => {
      pendingWrites.delete(key);
      void task();
    }, delayMs),
  });
}

/** 防抖写入会话列表壳缓存，避免高频实时事件阻塞主线程。 */
export function scheduleShellCacheWrite(
  hubId: string | null,
  sessions: Session[],
  lastActiveId: string | null,
) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  scheduleDebounced(`shell:${cleanHub}`, cleanHub, SHELL_WRITE_DEBOUNCE_MS, () =>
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
    `tl:${timelineKey(cleanHub, cleanSid)}`,
    cleanHub,
    TIMELINE_WRITE_DEBOUNCE_MS,
    () => writeTimelineCacheNow(cleanHub, cleanSid, timeline),
  );
}

/** 取消指定 Hub 的在途防抖写入任务（切 Hub 或删除 Hub 时调用）。 */
export function cancelHubCacheWrites(hubId: string | null) {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  for (const [key, item] of Array.from(pendingWrites.entries())) {
    if (item.hubId === cleanHub) {
      clearTimeout(item.timer);
      pendingWrites.delete(key);
    }
  }
}

export function cancelAllCacheWrites() {
  for (const item of pendingWrites.values()) clearTimeout(item.timer);
  pendingWrites.clear();
}

/** 立即刷空全部在途防抖写入（单测或退出前无需固定 sleep）。 */
export async function flushOfflineCacheWrites(): Promise<void> {
  const tasks = Array.from(pendingWrites.values(), (v) => v.task);
  cancelAllCacheWrites();
  await Promise.all(tasks.map((fn) => fn()));
}

/** 清理指定 Hub 的全部持久化离线缓存分桶，先递增代际并等待在途写入收敛防删除竞态复活。 */
export async function clearHubOfflineCache(hubId: string | null): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  hubWriteGen.set(cleanHub, getHubGen(cleanHub) + 1);
  cancelHubCacheWrites(cleanHub);
  const pending = inFlightWrites.get(cleanHub);
  if (pending?.size) await Promise.allSettled(Array.from(pending));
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
