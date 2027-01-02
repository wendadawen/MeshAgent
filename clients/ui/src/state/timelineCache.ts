// 内存里保留最近打开过的会话时间线，按打开顺序与体积淘汰。
import type { EventEnvelope } from "../protocol";
import { mayMissBody } from "./streamWatch";
import { foldEvents } from "./timeline";
import type { Entry, Part, Timeline } from "./types";

const MAX_CACHED = 24;
const MAX_BYTES = 48 * 1024 * 1024;

type Timelines = Record<string, Timeline>;
/** 最近打开的会话排在最后。 */
const recent = new Set<string>();

const MAX_HYDRATION_GENS = 256;
/** 按 (hubId, sessionId) 维护离线水合代际号：线上加载、waiting_approval 清空、重连重置或删会话时递增作废旧回调。 */
const hydrationGens = new Map<string, number>();
let globalHydrationGen = 0;
let hydrationSeq = 0;
let hydrationEvictedUpTo = 0;

interface HydrationToken {
  global: number;
  session: number;
  capturedAt: number;
}

const hydrationKey = (hubId: string, sessionId: string) => `${hubId}\0${sessionId}`;

export function captureHydrationGen(hubId: string, sessionId: string): HydrationToken {
  return {
    global: globalHydrationGen,
    session: hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0,
    capturedAt: hydrationSeq,
  };
}

export function isHydrationCurrent(
  hubId: string,
  sessionId: string,
  token: HydrationToken,
): boolean {
  if (globalHydrationGen !== token.global) return false;
  const current = hydrationGens.get(hydrationKey(hubId, sessionId)) ?? 0;
  if (current !== token.session) return false;
  // 若该会话失效记录已因超出上限被淘汰，则早于淘汰水位的零代际令牌一律视为过期。
  if (current === 0 && token.capturedAt < hydrationEvictedUpTo) return false;
  return true;
}

export function invalidateSessionHydration(hubId: string | null, sessionId: string) {
  if (!hubId) return;
  const key = hydrationKey(hubId, sessionId);
  hydrationGens.delete(key);
  hydrationGens.set(key, (hydrationSeq += 1));
  while (hydrationGens.size > MAX_HYDRATION_GENS) {
    const oldest = hydrationGens.entries().next().value;
    if (!oldest) break;
    hydrationGens.delete(oldest[0]);
    if (oldest[1] > hydrationEvictedUpTo) hydrationEvictedUpTo = oldest[1];
  }
}

export function invalidateAllHydrations() {
  globalHydrationGen += 1;
  hydrationGens.clear();
  hydrationEvictedUpTo = 0;
}

const imageChars = (images: readonly { data_base64: string }[]) =>
  images.reduce((sum, img) => sum + img.data_base64.length, 0);

function partChars(part: Part): number {
  switch (part.kind) {
    case "text":
    case "think":
      return part.text.length;
    case "steer":
      return part.text.length + imageChars(part.images);
    case "tool":
      return part.input.length + (part.output?.length ?? 0);
    case "approval":
      return part.command.length + (part.reason?.length ?? 0);
    case "question":
      return part.items.reduce((sum, item) => sum + item.prompt.length, 0);
  }
}

/** 条目不可变，体积只算一次。 */
const sizes = new WeakMap<Entry, number>();
function entryBytes(entry: Entry): number {
  let bytes = sizes.get(entry);
  if (bytes === undefined) {
    const chars =
      entry.kind === "user"
        ? entry.text.length + imageChars(entry.images)
        : entry.kind === "turn"
          ? entry.parts.reduce((sum, part) => sum + 64 + partChars(part), 0)
          : 0;
    bytes = 192 + 2 * chars;
    sizes.set(entry, bytes);
  }
  return bytes;
}
const timelineBytes = (tl: Timeline) =>
  tl.entries.reduce((sum, entry) => sum + entryBytes(entry), 0);

export function touchTimeline(id: string) {
  recent.delete(id);
  recent.add(id);
}

export function forgetTimelines() {
  recent.clear();
  invalidateAllHydrations();
}

/** 超出数量或体积时先淘汰最久没打开的，当前会话始终保留。 */
export function pruneTimelines(timelines: Timelines, activeId: string | null): Timelines {
  for (const id of recent) if (!(id in timelines)) recent.delete(id);
  const ids = Object.keys(timelines);
  let count = ids.length;
  let bytes = ids.reduce((sum, id) => sum + timelineBytes(timelines[id]!), 0);
  if (count <= MAX_CACHED && bytes <= MAX_BYTES) return timelines;
  const next = { ...timelines };
  for (const id of [...ids.filter((x) => !recent.has(x)), ...recent]) {
    if (count <= MAX_CACHED && bytes <= MAX_BYTES) break;
    if (id === activeId) continue;
    count -= 1;
    bytes -= timelineBytes(next[id]!);
    delete next[id];
    recent.delete(id);
  }
  return next;
}

/** 保留已有内容继续显示，但下次查看前要向 Hub 重拉。 */
export const markStale = (tl: Timeline): Timeline => ({ ...tl, loaded: false, loadingMore: false });

/** 折叠一批实时事件。可能缺正文时不折叠，直接标为需重拉。 */
export function applyTimelineBatch(id: string, tl: Timeline, events: EventEnvelope[]): Timeline {
  if (!tl.loaded) return tl;
  const fresh = events.filter((env) => env.seq > tl.lastSeq);
  if (fresh.length === 0) return tl;
  if (mayMissBody(id, tl.open !== null, fresh)) return markStale(tl);
  const next = foldEvents(fresh, tl);
  // 折叠后发现缺了开头：游标留在最后可信的位置，重拉时才能正确衔接。
  return next.loaded ? next : markStale(tl);
}
