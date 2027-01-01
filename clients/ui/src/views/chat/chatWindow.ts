// 对话虚拟窗口纯计算、前缀和缓存与视口锚点锁辅助：零反向依赖，统一贴底/自由滚动切窗公式。

import type { NotifyKind } from "../../bridge/interface";
import { escapeCssIdent } from "../../lib/utils";
import type { Entry } from "../../state/types";
import {
  alignToViewportAnchor,
  ANCHOR_BOTTOM_GAP,
  ANCHOR_TOP_GAP,
  captureViewportAnchor,
  entryNodes,
  findEntryNode,
  findSearchHitRect,
  type ViewportAnchor,
} from "./chatViewportAnchor";

export {
  alignToViewportAnchor,
  ANCHOR_BOTTOM_GAP,
  ANCHOR_TOP_GAP,
  captureViewportAnchor,
  entryNodes,
  findEntryNode,
  findSearchHitRect,
  type ViewportAnchor,
};

export const CHAT_VIRTUAL_THRESHOLD = 24;
export const BOTTOM_EPSILON = 36;
const WIDE_OVERSCAN_PX = 900;
const NARROW_MIN_OVERSCAN_PX = 480;
const MAX_HEIGHT_CACHE = 2000;

/** 按条目类型给出贴近真实排版的首帧估算高度，缩小虚拟化前后的高度跳差。 */
export const estimateEntryHeight = (entry: Entry): number =>
  entry.kind === "turn" ? 320 : entry.kind === "user" ? 76 : 56;

export const entryHeight = (entry: Entry, heights: ReadonlyMap<string, number>): number =>
  heights.get(entry.key) ?? estimateEntryHeight(entry);

interface OffsetTable {
  offsets: number[];
  total: number;
}

interface OffsetCache {
  firstSeq: number | null;
  length: number;
  headKey: string | null;
  tailKey: string | null;
  heightsVersion: number;
  table: OffsetTable;
}

function createOffsetCache(): OffsetCache {
  return {
    firstSeq: null,
    length: -1,
    headKey: null,
    tailKey: null,
    heightsVersion: -1,
    table: { offsets: [], total: 0 },
  };
}

/** 计算并缓存条目纵坐标前缀和；流式尾条高度变化或尾追加时 O(1) 增量更新，避免每帧全量 O(N) 重建。 */
export function getCachedOffsets(
  cache: OffsetCache,
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  heightsVersion: number,
  firstSeq: number | null = null,
  lastChangedHeightKey: string | null = null,
): OffsetTable {
  const length = entries.length;
  const headKey = length > 0 ? (entries[0]?.key ?? null) : null;
  const tailKey = length > 0 ? (entries[length - 1]?.key ?? null) : null;
  if (
    cache.firstSeq === firstSeq &&
    cache.length === length &&
    cache.headKey === headKey &&
    cache.tailKey === tailKey &&
    cache.heightsVersion === heightsVersion
  ) {
    return cache.table;
  }
  // 仅尾条高度变动时，0..n-1 的起始偏移均不变，仅 O(1) 重算 total。
  if (
    length > 0 &&
    cache.firstSeq === firstSeq &&
    cache.length === length &&
    cache.headKey === headKey &&
    cache.tailKey === tailKey &&
    cache.heightsVersion === heightsVersion - 1 &&
    lastChangedHeightKey !== null &&
    lastChangedHeightKey === tailKey &&
    cache.table.offsets.length === length
  ) {
    const tailOffset = cache.table.offsets[length - 1] ?? 0;
    cache.table.total = tailOffset + entryHeight(entries[length - 1]!, heights);
    cache.heightsVersion = heightsVersion;
    return cache.table;
  }
  // 尾部新增 1 条且高度版本未变时 O(1) 追加，不重建前缀和数组。
  if (
    length > 1 &&
    cache.firstSeq === firstSeq &&
    cache.length === length - 1 &&
    cache.headKey === headKey &&
    cache.tailKey === (entries[length - 2]?.key ?? null) &&
    cache.heightsVersion === heightsVersion &&
    cache.table.offsets.length === length - 1
  ) {
    const nextOffset = cache.table.total;
    cache.table.offsets.push(nextOffset);
    cache.table.total = nextOffset + entryHeight(entries[length - 1]!, heights);
    cache.length = length;
    cache.tailKey = tailKey;
    return cache.table;
  }
  const table = buildOffsets(entries, heights);
  Object.assign(cache, { firstSeq, length, headKey, tailKey, heightsVersion, table });
  return table;
}

/** 二分查找首个底边 ≥ minTop 的条目索引（offsets 单调递增）。 */
function binaryFindStart(
  offsets: readonly number[],
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  minTop: number,
): number {
  let lo = 0;
  let hi = entries.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid]! + entryHeight(entries[mid]!, heights) < minTop) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** 二分查找最后一个顶边 ≤ maxBottom 的条目索引。 */
function binaryFindEnd(offsets: readonly number[], start: number, maxBottom: number): number {
  let lo = start;
  let hi = offsets.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >>> 1;
    if (offsets[mid]! <= maxBottom) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

export function getOverscanPx(viewHeight: number, narrow = false): number {
  if (narrow)
    return Math.max(NARROW_MIN_OVERSCAN_PX, Math.round(viewHeight > 0 ? viewHeight : 800));
  return WIDE_OVERSCAN_PX;
}

export interface ChatWindowRange {
  start: number;
  end: number;
  topPx: number;
  bottomPx: number;
}

export interface ScrollNotificationTarget {
  id: number;
  kind: NotifyKind;
  turnId?: string;
  requestId?: string;
}

export interface ChatScrollOptions {
  entries: readonly Entry[];
  firstSeq: number | null;
  lastSeq: number;
  loaded: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  loadEarlierFailed?: boolean;
  connected?: boolean;
  visible?: boolean;
  narrow?: boolean;
  /** 非空时开启 32 条非贴底会话滚动位置记忆（通常为 `${hubId}:${sessionId}`）。 */
  memoryKey?: string;
  activeMatchKey?: string | null;
  activeMatchPartId?: string | null;
  activeMatchQuery?: string;
  searchNavTick?: number;
  notificationTarget?: ScrollNotificationTarget | null;
  onLoadEarlier: () => void;
  onNotificationTargetApplied?: (id: number) => void;
  onUserInteract?: () => void;
}

export function resolveAnchor(area: HTMLDivElement, target: ScrollNotificationTarget | null) {
  const q = (sel: string, root: ParentNode = area) => root.querySelector<HTMLElement>(sel);
  // 默认普通打开/切入会话直接落底；仅在显式通知目标驱动时才定向定位具体卡片或错误区。
  if (!target) return null;
  if (target.kind === "approval" || target.kind === "question") {
    const exact = target.requestId
      ? q(`[data-request-id="${escapeCssIdent(target.requestId)}"][data-needs-input]`)
      : null;
    return exact ?? q("[data-needs-input]") ?? q("[data-reply-start]");
  }
  if (target.kind === "failed") {
    const turn = target.turnId ? q(`[data-turn-id="${escapeCssIdent(target.turnId)}"]`) : null;
    if (turn) return q("[data-turn-error]", turn) ?? turn;
    const errors = area.querySelectorAll<HTMLElement>("[data-turn-error]");
    return errors.length > 0 ? (errors[errors.length - 1] ?? null) : null;
  }
  const turn = target.turnId ? q(`[data-turn-id="${escapeCssIdent(target.turnId)}"]`) : null;
  return turn
    ? (q("[data-turn-reply-start]", turn) ?? q("[data-reply-start]", turn) ?? turn)
    : q("[data-reply-start]");
}

export function findFocusIndex(
  entries: readonly Entry[],
  matchKey: string | null,
  target: ScrollNotificationTarget | null,
) {
  const idx = matchKey
    ? entries.findIndex((e) => e.key === matchKey)
    : target?.turnId
      ? entries.findIndex((e) => e.kind === "turn" && e.turnId === target.turnId)
      : target?.requestId
        ? entries.findIndex(
            (e) =>
              e.kind === "turn" &&
              e.parts.some(
                (p) =>
                  (p.kind === "approval" || p.kind === "question") && p.id === target.requestId,
              ),
          )
        : -1;
  return idx === -1 ? null : idx;
}

export const distBottom = (el: HTMLDivElement) => el.scrollHeight - el.scrollTop - el.clientHeight;

function buildOffsets(entries: readonly Entry[], heights: ReadonlyMap<string, number>) {
  const offsets = new Array<number>(entries.length);
  let y = 0;
  for (let i = 0; i < entries.length; i += 1) {
    offsets[i] = y;
    y += entryHeight(entries[i]!, heights);
  }
  return { offsets, total: y };
}

/** 计算当前可视窗口与前后缓冲区间；贴底与自由滚动共用同一高度公式，支持前缀和缓存与二分定位。 */
export function computeChatWindow(
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  scrollTop: number,
  viewHeight: number,
  anchorTail: boolean,
  focusIndex: number | null,
  opts?: { narrow?: boolean; offsets?: OffsetTable },
): ChatWindowRange {
  const n = entries.length;
  if (n === 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  if (n <= CHAT_VIRTUAL_THRESHOLD) {
    return { start: 0, end: n - 1, topPx: 0, bottomPx: 0 };
  }
  // 尚未测到容器或入参异常（NaN/Infinity）时安全兜底，避免窗口坍缩为 [0, 0]。
  const effectiveVh = Number.isFinite(viewHeight) && viewHeight > 0 ? viewHeight : 800;
  const safeScrollTop = Number.isFinite(scrollTop) ? scrollTop : 0;
  const overscan = getOverscanPx(effectiveVh, Boolean(opts?.narrow));
  const { offsets, total } = opts?.offsets ?? buildOffsets(entries, heights);
  const hAt = (i: number) => entryHeight(entries[i]!, heights);
  let start: number;
  let end: number;
  if (focusIndex !== null && focusIndex >= 0 && focusIndex < n) {
    start = Math.max(0, focusIndex - 10);
    end = Math.min(n - 1, focusIndex + 16);
  } else {
    const maxTop = Math.max(0, total - effectiveVh);
    const effectiveTop = anchorTail ? maxTop : Math.min(maxTop, Math.max(0, safeScrollTop));
    const minTop = Math.max(0, effectiveTop - overscan);
    const maxBottom = anchorTail ? total : effectiveTop + effectiveVh + overscan;
    start = binaryFindStart(offsets, entries, heights, minTop);
    if (anchorTail) {
      end = n - 1;
    } else {
      end =
        effectiveTop + effectiveVh >= total - overscan
          ? n - 1
          : binaryFindEnd(offsets, start, maxBottom);
    }
  }
  const topPx = Math.round(offsets[start] ?? 0);
  const bottomPx =
    end >= n - 1 ? 0 : Math.round(Math.max(0, total - ((offsets[end] ?? 0) + hAt(end))));
  return { start, end, topPx, bottomPx };
}

function buildRangeForBounds(
  start: number,
  end: number,
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  table: OffsetTable,
): ChatWindowRange {
  const n = entries.length;
  if (n === 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  const safeStart = Math.max(0, Math.min(start, n - 1));
  const safeEnd = Math.max(safeStart, Math.min(end, n - 1));
  const hEnd = entryHeight(entries[safeEnd]!, heights);
  const topPx = Math.round(table.offsets[safeStart] ?? 0);
  const bottomPx =
    safeEnd >= n - 1
      ? 0
      : Math.round(Math.max(0, table.total - ((table.offsets[safeEnd] ?? 0) + hEnd)));
  return { start: safeStart, end: safeEnd, topPx, bottomPx };
}

/** 自由阅读态的稳定窗口解析：尾部流式吐字或新消息到来时锁定已挂载起点与上方垫片，杜绝滞后坐标乱切窗。 */
export function resolveChatWindow(params: {
  entries: readonly Entry[];
  heights: ReadonlyMap<string, number>;
  offsets?: OffsetTable;
  viewHeight: number;
  narrow: boolean;
  anchorTail: boolean;
  windowFocus: number | null;
  freeReading: boolean;
  winTop: number;
  winChanged: boolean;
  liveScrollTop: number;
  anchorIndex: number;
  prevRange: ChatWindowRange;
  prevVirtualized: boolean;
  prevLen: number;
}): ChatWindowRange {
  const { entries, heights, offsets, viewHeight, narrow, anchorTail, windowFocus } = params;
  const n = entries.length;
  if (n === 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  if (n <= CHAT_VIRTUAL_THRESHOLD) {
    return { start: 0, end: n - 1, topPx: 0, bottomPx: 0 };
  }
  const table = offsets ?? buildOffsets(entries, heights);
  const safeWinTop = Number.isFinite(params.winTop) ? params.winTop : 0;
  const safeLiveScrollTop = Number.isFinite(params.liveScrollTop) ? params.liveScrollTop : 0;
  if (!params.freeReading) {
    return computeChatWindow(entries, heights, safeWinTop, viewHeight, anchorTail, windowFocus, {
      narrow,
      offsets: table,
    });
  }
  const { prevRange, anchorIndex } = params;
  const effectiveVh = Number.isFinite(viewHeight) && viewHeight > 0 ? viewHeight : 800;
  const prevInBounds =
    params.prevVirtualized &&
    prevRange.start >= 0 &&
    prevRange.start <= prevRange.end &&
    prevRange.end < n;
  const prevMountedTop = prevInBounds ? (table.offsets[prevRange.start] ?? 0) : 0;
  const prevEndEntry = prevInBounds ? entries[prevRange.end] : undefined;
  const prevMountedBot = prevInBounds
    ? (table.offsets[prevRange.end] ?? 0) + (prevEndEntry ? entryHeight(prevEndEntry, heights) : 0)
    : 0;
  const liveInsidePrev =
    safeLiveScrollTop + effectiveVh > prevMountedTop && safeLiveScrollTop < prevMountedBot;
  // 锚点失效（anchorIndex < 0）时必须验证实时滚动位置仍落在旧窗口内，避免高 scrollTop 复用陈旧 [0..15] 窗口。
  const prevValid =
    prevInBounds &&
    (anchorIndex >= 0
      ? anchorIndex >= prevRange.start && anchorIndex <= prevRange.end
      : liveInsidePrev);
  if (!params.winChanged && prevValid) {
    const wasAtTail = params.prevLen > 0 && prevRange.end >= params.prevLen - 1;
    const overscan = getOverscanPx(effectiveVh, narrow);
    const tailGap = (table.offsets[n - 1] ?? 0) - (table.offsets[prevRange.end] ?? 0);
    // 原本贴着末尾时顺延包含少量新尾条，并锁定上方垫片高度防后台 heightsVersion 微抖。
    const nextEnd = wasAtTail && tailGap <= overscan ? n - 1 : Math.min(n - 1, prevRange.end);
    const next = buildRangeForBounds(prevRange.start, nextEnd, entries, heights, table);
    return { ...next, topPx: prevRange.topPx };
  }
  // 自由阅读切窗或首次跨过虚拟化阈值时统一以实时滚动坐标为基准，避免任何滞后 winTop 甩偏视口。
  const next = computeChatWindow(entries, heights, safeLiveScrollTop, viewHeight, false, null, {
    narrow,
    offsets: table,
  });
  const overscan = getOverscanPx(effectiveVh, narrow);
  if (anchorIndex >= 0 && anchorIndex < n && (anchorIndex < next.start || anchorIndex > next.end)) {
    const anchorTop = table.offsets[anchorIndex] ?? 0;
    // 仅当锚点仍靠近当前视口（如高度微变触发小幅切窗）时才扩展保留，防止大幅跳滚与 reconcileVirtualLayout 乒乓死循环。
    if (Math.abs(anchorTop - safeLiveScrollTop) <= effectiveVh + overscan) {
      const centered = computeChatWindow(entries, heights, anchorTop, viewHeight, false, null, {
        narrow,
        offsets: table,
      });
      const start = Math.min(centered.start, anchorIndex);
      const end = Math.max(centered.end, anchorIndex);
      return buildRangeForBounds(start, end, entries, heights, table);
    }
  }
  return next;
}

export function sameWindowIndices(a: ChatWindowRange, b: ChatWindowRange): boolean {
  return a.start === b.start && a.end === b.end;
}

/** 按 LRU 淘汰记录实测条目高度，返回高度是否真实变化（差值 ≥ 2px 或首次记录）。 */
export function recordEntryHeight(
  heights: Map<string, number>,
  key: string,
  measured: number,
): boolean {
  const prev = heights.get(key);
  const changed = prev === undefined || Math.abs(prev - measured) >= 2;
  if (prev !== undefined) heights.delete(key);
  heights.set(key, measured);
  while (heights.size > MAX_HEIGHT_CACHE) {
    const oldest = heights.keys().next().value;
    if (oldest === undefined) break;
    heights.delete(oldest);
  }
  return changed;
}

/** 静默采集已挂载条目的真实高度写入缓存（优先读不受 transform 影响的 offsetHeight，jsdom 退回 Rect）。 */
export function measureEntryHeights(flowEl: HTMLDivElement, heights: Map<string, number>): boolean {
  let changed = false;
  for (const child of entryNodes(flowEl)) {
    const key = child.dataset.entryKey;
    if (!key) continue;
    const raw = child.offsetHeight > 0 ? child.offsetHeight : child.getBoundingClientRect().height;
    const measured = Math.ceil(raw);
    if (measured <= 0) continue;
    if (recordEntryHeight(heights, key, measured)) changed = true;
  }
  return changed;
}

export interface PrependAnchorCandidate {
  key: string;
  offsetTop: number;
  offsetBottom: number;
  docTop: number;
  single: boolean;
}

export interface PrependAnchor {
  candidates: PrependAnchorCandidate[];
  scrollHeight: number;
}

/** 捕获前插双候选锚点 [primary, backup]；首条为跨页未起头回合（!hasStart）时优先选稳定次条防合并丢锚。 */
export function capturePrependAnchor(
  el: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  entries?: readonly Entry[],
): PrependAnchor {
  const items = flowEl ? entryNodes(flowEl) : [];
  if (items.length === 0) return { candidates: [], scrollHeight: el.scrollHeight };
  const splitHeadKey =
    entries && entries[0]?.kind === "turn" && !entries[0].hasStart ? entries[0].key : null;
  const boxRect = el.getBoundingClientRect();
  const boxTop = boxRect.top;
  const boxBottom = boxRect.height > 0 ? boxRect.bottom : boxTop + el.clientHeight;
  const hasViewport = boxBottom > boxTop;
  const baseTop = el.scrollTop - boxTop;
  const isVis = (n: HTMLElement) => {
    const r = n.getBoundingClientRect();
    if (r.height > 0) return r.bottom > boxTop + 1 && (!hasViewport || r.top < boxBottom);
    const bot = n.offsetTop + n.offsetHeight;
    return (
      bot > el.scrollTop && (el.clientHeight <= 0 || n.offsetTop < el.scrollTop + el.clientHeight)
    );
  };
  // 视口落在顶部虚拟空白垫片区（尚无可见已挂载条目）时不捕获远方旧窗节点，待切窗后由 viewAnchor 接管。
  if (hasViewport && !items.some(isVis)) {
    return { candidates: [], scrollHeight: el.scrollHeight };
  }
  const ordered: HTMLElement[] = [];
  const add = (list: HTMLElement[]) => {
    for (const n of list) if (!ordered.includes(n)) ordered.push(n);
  };
  const primary = splitHeadKey
    ? items.filter((n) => n.dataset.entryKey !== splitHeadKey)
    : items.slice(1);
  add(primary.filter(isVis));
  if (!splitHeadKey && isVis(items[0]!)) add([items[0]!]);
  add(primary);
  add(items);
  const candidates = ordered
    .filter((n) => Boolean(n.dataset.entryKey))
    .slice(0, 2)
    .map((node) => ({
      key: node.dataset.entryKey!,
      offsetTop: node.offsetTop,
      offsetBottom: node.offsetTop + node.offsetHeight,
      docTop: node.getBoundingClientRect().top + baseTop,
      single: items.length === 1,
    }));
  return { candidates, scrollHeight: el.scrollHeight };
}

export function computePrependDelta(
  el: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  anchor: PrependAnchor | null,
  lastScrollH: number,
) {
  if (anchor && anchor.candidates.length > 0) {
    const boxTop = el.getBoundingClientRect().top;
    for (const c of anchor.candidates) {
      const node = findEntryNode(flowEl, c.key);
      if (!node) continue;
      if (node.offsetTop || node.offsetHeight || c.offsetTop || c.offsetBottom) {
        return c.single
          ? node.offsetTop + node.offsetHeight - c.offsetBottom
          : node.offsetTop - c.offsetTop;
      }
      return node.getBoundingClientRect().top - boxTop + el.scrollTop - c.docTop;
    }
  }
  const baseH = anchor?.scrollHeight ?? lastScrollH;
  return baseH > 0 ? el.scrollHeight - baseH : 0;
}

/** 每个会话只创建一次；滚动、手势与异步测量共享同一份状态。 */
export function createChatScrollState(firstSeq: number | null, lastSeq: number, count: number) {
  return {
    stick: true,
    jumping: false,
    jumpTarget: 0,
    touch: "idle" as "idle" | "hold" | "deferred" | "scrolled",
    touchX: null as number | null,
    touchY: null as number | null,
    touchStartTop: null as number | null,
    topPullFired: false,
    lastAutoFillKey: null as string | null,
    autoFillPages: 0,
    prevLoaded: false,
    lastClientH: 0,
    lastScrollH: 0,
    lastScrollTop: 0,
    programmaticTop: null as number | null,
    followRaf: null as number | null,
    windowRaf: null as number | null,
    resizeRaf: null as number | null,
    skipRaf: null as number | null,
    collapseRaf: null as number | null,
    suppressTopTimer: null as number | null,
    suppressFollowRaf: null as number | null,
    jumpTimer: null as number | null,
    skipPin: false,
    suppressFollow: false,
    suppressTopLoad: false,
    pendingAnchor: null as PrependAnchor | null,
    viewAnchor: null as ViewportAnchor | null,
    prevFirstSeq: firstSeq,
    prevLastSeq: lastSeq,
    prevTailSig: "",
    prevEntryCount: count,
    opened: false,
    prevVisible: false,
    resumedVisible: false,
    appliedTargetId: null as number | null,
    lastMatchKey: null as string | null,
    heights: new Map<string, number>(),
    heightsVersion: 0,
    lastChangedHeightKey: null as string | null,
    offsetCache: createOffsetCache() as OffsetCache,
    focusKey: null as string | null,
    focusIndex: null as number | null,
    vh: 0,
    range: { start: 0, end: -1, topPx: 0, bottomPx: 0 } as ChatWindowRange,
    appliedWinTop: 0,
    appliedWinVh: 0,
    appliedWinEpoch: 0,
    appliedVirtualized: false,
    appliedLen: count,
    reconcileLastSig: null as string | null,
    reconcileStreak: 0,
  };
}

export type ChatScrollState = ReturnType<typeof createChatScrollState>;
