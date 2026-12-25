// 对话虚拟滚动观察器与滞回判定：单向依赖 chatWindow，托管 ResizeObserver、宿主恢复与输入绑定。

import type { Dispatch, RefObject, SetStateAction } from "react";
import { subscribeHostResume } from "../../state/connection";
import type { Entry } from "../../state/types";
import { bindChatScrollInput } from "./chatScrollInput";
import {
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  ESTIMATED_ENTRY_H,
  entryNodes,
  getOverscanPx,
  measureEntryHeights,
  recordEntryHeight,
  type ChatScrollOptions,
  type ChatScrollState,
  type ChatWindowRange,
} from "./chatWindow";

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

/** 虚拟窗口滞回判断：视口距当前已挂载边界仍有足够缓冲、或超长边界条目尚未完全滚出 overscan 时绝不切窗。 */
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
  const startH = heights.get(entries[range.start]!.key) ?? ESTIMATED_ENTRY_H;
  const endTop = offsets[range.end] ?? 0;
  const endH = heights.get(entries[range.end]!.key) ?? ESTIMATED_ENTRY_H;
  const mountedBottom = endTop + endH;
  const viewBottom = scrollTop + viewHeight;
  const topBuf = scrollTop - mountedTop;
  const botBuf = mountedBottom - viewBottom;
  if (range.start > 0 && topBuf < margin) return true;
  if (range.end < n - 1 && botBuf < margin) return true;
  // 仅当边界条目本身已彻底落出 overscan 之外可被 computeChatWindow 真实裁剪时才收缩，杜绝超长条目在视口内反复抖动。
  if (
    range.start < range.end &&
    topBuf > pruneLimit &&
    scrollTop - (mountedTop + startH) > overscan
  ) {
    return true;
  }
  if (range.start < range.end && botBuf > pruneLimit && endTop - viewBottom > overscan) {
    return true;
  }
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

export interface EntryObserverController {
  sync(flowEl: HTMLDivElement | null, active: boolean): void;
  disconnect(): void;
}

/**
 * 单例增量条目 ResizeObserver：
 * - 切窗时仅 diff 增删 observe/unobserve，不销毁重建；
 * - 真实浏览器直接从 roEntries.borderBoxSize 读取高度（零 forced reflow）；
 * - 兼容 jsdom mock 无参数/空数组回调，退回轻量测量。
 */
function createEntryResizeObserver(opts: {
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

/** 挂载容器/条目 ResizeObserver、宿主前台恢复与用户输入手势，返回统一卸载清理函数。 */
export function bindChatScrollRuntime(deps: {
  state: ChatScrollState;
  optsRef: RefObject<ChatScrollOptions>;
  scrollRef: RefObject<HTMLDivElement | null>;
  flowRef: RefObject<HTMLDivElement | null>;
  dockRef: RefObject<HTMLDivElement | null>;
  entryObserverRef: RefObject<EntryObserverController | null>;
  bottomEpsilon: number;
  showJump: number;
  setPill: Dispatch<SetStateAction<"none" | "jump" | "fresh">>;
  setWin: Dispatch<
    SetStateAction<{ vh: number; top: number; epoch: number; released: string | null }>
  >;
  syncMetrics: (box: HTMLDivElement) => void;
  alignViewport: (box: HTMLDivElement) => boolean | null;
  followBottom: (box: HTMLDivElement) => boolean;
  settleJump: (box: HTMLDivElement) => void;
  syncWindowTop: (box: HTMLDivElement, opts?: { captureAnchor?: boolean; force?: boolean }) => void;
  maybeAutoFill: (box: HTMLDivElement) => boolean;
  onPullTopLoadEarlier: () => void;
  cancelRafs: () => void;
}) {
  const { state: s, optsRef, scrollRef, flowRef, dockRef, setPill, setWin } = deps;
  const el = scrollRef.current;
  const entryObserver = createEntryResizeObserver({
    getFlow: () => flowRef.current,
    heights: s.heights,
    onHeightChanged: () => {
      s.heightsVersion += 1;
    },
    onMeasure: () => {
      const scrollEl = scrollRef.current;
      if (!scrollEl) return;
      if (s.opened && !s.stick && !s.jumping && s.viewAnchor && s.focusIndex === null) {
        deps.alignViewport(scrollEl);
      }
      deps.maybeAutoFill(scrollEl);
    },
  });
  deps.entryObserverRef.current = entryObserver;

  const syncViewH = (box: HTMLDivElement) => {
    const ch = box.clientHeight;
    if (ch <= 0) return;
    if (s.opened && !s.stick && !s.jumping && s.vh !== ch) {
      const freshAnchor = captureViewportAnchor(box, flowRef.current);
      if (freshAnchor) s.viewAnchor = freshAnchor;
    }
    // 尚未完成首屏定位前只同步视口高度，绝不用初始 scrollTop=0 覆盖已恢复的记忆坐标。
    const top = Math.round(box.scrollTop);
    setWin((w) => (w.vh === ch ? w : s.opened ? { ...w, vh: ch, top } : { ...w, vh: ch }));
  };

  if (el) {
    deps.syncMetrics(el);
    syncViewH(el);
  }
  let observer: ResizeObserver | null = null;
  if (typeof ResizeObserver !== "undefined") {
    observer = new ResizeObserver(() => {
      if (s.resizeRaf !== null) return;
      s.resizeRaf = window.requestAnimationFrame(() => {
        s.resizeRaf = null;
        const box = scrollRef.current;
        if (!box) return;
        syncViewH(box);
        if (!deps.followBottom(box)) {
          s.lastClientH = box.clientHeight;
          s.lastScrollH = box.scrollHeight;
        }
        deps.maybeAutoFill(box);
      });
    });
    for (const node of [el, flowRef.current, dockRef.current]) if (node) observer.observe(node);
  }

  const offResume = subscribeHostResume(() => {
    if (typeof document !== "undefined" && document.hidden) return;
    const box = scrollRef.current;
    if (!box) return;
    syncViewH(box);
    if (s.stick && !s.jumping) {
      deps.followBottom(box);
      deps.syncWindowTop(box, { force: true });
    } else {
      const freshAnchor = captureViewportAnchor(box, flowRef.current);
      if (freshAnchor) s.viewAnchor = freshAnchor;
      deps.syncWindowTop(box, { force: !freshAnchor });
    }
  });

  const unbind =
    el &&
    bindChatScrollInput(el, s, {
      interact: () => optsRef.current.onUserInteract?.(),
      releaseFocus: () => {
        const key = s.focusKey;
        if (key) setWin((w) => (w.released === key ? w : { ...w, released: key }));
      },
      syncWindowTop: (box) => {
        if (!s.stick) s.viewAnchor = captureViewportAnchor(box, flowRef.current);
        deps.syncWindowTop(box, { force: true });
      },
      followBottom: deps.followBottom,
      settleJump: deps.settleJump,
      onExpandSettled: (box) => {
        if (!s.stick) return;
        const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
        if (dist > deps.bottomEpsilon) {
          s.stick = false;
          s.viewAnchor = captureViewportAnchor(box, flowRef.current);
          if (dist > deps.showJump) setPill((p) => (p === "none" ? "jump" : p));
          deps.syncWindowTop(box);
        }
      },
      onPullTopLoadEarlier: deps.onPullTopLoadEarlier,
    });

  return () => {
    offResume();
    unbind?.();
    observer?.disconnect();
    entryObserver.disconnect();
    deps.entryObserverRef.current = null;
    deps.cancelRafs();
  };
}
