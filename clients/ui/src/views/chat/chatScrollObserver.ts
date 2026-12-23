// 对话虚拟滚动辅助：前缀和缓存（二分定位）与单例增量条目 ResizeObserver，避免滚动与流式阶段反复全量测量。

import type { Entry } from "../../state/types";
import {
  CHAT_VIRTUAL_THRESHOLD,
  ESTIMATED_ENTRY_H,
  entryNodes,
  getOverscanPx,
  measureEntryHeights,
  recordEntryHeight,
  type ChatWindowRange,
} from "./chatWindow";

export interface OffsetTable {
  offsets: number[];
  total: number;
}

export interface OffsetCache {
  entries: readonly Entry[] | null;
  length: number;
  heightsVersion: number;
  table: OffsetTable;
}

export function createOffsetCache(): OffsetCache {
  return {
    entries: null,
    length: 0,
    heightsVersion: -1,
    table: { offsets: [], total: 0 },
  };
}

/** 计算并缓存条目纵坐标前缀和；仅在条目引用、长度或实测高度版本变化时重建。 */
export function getCachedOffsets(
  cache: OffsetCache,
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  heightsVersion: number,
  build: (list: readonly Entry[], h: ReadonlyMap<string, number>) => OffsetTable,
): OffsetTable {
  if (
    cache.entries === entries &&
    cache.length === entries.length &&
    cache.heightsVersion === heightsVersion
  ) {
    return cache.table;
  }
  const table = build(entries, heights);
  cache.entries = entries;
  cache.length = entries.length;
  cache.heightsVersion = heightsVersion;
  cache.table = table;
  return table;
}

/** 二分查找首个底边 ≥ minTop 的条目索引（offsets 单调递增）。 */
export function binaryFindStart(
  offsets: readonly number[],
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  minTop: number,
): number {
  let lo = 0;
  let hi = entries.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    const h = heights.get(entries[mid]!.key) ?? ESTIMATED_ENTRY_H;
    if (offsets[mid]! + h < minTop) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** 二分查找最后一个顶边 ≤ maxBottom 的条目索引。 */
export function binaryFindEnd(
  offsets: readonly number[],
  start: number,
  maxBottom: number,
): number {
  let lo = start;
  let hi = offsets.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >>> 1;
    if (offsets[mid]! <= maxBottom) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

function readObservedHeight(entry: ResizeObserverEntry): number {
  const borderBox = entry.borderBoxSize;
  const firstBox = Array.isArray(borderBox) ? borderBox[0] : borderBox;
  if (firstBox && typeof firstBox.blockSize === "number" && firstBox.blockSize > 0) {
    return Math.ceil(firstBox.blockSize);
  }
  const contentH = entry.contentRect?.height ?? 0;
  return contentH > 0 ? Math.ceil(contentH) : 0;
}

export function canFollowBottom(
  box: HTMLDivElement,
  state: {
    suppressFollow: boolean;
    skipPin: boolean;
    opened: boolean;
    jumping: boolean;
    stick: boolean;
    touch: "idle" | "hold" | "deferred" | "scrolled";
    lastClientH: number;
    lastScrollH: number;
    lastScrollTop: number;
  },
  hidden: boolean,
  bottomEpsilon: number,
): boolean {
  if (state.suppressFollow || state.skipPin || !state.opened || state.jumping || hidden) {
    return false;
  }
  if (!state.stick) return false;
  if (state.touch === "hold") {
    state.touch = "deferred";
    return false;
  }
  const ch = box.clientHeight;
  if (state.touch !== "idle" || ch <= 0) return false;
  const sh = box.scrollHeight;
  const st = box.scrollTop;
  const dist = sh - st - ch;
  const grew = state.lastClientH > 0 && ch > state.lastClientH;
  const shrank = state.lastScrollH > 0 && sh < state.lastScrollH;
  const minBottom = Math.max(0, state.lastScrollH - ch) - bottomEpsilon;
  const clamped =
    (grew && (dist <= bottomEpsilon || st >= minBottom)) || (shrank && dist <= bottomEpsilon);
  if (st + 1 < state.lastScrollTop && !clamped) return false;
  // 贴底态下只要距底超过 1px 即立刻追平，绝不用 36px 脱底容差吞掉单行新字、页脚或输入框增高。
  if (dist <= 1 && !clamped) return false;
  return true;
}

export function hasUnmeasuredEntries(
  flowEl: HTMLDivElement,
  heights: ReadonlyMap<string, number>,
): boolean {
  for (const child of entryNodes(flowEl)) {
    const key = child.dataset.entryKey;
    if (key && !heights.has(key)) return true;
  }
  return false;
}

/** 虚拟窗口滞回判断：视口距当前已挂载边界仍有足够缓冲时绝不切窗，消除反复挂载卸载与双向抖动。 */
export function needsWindowShift(
  range: ChatWindowRange,
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
  scrollTop: number,
  viewHeight: number,
  narrow: boolean,
  offsets: readonly number[],
): boolean {
  const n = entries.length;
  if (n <= CHAT_VIRTUAL_THRESHOLD || viewHeight <= 0) return false;
  if (range.start < 0 || range.end < range.start || range.end >= n) return true;
  const overscan = getOverscanPx(viewHeight, narrow);
  const margin = Math.max(240, Math.round(overscan * 0.35));
  const pruneLimit = overscan * 2.5;
  const mountedTop = offsets[range.start] ?? 0;
  const endH = heights.get(entries[range.end]!.key) ?? ESTIMATED_ENTRY_H;
  const mountedBottom = (offsets[range.end] ?? 0) + endH;
  const viewBottom = scrollTop + viewHeight;
  const topBuf = scrollTop - mountedTop;
  const botBuf = mountedBottom - viewBottom;
  if (range.start > 0 && topBuf < margin) return true;
  if (range.end < n - 1 && botBuf < margin) return true;
  // 已触及首/尾边界时不再因超大条目触发裁剪重算，消除滚动帧内无效回流。
  if (range.start > 0 && topBuf > pruneLimit) return true;
  if (range.end < n - 1 && botBuf > pruneLimit) return true;
  return false;
}

/** 仅在垫片节点或像素高度真实变化时写入 CSS 变量；同时精确追踪 0 ↔ >0 边界切换。 */
export function createSpacerWriter() {
  let initialized = false;
  let topEl: HTMLDivElement | null = null;
  let topPx = 0;
  let botEl: HTMLDivElement | null = null;
  let botPx = 0;
  return {
    apply(
      nextTopEl: HTMLDivElement | null,
      nextTopPx: number,
      nextBotEl: HTMLDivElement | null,
      nextBotPx: number,
    ): boolean {
      const effectiveTop = nextTopEl ? nextTopPx : 0;
      const changed = initialized && topPx !== effectiveTop;
      initialized = true;
      if (nextTopEl && (topEl !== nextTopEl || topPx !== effectiveTop)) {
        nextTopEl.style.setProperty("--v-h", `${effectiveTop}px`);
      }
      topEl = nextTopEl;
      topPx = effectiveTop;
      const effectiveBot = nextBotEl ? nextBotPx : 0;
      if (nextBotEl && (botEl !== nextBotEl || botPx !== effectiveBot)) {
        nextBotEl.style.setProperty("--v-h", `${effectiveBot}px`);
      }
      botEl = nextBotEl;
      botPx = effectiveBot;
      return changed;
    },
  };
}

interface EntryObserverController {
  sync(flowEl: HTMLDivElement | null, active: boolean): void;
  disconnect(): void;
}

/**
 * 单例增量条目 ResizeObserver：
 * - 切窗时仅 diff 增删 observe/unobserve，不销毁重建；
 * - 真实浏览器直接从 roEntries.borderBoxSize 读取高度（零 forced reflow）；
 * - 兼容 jsdom mock 无参数/空数组回调，退回轻量测量。
 */
export function createEntryResizeObserver(opts: {
  getFlow: () => HTMLDivElement | null;
  heights: Map<string, number>;
  onHeightChanged: () => void;
  onMeasure: () => void;
}): EntryObserverController {
  const observed = new Set<HTMLElement>();
  let observer: ResizeObserver | null = null;

  const ensureObserver = (): ResizeObserver | null => {
    if (typeof ResizeObserver === "undefined") return null;
    if (observer) return observer;
    observer = new ResizeObserver((roEntries) => {
      const flowEl = opts.getFlow();
      if (!flowEl) return;
      let changed = false;
      if (Array.isArray(roEntries) && roEntries.length > 0) {
        for (const entry of roEntries) {
          const target = entry.target;
          if (!(target instanceof HTMLElement)) continue;
          const key = target.dataset.entryKey;
          if (!key) continue;
          const measured = readObservedHeight(entry);
          if (measured <= 0) continue;
          if (recordEntryHeight(opts.heights, key, measured)) changed = true;
        }
      } else {
        changed = measureEntryHeights(flowEl, opts.heights);
      }
      if (changed) {
        opts.onHeightChanged();
        opts.onMeasure();
      }
    });
    return observer;
  };

  const clearObserved = () => {
    if (!observer || observed.size === 0) return;
    if (typeof observer.unobserve === "function") {
      for (const node of observed) observer.unobserve(node);
    } else {
      observer.disconnect();
    }
    observed.clear();
  };

  return {
    sync(flowEl, active) {
      if (!active || !flowEl) {
        clearObserved();
        return;
      }
      const ro = ensureObserver();
      if (!ro) return;
      const nextNodes = new Set(entryNodes(flowEl));
      if (typeof ro.unobserve === "function") {
        for (const oldNode of observed) {
          if (!nextNodes.has(oldNode)) {
            ro.unobserve(oldNode);
            observed.delete(oldNode);
          }
        }
      } else {
        let dropped = false;
        for (const oldNode of observed) {
          if (!nextNodes.has(oldNode)) {
            dropped = true;
            break;
          }
        }
        if (dropped) {
          ro.disconnect();
          observed.clear();
        }
      }
      for (const node of nextNodes) {
        if (!observed.has(node)) {
          ro.observe(node);
          observed.add(node);
        }
      }
    },
    disconnect() {
      observer?.disconnect();
      observer = null;
      observed.clear();
    },
  };
}
