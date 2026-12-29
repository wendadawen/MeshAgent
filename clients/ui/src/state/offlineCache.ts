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
/** 维护全局与按 Hub 写入代际号、按 Hub 串行队列与按时间线键写序号，阻断乱序覆盖与删除竞态复活。 */
let globalWriteGen = 0;
const hubWriteGen = new Map<string, number>();
const hubWriteSeq = new Map<string, number>();
const hubWriteQueues = new Map<string, Promise<void>>();
const inFlightCounts = new Map<string, number>();
const keyWriteSeq = new Map<string, number>();
const activeTimelineKeys = new Map<string, number>();
let globalEvictQueue: Promise<void> = Promise.resolve();

const getHubGen = (hubId: string) => hubWriteGen.get(hubId) ?? 0;
const getHubWriteSeq = (hubId: string) => hubWriteSeq.get(hubId) ?? 0;
const getKeyWriteSeq = (key: string) => keyWriteSeq.get(key) ?? 0;

interface WriteGenOpts {
  bumpSeq?: boolean;
  fixedGen?: number;
  fixedAllGen?: number;
  timelineKey?: string;
}

function trackHubWrite(
  hubId: string,
  run: (isCurrent: () => boolean) => Promise<void>,
  opts: WriteGenOpts = {},
): Promise<void> {
  const { bumpSeq = true, fixedGen, fixedAllGen, timelineKey: tlKey } = opts;
  const gen = fixedGen ?? getHubGen(hubId);
  const allGen = fixedAllGen ?? globalWriteGen;
  if (bumpSeq) hubWriteSeq.set(hubId, getHubWriteSeq(hubId) + 1);
  if (tlKey) {
    keyWriteSeq.set(tlKey, getKeyWriteSeq(tlKey) + 1);
    activeTimelineKeys.set(tlKey, (activeTimelineKeys.get(tlKey) ?? 0) + 1);
  }
  const isCurrent = () => getHubGen(hubId) === gen && globalWriteGen === allGen;
  inFlightCounts.set(hubId, (inFlightCounts.get(hubId) ?? 0) + 1);
  const prev = hubWriteQueues.get(hubId) ?? Promise.resolve();
  const task = prev
    .catch(() => undefined)
    .then(async () => {
      try {
        await run(isCurrent);
      } catch {
        // 后端写入失败（如配额满/权限拒绝/中止）静默吞掉，避免泄漏 unhandledRejection
      }
    })
    .finally(() => {
      const nextCount = (inFlightCounts.get(hubId) ?? 1) - 1;
      if (nextCount <= 0) inFlightCounts.delete(hubId);
      else inFlightCounts.set(hubId, nextCount);
      if (tlKey) {
        const keyCount = (activeTimelineKeys.get(tlKey) ?? 1) - 1;
        if (keyCount <= 0) activeTimelineKeys.delete(tlKey);
        else activeTimelineKeys.set(tlKey, keyCount);
      }
      if (hubWriteQueues.get(hubId) === task) hubWriteQueues.delete(hubId);
    });
  hubWriteQueues.set(hubId, task);
  return task;
}

async function drainAllWritesForClear(): Promise<void> {
  globalWriteGen += 1;
  for (const h of new Set([
    ...hubWriteGen.keys(),
    ...Array.from(pendingWrites.values(), (v) => v.hubId),
    ...hubWriteQueues.keys(),
  ])) {
    hubWriteGen.set(h, getHubGen(h) + 1);
  }
  cancelAllCacheWrites();
  const pending = [...Array.from(hubWriteQueues.values()), globalEvictQueue];
  if (pending.length) await Promise.allSettled(pending);
}

const backend = (): OfflineCacheBackend => (activeBackend ??= createIndexedDbBackend());

export function setOfflineCacheBackend(custom: OfflineCacheBackend | null) {
  globalWriteGen += 1;
  cancelAllCacheWrites();
  hubWriteGen.clear();
  hubWriteSeq.clear();
  hubWriteQueues.clear();
  inFlightCounts.clear();
  keyWriteSeq.clear();
  activeTimelineKeys.clear();
  globalEvictQueue = Promise.resolve();
  activeBackend = custom;
}

function compareUpdatedDesc(a: number, b: number): number {
  const sa = Number.isFinite(a) ? a : Number.NEGATIVE_INFINITY;
  const sb = Number.isFinite(b) ? b : Number.NEGATIVE_INFINITY;
  if (sa === sb) return 0;
  return sa < sb ? 1 : -1;
}

function evictOverflowTimelines(hubId: string, isCurrent: () => boolean): Promise<void> {
  const allGen = globalWriteGen;
  const run = globalEvictQueue
    .catch(() => undefined)
    .then(async () => {
      if (!isCurrent() || globalWriteGen !== allGen) return;
      try {
        const store = backend();
        const seqSnapshot = new Map(keyWriteSeq);
        const all = (await store.listTimelineMeta()).sort((a, b) =>
          compareUpdatedDesc(a.updatedAt, b.updatedAt),
        );
        if (!isCurrent() || globalWriteGen !== allGen) return;
        const drop = new Set(
          all
            .filter((m) => m.hubId === hubId)
            .slice(MAX_TIMELINES_PER_HUB)
            .map((m) => m.key),
        );
        for (const stale of all.filter((m) => !drop.has(m.key)).slice(MAX_TOTAL_TIMELINES)) {
          drop.add(stale.key);
        }
        for (const key of drop) {
          if (!isCurrent() || globalWriteGen !== allGen) return;
          // 跳过快照期间有新写入或在途写的时间线，防止误删他端刚刷新的最新快照。
          if (activeTimelineKeys.has(key)) continue;
          if ((keyWriteSeq.get(key) ?? 0) !== (seqSnapshot.get(key) ?? 0)) continue;
          await store.deleteTimeline(key);
        }
      } catch {
        // 淘汰失败不影响主流程
      }
    });
  globalEvictQueue = run;
  return run;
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
  let raw: T | null;
  try {
    raw = await read();
  } catch {
    return null;
  }
  if (raw === null) return null;
  if (!validate(raw)) {
    const canDelete =
      getHubGen(cleanHub) === readGen &&
      globalWriteGen === readAllGen &&
      getHubWriteSeq(cleanHub) === readSeq &&
      !inFlightCounts.has(cleanHub);
    if (canDelete) {
      await trackHubWrite(
        cleanHub,
        async (isCurrent) => {
          if (isCurrent()) await remove();
        },
        { bumpSeq: false },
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

function writeShellCacheWithGen(
  cleanHub: string,
  sessions: Session[],
  lastActiveId: string | null,
  opts: WriteGenOpts = {},
): Promise<void> {
  return trackHubWrite(
    cleanHub,
    async (isCurrent) => {
      if (!isCurrent()) return;
      await backend().writeShell({
        schemaVersion: CACHE_SCHEMA_VERSION,
        hubId: cleanHub,
        sessions: sessions.slice(0, MAX_SESSIONS_IN_SHELL),
        lastActiveId: cleanId(lastActiveId) ?? null,
        updatedAt: Date.now(),
      });
    },
    opts,
  );
}

export async function writeShellCacheNow(
  hubId: string | null,
  sessions: Session[],
  lastActiveId: string | null,
): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  await writeShellCacheWithGen(cleanHub, sessions, lastActiveId);
}

function writeTimelineCacheWithGen(
  cleanHub: string,
  cleanSid: string,
  timeline: Timeline,
  opts: WriteGenOpts = {},
): Promise<void> {
  const compact = compactTimelineForCache(timeline);
  const key = timelineKey(cleanHub, cleanSid);
  return trackHubWrite(
    cleanHub,
    async (isCurrent) => {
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
      await evictOverflowTimelines(cleanHub, isCurrent);
    },
    { ...opts, timelineKey: key },
  );
}

export async function writeTimelineCacheNow(
  hubId: string | null,
  sessionId: string | null,
  timeline: Timeline,
): Promise<void> {
  const cleanHub = cleanId(hubId);
  const cleanSid = cleanId(sessionId);
  if (!cleanHub || !cleanSid || !timeline.loaded) return;
  await writeTimelineCacheWithGen(cleanHub, cleanSid, timeline);
}

function scheduleDebounced(
  key: string,
  hubId: string,
  delayMs: number,
  run: (gen: number, allGen: number) => Promise<void>,
) {
  const prev = pendingWrites.get(key);
  if (prev) clearTimeout(prev.timer);
  const gen = getHubGen(hubId);
  const allGen = globalWriteGen;
  const task = () => {
    if (getHubGen(hubId) !== gen || globalWriteGen !== allGen) return Promise.resolve();
    return run(gen, allGen);
  };
  pendingWrites.set(key, {
    hubId,
    task,
    timer: setTimeout(() => {
      pendingWrites.delete(key);
      void task().catch(() => undefined);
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
  scheduleDebounced(`shell:${cleanHub}`, cleanHub, SHELL_WRITE_DEBOUNCE_MS, (gen, allGen) =>
    writeShellCacheWithGen(cleanHub, sessions, lastActiveId, {
      fixedGen: gen,
      fixedAllGen: allGen,
    }),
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
    (gen, allGen) =>
      writeTimelineCacheWithGen(cleanHub, cleanSid, timeline, {
        fixedGen: gen,
        fixedAllGen: allGen,
      }),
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

/** 立即刷空全部在途防抖写入与已触发的异步落盘队列（同步启动入队，消除微任务延迟竞态窗）。 */
export async function flushOfflineCacheWrites(): Promise<void> {
  const tasks = Array.from(pendingWrites.values(), (v) => v.task);
  cancelAllCacheWrites();
  const started = tasks.map((fn) => {
    try {
      return fn();
    } catch {
      return Promise.resolve();
    }
  });
  const active = [...started, ...Array.from(hubWriteQueues.values()), globalEvictQueue];
  if (active.length) await Promise.allSettled(active);
}

/** 清理指定 Hub 的全部持久化离线缓存分桶，通过同 Hub 串行队列确保旧写失效、deleteHub 先于新代写执行。 */
export async function clearHubOfflineCache(hubId: string | null): Promise<void> {
  const cleanHub = cleanId(hubId);
  if (!cleanHub) return;
  const clearGen = getHubGen(cleanHub) + 1;
  hubWriteGen.set(cleanHub, clearGen);
  cancelHubCacheWrites(cleanHub);
  await trackHubWrite(
    cleanHub,
    async (isCurrent) => {
      if (isCurrent()) await backend().deleteHub(cleanHub);
    },
    { bumpSeq: true, fixedGen: clearGen },
  );
}

/** 清空全部 Hub 持久化离线缓存：先递增代际、取消防抖写并等待在途写入收敛，防止残余数据回写。 */
export async function clearAllOfflineCache(): Promise<void> {
  await drainAllWritesForClear();
  try {
    await backend().clearAll();
  } catch {
    // 清理异常静默忽略，防止阻断上层登出/重置流程
  }
}
