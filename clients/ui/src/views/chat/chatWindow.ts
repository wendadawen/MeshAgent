// 对话虚拟窗口纯计算与视口锚点锁辅助：统一贴底/自由滚动切窗公式，消除估算高度跳动与双倍补偿。

import type { NotifyKind } from "../../bridge/interface";
import type { Entry } from "../../state/types";

export const CHAT_VIRTUAL_THRESHOLD = 40;
export const ESTIMATED_ENTRY_H = 160;
const OVERSCAN_PX = 1400;
const MAX_HEIGHT_CACHE = 2000;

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

interface ViewportAnchor {
  key: string;
  topOffset: number;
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

/** 计算当前可视窗口与前后缓冲区间；贴底与自由滚动共用同一高度公式，避免跨阈值突跳。 */
export function computeChatWindow(
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  scrollTop: number,
  viewHeight: number,
  anchorTail: boolean,
  focusIndex: number | null,
): ChatWindowRange {
  const n = entries.length;
  if (n === 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  if (n <= CHAT_VIRTUAL_THRESHOLD) {
    return { start: 0, end: n - 1, topPx: 0, bottomPx: 0 };
  }
  // 尚未测到容器时估算一屏，不能让缓存历史全量挂载。
  if (viewHeight <= 0) viewHeight = 800;
  const { offsets, total } = buildOffsets(entries, heights);
  const hAt = (i: number) => heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;
  let start: number;
  let end: number;
  if (focusIndex !== null && focusIndex >= 0 && focusIndex < n) {
    start = Math.max(0, focusIndex - 10);
    end = Math.min(n - 1, focusIndex + 16);
  } else {
    const effectiveTop = anchorTail ? Math.max(0, total - viewHeight) : Math.max(0, scrollTop);
    const minTop = Math.max(0, effectiveTop - OVERSCAN_PX);
    const maxBottom = anchorTail ? total : effectiveTop + viewHeight + OVERSCAN_PX;
    start = 0;
    while (start < n - 1 && offsets[start]! + hAt(start) < minTop) start += 1;
    if (anchorTail) {
      end = n - 1;
    } else {
      end = effectiveTop + viewHeight >= total - OVERSCAN_PX ? n - 1 : start;
      while (end < n - 1 && offsets[end + 1]! <= maxBottom) end += 1;
    }
  }
  const topPx = Math.round(offsets[start] ?? 0);
  const bottomPx =
    end >= n - 1 ? 0 : Math.round(Math.max(0, total - ((offsets[end] ?? 0) + hAt(end))));
  return { start, end, topPx, bottomPx };
}

export function sameWindowIndices(a: ChatWindowRange, b: ChatWindowRange): boolean {
  return a.start === b.start && a.end === b.end;
}

/** 按 LRU 淘汰记录实测条目高度，避免全量清表引发整页高度突变。 */
export function recordEntryHeight(heights: Map<string, number>, key: string, measured: number) {
  if (heights.has(key)) heights.delete(key);
  heights.set(key, measured);
  while (heights.size > MAX_HEIGHT_CACHE) {
    const oldest = heights.keys().next().value;
    if (oldest === undefined) break;
    heights.delete(oldest);
  }
}

/** 静默采集已挂载条目的真实高度写入缓存，绝不直接改动 scrollTop。 */
export function measureEntryHeights(flowEl: HTMLDivElement, heights: Map<string, number>): boolean {
  let changed = false;
  for (const child of entryNodes(flowEl)) {
    const key = child.dataset.entryKey;
    if (!key) continue;
    const measured = Math.ceil(child.getBoundingClientRect().height);
    if (measured <= 0) continue;
    const prev = heights.get(key);
    if (prev === undefined || Math.abs(prev - measured) >= 2) {
      recordEntryHeight(heights, key, measured);
      changed = true;
    }
  }
  return changed;
}

/** 捕获当前视口最顶部的可见条目及其距容器顶边偏移，用作 DOM 变更后的精确回补锚点。 */
export function captureViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
): ViewportAnchor | null {
  if (!flowEl) return null;
  const items = entryNodes(flowEl);
  if (items.length === 0) return null;
  const boxTop = scrollEl.getBoundingClientRect().top;
  const picked = items.find((node) => node.getBoundingClientRect().bottom > boxTop + 1) ?? items[0];
  const key = picked?.dataset.entryKey;
  if (!picked || !key) return null;
  return { key, topOffset: picked.getBoundingClientRect().top - boxTop };
}

/** 根据捕获的视口锚点精确回补 scrollTop 漂移，消除虚拟切窗、图片加载与翻页跳动。 */
export function alignToViewportAnchor(
  scrollEl: HTMLDivElement,
  flowEl: HTMLDivElement | null,
  anchor: ViewportAnchor | null,
): boolean | null {
  // null 表示找不到锚点；false 表示已对齐，无需估算补偿。
  if (!flowEl || !anchor) return null;
  const node = entryNodes(flowEl).find((n) => n.dataset.entryKey === anchor.key);
  if (!node) return null;
  const boxTop = scrollEl.getBoundingClientRect().top;
  const drift = node.getBoundingClientRect().top - boxTop - anchor.topOffset;
  if (Math.abs(drift) < 1) return false;
  scrollEl.scrollTop = Math.max(0, scrollEl.scrollTop + drift);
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
    lastClientH: 0,
    lastScrollH: 0,
    lastScrollTop: 0,
    programmaticTop: null as number | null,
    followRaf: null as number | null,
    windowRaf: null as number | null,
    skipRaf: null as number | null,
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
    focusKey: null as string | null,
    focusIndex: null as number | null,
    vh: 0,
    range: { start: 0, end: -1, topPx: 0, bottomPx: 0 } as ChatWindowRange,
  };
}

export type ChatScrollState = ReturnType<typeof createChatScrollState>;
