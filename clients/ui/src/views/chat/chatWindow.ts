// 对话虚拟窗口纯计算、前缀和缓存与视口锚点锁辅助：零反向依赖，统一贴底/自由滚动切窗公式。

import type { NotifyKind } from "../../bridge/interface";
import type { Entry } from "../../state/types";

export const CHAT_VIRTUAL_THRESHOLD = 24;
export const BOTTOM_EPSILON = 36;
export const ANCHOR_TOP_GAP = 24;
export const ANCHOR_BOTTOM_GAP = 32;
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

/** 计算并缓存条目纵坐标前缀和；按序列范围、首尾键与实测高度版本命中，避免流式增量每帧全量重建。 */
export function getCachedOffsets(
  cache: OffsetCache,
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  heightsVersion: number,
  firstSeq: number | null = null,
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
  searchNavTick?: number;
  notificationTarget?: ScrollNotificationTarget | null;
  onLoadEarlier: () => void;
  onNotificationTargetApplied?: (id: number) => void;
  onUserInteract?: () => void;
}

interface ViewportAnchor {
  key: string;
  /** 锚点节点在滚动内容坐标系中的顶边位置：(node.top - box.top) + box.scrollTop。
   * 用户自由滚动时该坐标严格不变，仅在节点上方发生真实布局位移时改变，彻底杜绝惯性滑动被旧锚点拽回。 */
  docTop: number;
}

const escAttr = (v: string) =>
  typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(v)
    : v.replace(/\\/g, "\\\\").replace(/"/g, '\\"');

export function resolveAnchor(area: HTMLDivElement, target: ScrollNotificationTarget | null) {
  const q = (sel: string, root: ParentNode = area) => root.querySelector<HTMLElement>(sel);
  // 默认普通打开/切入会话直接落底；仅在显式通知目标驱动时才定向定位具体卡片或错误区。
  if (!target) return null;
  if (target.kind === "approval" || target.kind === "question") {
    const exact = target.requestId
      ? q(`[data-request-id="${escAttr(target.requestId)}"][data-needs-input]`)
      : null;
    return exact ?? q("[data-needs-input]") ?? q("[data-reply-start]");
  }
  if (target.kind === "failed") {
    const turn = target.turnId ? q(`[data-turn-id="${escAttr(target.turnId)}"]`) : null;
    if (turn) return q("[data-turn-error]", turn) ?? turn;
    const errors = area.querySelectorAll<HTMLElement>("[data-turn-error]");
    return errors.length > 0 ? (errors[errors.length - 1] ?? null) : null;
  }
  const turn = target.turnId ? q(`[data-turn-id="${escAttr(target.turnId)}"]`) : null;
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

export const entryNodes = (flowEl: HTMLDivElement) =>
  Array.from(flowEl.children).filter(
    (c): c is HTMLElement => c instanceof HTMLElement && Boolean(c.dataset.entryKey),
  );

/** 按 data-entry-key 在消息流中精确查找已挂载条目节点，避免各模块重复拼接选择器。 */
export function findEntryNode(flowEl: HTMLDivElement | null, key: string): HTMLElement | null {
  if (!flowEl || !key) return null;
  return flowEl.querySelector<HTMLElement>(`[data-entry-key="${escAttr(key)}"]`);
}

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
  // 尚未测到容器时估算一屏，不能让缓存历史全量挂载。
  const effectiveVh = viewHeight > 0 ? viewHeight : 800;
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
    const effectiveTop = anchorTail ? maxTop : Math.min(maxTop, Math.max(0, scrollTop));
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
  if (!params.freeReading) {
    return computeChatWindow(entries, heights, params.winTop, viewHeight, anchorTail, windowFocus, {
      narrow,
      offsets: table,
    });
  }
  const { prevRange, anchorIndex } = params;
  const prevValid =
    params.prevVirtualized &&
    prevRange.start >= 0 &&
    prevRange.start <= prevRange.end &&
    prevRange.end < n &&
    (anchorIndex < 0 || (anchorIndex >= prevRange.start && anchorIndex <= prevRange.end));
  if (!params.winChanged && prevValid) {
    const wasAtTail = params.prevLen > 0 && prevRange.end >= params.prevLen - 1;
    const effectiveVh = viewHeight > 0 ? viewHeight : 800;
    const overscan = getOverscanPx(effectiveVh, narrow);
    const tailGap = (table.offsets[n - 1] ?? 0) - (table.offsets[prevRange.end] ?? 0);
    // 原本贴着末尾时顺延包含少量新尾条，并锁定上方垫片高度防后台 heightsVersion 微抖。
    const nextEnd = wasAtTail && tailGap <= overscan ? n - 1 : Math.min(n - 1, prevRange.end);
    const next = buildRangeForBounds(prevRange.start, nextEnd, entries, heights, table);
    return { ...next, topPx: prevRange.topPx };
  }
  // 自由阅读切窗或首次跨过虚拟化阈值时统一以实时滚动坐标为基准，避免任何滞后 winTop 甩偏视口。
  const next = computeChatWindow(entries, heights, params.liveScrollTop, viewHeight, false, null, {
    narrow,
    offsets: table,
  });
  if (anchorIndex >= 0 && anchorIndex < n && (anchorIndex < next.start || anchorIndex > next.end)) {
    const anchorTop = table.offsets[anchorIndex] ?? 0;
    const centered = computeChatWindow(entries, heights, anchorTop, viewHeight, false, null, {
      narrow,
      offsets: table,
    });
    const start = Math.min(centered.start, anchorIndex);
    const end = Math.max(centered.end, anchorIndex);
    return buildRangeForBounds(start, end, entries, heights, table);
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

/** 捕获当前视口最顶部的可见条目及其文档坐标系顶边位置，单节点只测一次 Rect。 */
export function captureViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
): ViewportAnchor | null {
  if (!flowEl) return null;
  const items = entryNodes(flowEl);
  if (items.length === 0) return null;
  const boxRect = scrollEl.getBoundingClientRect();
  const boxTop = boxRect.top;
  const boxBottom = boxRect.height > 0 ? boxRect.bottom : boxTop + scrollEl.clientHeight;
  const baseTop = scrollEl.scrollTop - boxTop;
  for (const node of items) {
    const rect = node.getBoundingClientRect();
    if (rect.bottom > boxTop + 1) {
      // 若所有已挂载节点都落在视口下方（如拖动滚动条跳进顶部垫片空白区），绝不捕获视口外远方节点。
      if (boxBottom > boxTop && rect.top >= boxBottom) return null;
      const key = node.dataset.entryKey;
      if (!key) continue;
      return { key, docTop: rect.top + baseTop };
    }
  }
  return null;
}

/** 仅按文档坐标系纯布局位移回补 scrollTop（与用户并发惯性滚动严格解耦），消除虚拟切窗、图片加载与翻页跳动。 */
export function alignToViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  anchor: ViewportAnchor | null,
  prevScrollTop?: number,
): boolean | null {
  // null 表示找不到锚点；false 表示节点上方无布局位移，无需改动 scrollTop。
  if (!flowEl || !anchor) return null;
  const node = findEntryNode(flowEl, anchor.key);
  if (!node) return null;
  const boxTop = scrollEl.getBoundingClientRect().top;
  const curTop = scrollEl.scrollTop;
  const nextDocTop = node.getBoundingClientRect().top - boxTop + curTop;
  const drift = nextDocTop - anchor.docTop;
  anchor.docTop = nextDocTop;
  if (Math.abs(drift) < 1) return false;
  // 若总高骤减导致浏览器先把 scrollTop 被动夹到新底边，必须以夹前位置为基线回补，避免双倍扣减甩飞视口。
  const hasMetrics = scrollEl.scrollHeight > 0 && scrollEl.clientHeight > 0;
  const maxTop = hasMetrics
    ? Math.max(0, scrollEl.scrollHeight - scrollEl.clientHeight)
    : Number.POSITIVE_INFINITY;
  const clampedByShrink =
    hasMetrics &&
    prevScrollTop !== undefined &&
    prevScrollTop > maxTop + 1 &&
    curTop < prevScrollTop &&
    Math.abs(curTop - maxTop) <= 2;
  const baseTop = clampedByShrink ? prevScrollTop : curTop;
  const targetTop = Math.max(0, Math.min(maxTop, baseTop + drift));
  if (Math.abs(targetTop - curTop) < 1) return false;
  scrollEl.scrollTop = targetTop;
  return true;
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
  };
}

export type ChatScrollState = ReturnType<typeof createChatScrollState>;
