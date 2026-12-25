// IndexedDB 分层离线缓存：按 hubId 保存会话列表壳，按 (hubId, sessionId) 保存精简时间线快照。
// 内置 schemaVersion 校验与损坏自愈、有界 LRU 淘汰、体积截断与无 IndexedDB 环境静默降级。

import { cleanId } from "../lib/format";
import {
  CACHE_SCHEMA_VERSION,
  MAX_SESSIONS_IN_SHELL,
  MAX_TIMELINES_PER_HUB,
  MAX_TOTAL_TIMELINES,
  compactTimelineForCache,
  isValidShellSnapshot,
  isValidTimelineSnapshot,
  normalizeOfflineTimeline,
  type HubShellSnapshot,
  type TimelineSnapshot,
} from "./offlineCacheCodec";
import { createIndexedDbBackend, timelineKey, type OfflineCacheBackend } from "./offlineCacheIdb";
import type { Session, Timeline } from "./types";

const SHELL_WRITE_DEBOUNCE_MS = 250;
const TIMELINE_WRITE_DEBOUNCE_MS = 350;

interface DebouncedWrite {
  hubId: string;
  timer: ReturnType<typeof setTimeout>;
  task: () => Promise<void>;
}

let activeBackend: OfflineCacheBackend | null = null;
const pendingWrites = new Map<string, DebouncedWrite>();
/** 维护全局与按 Hub 写入代际号及在途写集合，阻断删除/清空后异步写回复活残余数据。 */
let globalWriteGen = 0;
const hubWriteGen = new Map<string, number>();
const hubWriteSeq = new Map<string, number>();
const inFlightWrites = new Map<string, Set<Promise<unknown>>>();

const getHubGen = (hubId: string) => hubWriteGen.get(hubId) ?? 0;
const getHubWriteSeq = (hubId: string) => hubWriteSeq.get(hubId) ?? 0;

function trackHubWrite(
  hubId: string,
  run: (isCurrent: () => boolean) => Promise<void>,
  bumpSeq = true,
): Promise<void> {
  const gen = getHubGen(hubId);
  const allGen = globalWriteGen;
  if (bumpSeq) hubWriteSeq.set(hubId, getHubWriteSeq(hubId) + 1);
  const isCurrent = () => getHubGen(hubId) === gen && globalWriteGen === allGen;
  const bucket = inFlightWrites.get(hubId) ?? new Set<Promise<unknown>>();
  inFlightWrites.set(hubId, bucket);
  const task = run(isCurrent).finally(() => {
    bucket.delete(task);
    if (bucket.size === 0) inFlightWrites.delete(hubId);
  });
  bucket.add(task);
  return task;
}

async function drainAllWritesForClear(): Promise<void> {
  globalWriteGen += 1;
  for (const h of new Set([
    ...hubWriteGen.keys(),
    ...Array.from(pendingWrites.values(), (v) => v.hubId),
    ...inFlightWrites.keys(),
  ])) {
    hubWriteGen.set(h, getHubGen(h) + 1);
  }
  cancelAllCacheWrites();
  const pending = Array.from(inFlightWrites.values()).flatMap((s) => Array.from(s));
  if (pending.length) await Promise.allSettled(pending);
}

const backend = (): OfflineCacheBackend => (activeBackend ??= createIndexedDbBackend());

export function setOfflineCacheBackend(custom: OfflineCacheBackend | null) {
  globalWriteGen += 1;
  cancelAllCacheWrites();
  hubWriteGen.clear();
  hubWriteSeq.clear();
  activeBackend = custom;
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

async function readValidatedCache<T>(
  cleanHub: string,
  read: () => Promise<T | null>,
  validate: (raw: T) => boolean,
  remove: () => Promise<void>,
): Promise<T | null> {
  const readGen = getHubGen(cleanHub);
  const readAllGen = globalWriteGen;
  const readSeq = getHubWriteSeq(cleanHub);
  const raw = await read();
  if (raw === null) return null;
  if (!validate(raw)) {
    const canDelete =
      getHubGen(cleanHub) === readGen &&
      globalWriteGen === readAllGen &&
      getHubWriteSeq(cleanHub) === readSeq &&
      !inFlightWrites.has(cleanHub);
    if (canDelete) {
      await trackHubWrite(
        cleanHub,
        async (isCurrent) => {
          if (isCurrent()) await remove();
        },
        false,
      );
    }
    return null;
  }
  return raw;
}

export async function readShellCache(hubId: string | null): Promise<HubShellSnapshot | null> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return null;
  return readValidatedCache(
    cleanHub,
    () => backend().readShell(cleanHub),
    (raw) => isValidShellSnapshot(raw, cleanHub),
    () => backend().deleteShell(cleanHub),
  );
}

export async function readTimelineCache(
  hubId: string | null,
  sessionId: string | null,
): Promise<TimelineSnapshot | null> {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid) return null;
  const raw = await readValidatedCache(
    cleanHub,
    () => backend().readTimeline(cleanHub, cleanSid),
    (data) => isValidTimelineSnapshot(data, cleanHub, cleanSid),
    () => backend().deleteTimeline(timelineKey(cleanHub, cleanSid)),
  );
  if (!raw) return null;
  return {
    ...raw,
    timeline: normalizeOfflineTimeline(raw.timeline),
  };
}

export async function writeShellCacheNow(
  hubId: string | null,
  sessions: Session[],
  lastActiveId: string | null,
): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  await trackHubWrite(cleanHub, async (isCurrent) => {
    if (!isCurrent()) return;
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
  const key = timelineKey(cleanHub, cleanSid);
  await trackHubWrite(cleanHub, async (isCurrent) => {
    if (!isCurrent()) return;
    if (!compact) {
      await backend().deleteTimeline(key);
      return;
    }
    await backend().writeTimeline({
      schemaVersion: CACHE_SCHEMA_VERSION,
      key,
      hubId: cleanHub,
      sessionId: cleanSid,
      timeline: compact,
      updatedAt: Date.now(),
    });
    if (!isCurrent()) return;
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

/** 清空全部 Hub 持久化离线缓存：先递增代际、取消防抖写并等待在途写入收敛，防止残余数据回写。 */
export async function clearAllOfflineCache(): Promise<void> {
  await drainAllWritesForClear();
  await backend().clearAll();
}
