// 对话虚拟窗口纯计算与视口锚点锁辅助：统一贴底/自由滚动切窗公式，消除估算高度跳动与双倍补偿。

import type { NotifyKind } from "../../bridge/interface";
import type { Entry } from "../../state/types";
import {
  binaryFindEnd,
  binaryFindStart,
  createOffsetCache,
  type OffsetCache,
  type OffsetTable,
} from "./chatScrollObserver";

export const CHAT_VIRTUAL_THRESHOLD = 24;
export const ESTIMATED_ENTRY_H = 160;
const WIDE_OVERSCAN_PX = 900;
const NARROW_MIN_OVERSCAN_PX = 480;
const MAX_HEIGHT_CACHE = 2000;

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

export const escAttr = (v: string) =>
  typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(v)
    : v.replace(/\\/g, "\\\\").replace(/"/g, '\\"');

export function resolveAnchor(area: HTMLDivElement, target: ScrollNotificationTarget | null) {
  const q = (sel: string, root: ParentNode = area) => root.querySelector<HTMLElement>(sel);
  if (!target) return q("[data-needs-input]") ?? q("[data-reply-start]");
  if (target.kind === "approval" || target.kind === "question") {
    const exact = target.requestId
      ? q(`[data-request-id="${escAttr(target.requestId)}"][data-needs-input]`)
      : null;
    return exact ?? q("[data-needs-input]") ?? q("[data-reply-start]");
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

export function buildOffsets(entries: readonly Entry[], heights: ReadonlyMap<string, number>) {
  const offsets = new Array<number>(entries.length);
  let y = 0;
  for (let i = 0; i < entries.length; i += 1) {
    offsets[i] = y;
    y += heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;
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
  const hAt = (i: number) => heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;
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

export function buildRangeForBounds(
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
  const hEnd = heights.get(entries[safeEnd]!.key) ?? ESTIMATED_ENTRY_H;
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
    // 原本贴着末尾时顺延包含少量新尾条，但绝不改动已挂载起点 start 与上方垫片。
    const nextEnd = wasAtTail && tailGap <= overscan ? n - 1 : Math.min(n - 1, prevRange.end);
    return buildRangeForBounds(prevRange.start, nextEnd, entries, heights, table);
  }
  // 首次跨过虚拟化阈值或旧窗口已失效时，必须用实时滚动坐标而非滞后 winTop，避免被拽回顶部 0。
  const targetTop = params.winChanged && prevValid ? params.winTop : params.liveScrollTop;
  const next = computeChatWindow(entries, heights, targetTop, viewHeight, false, null, {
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

/** 静默采集已挂载条目的真实高度写入缓存，绝不直接改动 scrollTop。 */
export function measureEntryHeights(flowEl: HTMLDivElement, heights: Map<string, number>): boolean {
  let changed = false;
  for (const child of entryNodes(flowEl)) {
    const key = child.dataset.entryKey;
    if (!key) continue;
    const measured = Math.ceil(child.getBoundingClientRect().height);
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
  const node = entryNodes(flowEl).find((n) => n.dataset.entryKey === anchor.key);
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

export function capturePrependAnchor(el: HTMLDivElement, flowEl: HTMLDivElement | null) {
  const items = flowEl ? entryNodes(flowEl) : [];
  const picked =
    items.find((n, i) => i > 0 && n.offsetTop + n.offsetHeight > el.scrollTop) ??
    items.find((n) => n.offsetTop + n.offsetHeight > el.scrollTop) ??
    items[0];
  return {
    key: picked?.dataset.entryKey ?? null,
    offsetTop: picked?.offsetTop ?? 0,
    offsetBottom: picked ? picked.offsetTop + picked.offsetHeight : 0,
    single: items.length === 1,
    scrollHeight: el.scrollHeight,
  };
}

type PrependAnchor = ReturnType<typeof capturePrependAnchor>;

export function computePrependDelta(
  el: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  anchor: PrependAnchor | null,
  lastScrollH: number,
) {
  const node =
    anchor?.key && flowEl
      ? entryNodes(flowEl).find((n) => n.dataset.entryKey === anchor.key)
      : null;
  if (node && anchor) {
    return anchor.single
      ? node.offsetTop + node.offsetHeight - anchor.offsetBottom
      : node.offsetTop - anchor.offsetTop;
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
    touchY: null as number | null,
    touchStartTop: null as number | null,
    lastClientH: 0,
    lastScrollH: 0,
    lastScrollTop: 0,
    programmaticTop: null as number | null,
    followRaf: null as number | null,
    windowRaf: null as number | null,
    resizeRaf: null as number | null,
    skipRaf: null as number | null,
    suppressTopRaf: null as number | null,
    suppressFollowRaf: null as number | null,
    jumpTimer: null as number | null,
    skipPin: false,
    suppressFollow: false,
    suppressTopLoad: false,
    pendingAnchor: null as PrependAnchor | null,
    viewAnchor: null as ViewportAnchor | null,
    prevFirstSeq: firstSeq,
    prevLastSeq: lastSeq,
    prevEntryCount: count,
    opened: false,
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
