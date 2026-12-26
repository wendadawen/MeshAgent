// 离线缓存原生 IndexedDB 存储后端：含 WKWebView onclose 自愈、精细错误分级与 clearAll 串行防 onblocked。

import {
  CACHE_DB_NAME,
  CACHE_SCHEMA_VERSION,
  timelineKey,
  type HubShellSnapshot,
  type TimelineSnapshot,
  type TimelineSnapshotMeta,
} from "./offlineCacheCodec";

export { timelineKey };

const SHELL_STORE = "shells";
const TIMELINE_STORE = "timelines";
const TIMELINE_META_STORE = "timeline_meta";
const REQUIRED_STORES = [SHELL_STORE, TIMELINE_STORE, TIMELINE_META_STORE] as const;
const REQUIRED_INDEXES: ReadonlyArray<{ store: string; index: string }> = [
  { store: TIMELINE_STORE, index: "hubId" },
  { store: TIMELINE_META_STORE, index: "hubId" },
  { store: TIMELINE_META_STORE, index: "updatedAt" },
];
export const INDEXED_DB_OPEN_TIMEOUT_MS = 5000;
const INDEXED_DB_DELETE_TIMEOUT_MS = 5000;

export interface OfflineCacheBackend {
  readShell(hubId: string): Promise<HubShellSnapshot | null>;
  writeShell(snapshot: HubShellSnapshot): Promise<void>;
  readTimeline(hubId: string, sessionId: string): Promise<TimelineSnapshot | null>;
  writeTimeline(snapshot: TimelineSnapshot): Promise<void>;
  listTimelineMeta(hubId?: string): Promise<TimelineSnapshotMeta[]>;
  deleteTimeline(key: string): Promise<void>;
  deleteShell(hubId: string): Promise<void>;
  deleteHub(hubId: string): Promise<void>;
  clearAll(): Promise<void>;
}

const noop = async () => undefined;
export const NOOP_BACKEND: OfflineCacheBackend = {
  readShell: async () => null,
  writeShell: noop,
  readTimeline: async () => null,
  writeTimeline: noop,
  listTimelineMeta: async () => [],
  deleteTimeline: noop,
  deleteShell: noop,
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

function deleteDatabase(
  factory: IDBFactory,
  name: string,
  timeoutMs = INDEXED_DB_DELETE_TIMEOUT_MS,
): Promise<void> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(finish, timeoutMs);
    try {
      const req = factory.deleteDatabase(name);
      req.onsuccess = req.onerror = req.onblocked = finish;
    } catch {
      finish();
    }
  });
}

class IndexedDbBlockedError extends Error {
  constructor() {
    super("IndexedDB open blocked");
    this.name = "IndexedDbBlockedError";
  }
}

class IndexedDbTimeoutError extends Error {
  constructor() {
    super("IndexedDB open timeout");
    this.name = "IndexedDbTimeoutError";
  }
}

/** 明确属于库结构损坏/缺表/版本冲突的开库错误，允许清库重建一次（UnknownError 归瞬态绝不删库）。 */
const CORRUPTION_ERROR_NAMES = new Set(["VersionError", "DataError", "NotFoundError"]);
/** 明确属于环境禁止或不可用（如隐私模式/句柄永久失效）的开库错误，直接静默禁用。 */
const PERMANENT_DISABLE_ERRORS = new Set(["SecurityError", "InvalidStateError"]);
/** 瞬态开库错误：本次回退 null，不删库、不永久禁用，下次读写自动重试。 */
const TRANSIENT_OPEN_ERRORS = new Set([
  "IndexedDbBlockedError",
  "IndexedDbTimeoutError",
  "AbortError",
  "QuotaExceededError",
  "UnknownError",
]);
/** 事务期句柄失效或缺表错误：复位 dbPromise 以便下次重开或自愈重建。 */
const RESET_DB_ERRORS = new Set(["InvalidStateError", "NotFoundError"]);

function errorName(err: unknown): string {
  if (err instanceof Error) return err.name;
  if (typeof err === "object" && err !== null && "name" in err) {
    return String((err as { name: unknown }).name);
  }
  return "";
}

function readGlobalIndexedDb(): IDBFactory | undefined {
  try {
    return typeof globalThis !== "undefined" ? globalThis.indexedDB : undefined;
  } catch {
    return undefined;
  }
}

function openIndexedDb(
  factory: IDBFactory,
  name: string,
  version: number,
  timeoutMs = INDEXED_DB_OPEN_TIMEOUT_MS,
): Promise<IDBDatabase> {
  return new Promise((res, rej) => {
    let settled = false;
    let req: IDBOpenDBRequest;
    const settleErr = (err: unknown) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      rej(err);
    };
    const timer = setTimeout(() => {
      settleErr(new IndexedDbTimeoutError());
    }, timeoutMs);
    try {
      req = factory.open(name, version);
    } catch (err) {
      settleErr(err);
      return;
    }
    req.onupgradeneeded = () => {
      try {
        const db = req.result;
        for (const s of Array.from(db.objectStoreNames)) db.deleteObjectStore(s);
        db.createObjectStore(SHELL_STORE, { keyPath: "hubId" });
        const tl = db.createObjectStore(TIMELINE_STORE, { keyPath: "key" });
        tl.createIndex("hubId", "hubId", { unique: false });
        const meta = db.createObjectStore(TIMELINE_META_STORE, { keyPath: "key" });
        meta.createIndex("hubId", "hubId", { unique: false });
        meta.createIndex("updatedAt", "updatedAt", { unique: false });
      } catch (err) {
        try {
          req.transaction?.abort();
        } catch {
          // 升级事务已终止时忽略
        }
        settleErr(err);
      }
    };
    req.onsuccess = () => {
      if (settled) {
        try {
          req.result.close();
        } catch {
          // 超时或失败后迟到的句柄关闭失败时忽略
        }
        return;
      }
      settled = true;
      clearTimeout(timer);
      res(req.result);
    };
    req.onerror = () => {
      settleErr(req.error ?? new Error("IndexedDB open failed"));
    };
    req.onblocked = () => {
      settleErr(new IndexedDbBlockedError());
    };
  });
}

function verifySchema(db: IDBDatabase): void {
  for (const store of REQUIRED_STORES) {
    if (!db.objectStoreNames.contains(store)) {
      throw Object.assign(new Error(`IndexedDB missing object store: ${store}`), {
        name: "NotFoundError",
      });
    }
  }
  const tx = db.transaction([TIMELINE_STORE, TIMELINE_META_STORE], "readonly");
  try {
    for (const req of REQUIRED_INDEXES) {
      const store = tx.objectStore(req.store);
      if (store.indexNames && !store.indexNames.contains(req.index)) {
        throw Object.assign(new Error(`IndexedDB missing index: ${req.store}.${req.index}`), {
          name: "NotFoundError",
        });
      }
    }
  } finally {
    try {
      tx.abort();
    } catch {
      // 校验事务已结束时忽略
    }
  }
}

/** 创建基于浏览器原生 IndexedDB 的后端；区分临时阻断/超时与真实损坏，损坏时清库重建一次，失败静默降级。 */
export function createIndexedDbBackend(
  factory?: IDBFactory,
  dbName = CACHE_DB_NAME,
  version = CACHE_SCHEMA_VERSION,
  openTimeoutMs = INDEXED_DB_OPEN_TIMEOUT_MS,
): OfflineCacheBackend {
  const idb = factory ?? readGlobalIndexedDb();
  if (!idb) return NOOP_BACKEND;
  let dbPromise: Promise<IDBDatabase | null> | null = null;
  let clearPromise: Promise<void> | null = null;
  let activeDb: IDBDatabase | null = null;
  let disabled = false;

  const resetIfCurrent = (db: IDBDatabase, ownedPromise: Promise<IDBDatabase | null>) => {
    if (dbPromise === ownedPromise) dbPromise = null;
    if (activeDb === db) activeDb = null;
  };
  const openOnce = async (ownedPromise: Promise<IDBDatabase | null>) => {
    const db = await openIndexedDb(idb, dbName, version, openTimeoutMs);
    try {
      verifySchema(db);
    } catch (err) {
      try {
        db.close();
      } catch {
        // 关闭异常忽略
      }
      throw err;
    }
    if (clearPromise || dbPromise !== ownedPromise) {
      db.close();
      return null;
    }
    activeDb = db;
    db.onversionchange = () => {
      db.close();
      resetIfCurrent(db, ownedPromise);
    };
    db.onclose = () => {
      // WKWebView 后台挂起回收连接时触发 onclose，仅清对应代际句柄防击穿新一轮开库锁。
      resetIfCurrent(db, ownedPromise);
    };
    return db;
  };
  const ensureDb = async (): Promise<{
    db: IDBDatabase | null;
    owned: Promise<IDBDatabase | null> | null;
  }> => {
    while (clearPromise) await clearPromise;
    if (disabled) return { db: null, owned: null };
    if (!dbPromise) {
      let pending!: Promise<IDBDatabase | null>;
      pending = Promise.resolve().then(async () => {
        try {
          return await openOnce(pending);
        } catch (err) {
          const name = errorName(err);
          // 仅在明确属于版本/存储损坏错误时清库重建一次；阻断、配额、权限或瞬态错误绝不误删整库。
          if (!CORRUPTION_ERROR_NAMES.has(name)) {
            if (dbPromise === pending) dbPromise = null;
            if (PERMANENT_DISABLE_ERRORS.has(name)) disabled = true;
            return null;
          }
          if (clearPromise || dbPromise !== pending) {
            if (dbPromise === pending) dbPromise = null;
            return null;
          }
          await deleteDatabase(idb, dbName, openTimeoutMs);
          if (clearPromise || dbPromise !== pending) {
            if (dbPromise === pending) dbPromise = null;
            return null;
          }
          try {
            return await openOnce(pending);
          } catch (retryErr) {
            if (dbPromise === pending) dbPromise = null;
            if (!TRANSIENT_OPEN_ERRORS.has(errorName(retryErr))) disabled = true;
            return null;
          }
        }
      });
      dbPromise = pending;
    }
    const owned = dbPromise;
    const db = await owned;
    return { db, owned };
  };
  const withDb = async <T>(fallback: T, run: (db: IDBDatabase) => Promise<T>): Promise<T> => {
    let db: IDBDatabase | null = null;
    let owned: Promise<IDBDatabase | null> | null = null;
    try {
      const opened = await ensureDb();
      db = opened.db;
      owned = opened.owned;
      return db ? await run(db) : fallback;
    } catch (err) {
      if (db && owned && RESET_DB_ERRORS.has(errorName(err))) {
        try {
          db.close();
        } catch {
          // 连接已关闭时忽略
        }
        resetIfCurrent(db, owned);
      }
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
      // 必须在任何 await 前同步绑定事务完成监听，避免异步 run(tx) 恢复前事务已自动提交导致永久挂死。
      const done = txDone(tx);
      done.catch(() => undefined);
      try {
        await run(tx);
      } catch (err) {
        try {
          tx.abort();
        } catch {
          // 事务已自动结束或中止时忽略
        }
        throw err;
      }
      await done;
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
        )) as unknown;
        if (!Array.isArray(rows)) return [];
        const out: TimelineSnapshotMeta[] = [];
        for (const r of rows) {
          if (
            r &&
            typeof r === "object" &&
            typeof (r as TimelineSnapshotMeta).key === "string" &&
            typeof (r as TimelineSnapshotMeta).hubId === "string" &&
            typeof (r as TimelineSnapshotMeta).sessionId === "string"
          ) {
            const rawTs = (r as TimelineSnapshotMeta).updatedAt;
            out.push({
              key: (r as TimelineSnapshotMeta).key,
              hubId: (r as TimelineSnapshotMeta).hubId,
              sessionId: (r as TimelineSnapshotMeta).sessionId,
              updatedAt:
                typeof rawTs === "number" && Number.isFinite(rawTs)
                  ? rawTs
                  : Number.NEGATIVE_INFINITY,
            });
          }
        }
        return out;
      }),
    deleteTimeline: (key) =>
      rw([TIMELINE_STORE, TIMELINE_META_STORE], (tx) => {
        tx.objectStore(TIMELINE_STORE).delete(key);
        tx.objectStore(TIMELINE_META_STORE).delete(key);
      }),
    deleteShell: (hubId) =>
      rw([SHELL_STORE], (tx) => {
        tx.objectStore(SHELL_STORE).delete(hubId);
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
      // 独立 clearPromise 串行化删库，ensureDb 在其结束后自动续开，防丢写与 deleteDatabase onblocked。
      const prevClear = clearPromise;
      let clearing!: Promise<void>;
      clearing = Promise.resolve().then(async () => {
        try {
          if (prevClear) await prevClear.catch(() => undefined);
          const prevDb = dbPromise;
          dbPromise = null;
          const db = prevDb ? await prevDb.catch(() => null) : null;
          if (db) {
            if (activeDb === db) activeDb = null;
            db.close();
          }
          await deleteDatabase(idb, dbName, openTimeoutMs);
        } finally {
          disabled = false;
          if (clearPromise === clearing) clearPromise = null;
        }
      });
      clearPromise = clearing;
      await clearing;
    },
  };
}
