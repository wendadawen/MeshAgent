// 草稿图片落盘：体积远超 localStorage 配额，单独存 IndexedDB；不可用时只留在内存。

import { INDEXED_DB_OPEN_TIMEOUT_MS } from "./offlineCacheIdb";
import type { ImageAttachment } from "./types";

const DB_NAME = "meshagent-drafts";
const STORE = "images";
/** 全部 Hub 合计保留最近几份带图草稿，避免占满手机存储。 */
const MAX_RECORDS = 12;

interface ImageRecord {
  hubId: string;
  sessionId: string;
  images: ImageAttachment[];
  updatedAt: number;
}

const settled = <T>(req: IDBRequest<T>): Promise<T> =>
  new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });

let opening: Promise<IDBDatabase> | null = null;
function open(): Promise<IDBDatabase> {
  return (opening ??= new Promise<IDBDatabase>((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, 1);
    req.onupgradeneeded = () => {
      const store = req.result.createObjectStore(STORE, { keyPath: ["hubId", "sessionId"] });
      store.createIndex("updatedAt", "updatedAt");
    };
    req.onsuccess = () => {
      // 系统回收存储连接后下次重新打开。
      req.result.onclose = () => (opening = null);
      resolve(req.result);
    };
    req.onerror = () => reject(req.error);
  }).catch((err: unknown) => {
    opening = null;
    throw err;
  }));
}

/** 按调用顺序执行，后一次修改不会被先前较慢的写入盖掉；失败只影响重启后能否找回。 */
let tail: Promise<unknown> = Promise.resolve();
function enqueue<T>(
  mode: IDBTransactionMode,
  run: (store: IDBObjectStore) => Promise<T>,
): Promise<T | undefined> {
  if (typeof indexedDB === "undefined") return Promise.resolve(undefined);
  const task = tail
    .then(open)
    .then((db) => run(db.transaction(STORE, mode).objectStore(STORE)))
    .catch(() => undefined);
  tail = task;
  return task;
}

const hubRange = (hubId: string) => IDBKeyRange.bound([hubId], [hubId, []]);

export function saveDraftImages(hubId: string, sessionId: string, images: ImageAttachment[]) {
  void enqueue("readwrite", async (store) => {
    if (images.length === 0) {
      await settled(store.delete([hubId, sessionId]));
      return;
    }
    const record: ImageRecord = { hubId, sessionId, images, updatedAt: Date.now() };
    await settled(store.put(record));
    // 索引按时间升序返回主键，先删最旧的。
    const keys = await settled(store.index("updatedAt").getAllKeys());
    for (const key of keys.slice(0, -MAX_RECORDS)) await settled(store.delete(key));
  });
}

/** 启动时一次读出全部带图草稿；存储卡住时不能拖住连接。 */
export function loadDraftImages(): Promise<ImageRecord[]> {
  const rows = enqueue("readonly", (store) => settled(store.getAll() as IDBRequest<ImageRecord[]>));
  let timer: number | undefined;
  const giveUp = new Promise<undefined>((resolve) => {
    timer = window.setTimeout(resolve, INDEXED_DB_OPEN_TIMEOUT_MS);
  });
  return Promise.race([rows, giveUp])
    .then((found) => found ?? [])
    .finally(() => window.clearTimeout(timer));
}

export function clearDraftImages(hubId: string) {
  void enqueue("readwrite", (store) => settled(store.delete(hubRange(hubId))));
}
