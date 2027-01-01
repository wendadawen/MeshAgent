// 对话虚拟滚动观察器与滞回判定：单向依赖 chatWindow，托管 ResizeObserver、宿主恢复与输入绑定。

import type { Dispatch, RefObject, SetStateAction } from "react";
import { subscribeHostResume } from "../../state/connection";
import type { Entry } from "../../state/types";
import { bindChatScrollInput } from "./chatScrollInput";
import {
  ANCHOR_BOTTOM_GAP,
  ANCHOR_TOP_GAP,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  entryHeight,
  entryNodes,
  getOverscanPx,
  measureEntryHeights,
  recordEntryHeight,
  type ChatScrollOptions,
  type ChatScrollState,
  type ChatWindowRange,
} from "./chatWindow";

const EXPAND_TARGET_SELECTOR = "[data-collab-section],[data-turn-card],article,section";
const INNER_SAFE_TOP = 8;
const INNER_SAFE_BOTTOM = 12;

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
  const startH = entryHeight(entries[range.start]!, heights);
  const endTop = offsets[range.end] ?? 0;
  const endH = entryHeight(entries[range.end]!, heights);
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
  onHeightChanged: (singleChangedKey: string | null) => void;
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
      let changedCount = 0;
      let singleKey: string | null = null;
      if (Array.isArray(roEntries) && roEntries.length > 0) {
        for (const entry of roEntries) {
          const target = entry.target;
          if (!(target instanceof HTMLElement)) continue;
          const key = target.dataset.entryKey;
          if (!key) continue;
          const measured = readObservedHeight(entry);
          if (measured <= 0) continue;
          if (recordEntryHeight(opts.heights, key, measured)) {
            changedCount += 1;
            singleKey = changedCount === 1 ? key : null;
          }
        }
      } else if (measureEntryHeights(flowEl, opts.heights)) {
        changedCount = 2;
      }
      if (changedCount > 0) {
        opts.onHeightChanged(singleKey);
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

function resolveInsideTarget(
  boundary: HTMLElement,
  trigger: HTMLElement | null,
  container: HTMLElement | null,
): HTMLElement | null {
  if (
    container &&
    container.isConnected &&
    boundary.contains(container) &&
    container !== boundary
  ) {
    return container;
  }
  if (trigger && trigger.isConnected && boundary.contains(trigger)) {
    const closest = trigger.closest<HTMLElement>(EXPAND_TARGET_SELECTOR);
    if (closest && boundary.contains(closest) && closest !== boundary) return closest;
    return trigger;
  }
  return null;
}

function directChildContaining(parent: HTMLElement, descendant: HTMLElement): HTMLElement {
  let cur: HTMLElement | null = descendant;
  while (cur && cur.parentElement !== parent) cur = cur.parentElement;
  return cur ?? descendant;
}

/** 沿祖先滚动/裁切容器计算目标元素在 boundary 内的真实可见底边，避免嵌套内滚容器未裁切 rect.bottom 误滚外层。 */
function getClippedBottom(el: HTMLElement, boundary: HTMLElement): number {
  let bottom = el.getBoundingClientRect().bottom;
  let node = el.parentElement;
  while (node && node !== boundary) {
    const oy = window.getComputedStyle(node).overflowY;
    if (oy === "auto" || oy === "scroll" || oy === "hidden" || oy === "clip") {
      const rect = node.getBoundingClientRect();
      if (rect.height > 0 && rect.bottom < bottom) bottom = rect.bottom;
    }
    node = node.parentElement;
  }
  return bottom;
}

/** 沿触发源向上逐层露出嵌套可滚容器内的刚展开内容，绝不把触发头顶出内滚容器安全顶线。 */
function revealInInnerScrollers(
  boundary: HTMLElement,
  trigger: HTMLElement,
  container: HTMLElement | null,
): boolean {
  let foundInner = false;
  let node = trigger.parentElement;
  while (node && node !== boundary) {
    if (node.scrollHeight > node.clientHeight + 1) {
      const oy = window.getComputedStyle(node).overflowY;
      if (oy === "auto" || oy === "scroll") {
        foundInner = true;
        const innerRect = node.getBoundingClientRect();
        if (innerRect.height > 0) {
          const innerTarget =
            container && container.isConnected && node.contains(container) && container !== node
              ? container
              : directChildContaining(node, trigger);
          const targetBottom = getClippedBottom(innerTarget, node);
          const trigRect = trigger.getBoundingClientRect();
          const safeTop = innerRect.top + INNER_SAFE_TOP;
          const safeBottom = innerRect.bottom - INNER_SAFE_BOTTOM;
          if (targetBottom > safeBottom) {
            const delta = Math.min(targetBottom - safeBottom, Math.max(0, trigRect.top - safeTop));
            if (delta > 2) {
              const maxTop = Math.max(0, node.scrollHeight - node.clientHeight);
              node.scrollTop = Math.min(maxTop, node.scrollTop + delta);
            }
          }
        }
      }
    }
    node = node.parentElement;
  }
  return foundInner;
}

/** 收起嵌套滚动容器内元素时，先将内滚容器的触发头拉回安全顶线。 */
function anchorInInnerScrollers(boundary: HTMLElement, anchorEl: HTMLElement): boolean {
  let adjusted = false;
  let node = anchorEl.parentElement;
  while (node && node !== boundary) {
    if (node.scrollHeight > node.clientHeight + 1 && node.scrollTop > 0) {
      const oy = window.getComputedStyle(node).overflowY;
      if (oy === "auto" || oy === "scroll") {
        const innerRect = node.getBoundingClientRect();
        if (innerRect.height > 0) {
          const safeTop = innerRect.top + INNER_SAFE_TOP;
          const anchorRect = anchorEl.getBoundingClientRect();
          if (anchorRect.top < safeTop - 2) {
            const delta = anchorRect.top - safeTop;
            node.scrollTop = Math.max(0, node.scrollTop + delta);
            adjusted = true;
          }
        }
      }
    }
    node = node.parentElement;
  }
  return adjusted;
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
  getPillThresholds: (clientHeight: number) => { showAt: number; hideAt: number };
  setPill: Dispatch<SetStateAction<"none" | "jump" | "fresh">>;
  setWin: Dispatch<
    SetStateAction<{ vh: number; top: number; epoch: number; released: string | null }>
  >;
  syncMetrics: (box: HTMLDivElement) => void;
  setProgrammaticScroll: (box: HTMLDivElement, nextTop: number) => void;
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
    onHeightChanged: (singleKey) => {
      s.lastChangedHeightKey = singleKey;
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

  const hidePillIfNearBottom = (box: HTMLDivElement) => {
    if (!s.opened || s.stick || s.jumping || box.clientHeight <= 0) return;
    const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
    const { hideAt } = deps.getPillThresholds(box.clientHeight);
    if (dist <= hideAt) setPill("none");
  };

  const syncViewH = (box: HTMLDivElement) => {
    const ch = box.clientHeight;
    if (ch <= 0) return;
    if (s.opened && !s.stick && !s.jumping && s.vh !== ch) {
      const freshAnchor = captureViewportAnchor(box, flowRef.current);
      if (freshAnchor) s.viewAnchor = freshAnchor;
    }
    hidePillIfNearBottom(box);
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
      const box = scrollRef.current;
      if (!box) return;
      // 同帧 paint 前直接执行贴底追平，消除流式增高一帧延迟；仅将触发 React setWin 的测量保留 rAF 节流。
      // 未触发跟底时不提前覆写 lastClientH / lastScrollH，避免收起长块后 handleScroll 丢失折叠前高度误判主动上滑而跳屏。
      if (!deps.followBottom(box)) {
        hidePillIfNearBottom(box);
      }
      if (s.resizeRaf !== null) return;
      s.resizeRaf = window.requestAnimationFrame(() => {
        s.resizeRaf = null;
        const cur = scrollRef.current;
        if (!cur) return;
        syncViewH(cur);
        deps.followBottom(cur);
        deps.maybeAutoFill(cur);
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

  const updatePillForDist = (box: HTMLDivElement, dist: number) => {
    const { showAt, hideAt } = deps.getPillThresholds(box.clientHeight);
    if (dist <= hideAt) setPill("none");
    else if (dist > showAt) setPill((p) => (p === "none" ? "jump" : p));
  };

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
      onRevealExpand: (box, trigger, container, wasStick) => {
        const anchorTrigger =
          trigger && trigger.isConnected && box.contains(trigger) ? trigger : null;
        const hasInner = anchorTrigger
          ? revealInInnerScrollers(box, anchorTrigger, container)
          : false;
        const rawTarget = resolveInsideTarget(box, anchorTrigger, container);
        // 嵌套内滚容器内展开时，确保外层卡片底边也完整露出视口，防止协作面板等外框底边被裁切。
        const outerCard =
          hasInner && rawTarget ? rawTarget.closest<HTMLElement>(EXPAND_TARGET_SELECTOR) : null;
        const targetEl =
          outerCard && outerCard !== box && box.contains(outerCard) ? outerCard : rawTarget;
        const boxRect = box.getBoundingClientRect();
        let scrolled = false;
        if (targetEl && boxRect.height > 0) {
          const targetBottom = getClippedBottom(targetEl, box);
          const trigRect = (anchorTrigger ?? targetEl).getBoundingClientRect();
          const safeTop = boxRect.top + ANCHOR_TOP_GAP;
          const safeBottom = boxRect.bottom - ANCHOR_BOTTOM_GAP;
          if (targetBottom > safeBottom) {
            const delta = Math.min(targetBottom - safeBottom, Math.max(0, trigRect.top - safeTop));
            if (delta > 2) {
              const maxTop = Math.max(0, box.scrollHeight - box.clientHeight);
              deps.setProgrammaticScroll(box, Math.min(maxTop, box.scrollTop + delta));
              scrolled = true;
            }
          }
        }
        const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
        if (wasStick) {
          if (dist <= deps.bottomEpsilon) {
            s.stick = true;
            s.viewAnchor = null;
            setPill("none");
          } else {
            s.stick = false;
            s.viewAnchor = captureViewportAnchor(box, flowRef.current);
            updatePillForDist(box, dist);
            deps.syncWindowTop(box);
          }
        } else if (scrolled) {
          s.viewAnchor = captureViewportAnchor(box, flowRef.current);
          updatePillForDist(box, dist);
          deps.syncWindowTop(box);
        }
      },
      onAnchorCollapse: (box, trigger, container, restoreStick) => {
        const anchorEl =
          (trigger && trigger.isConnected && box.contains(trigger) ? trigger : null) ??
          (container && container.isConnected && box.contains(container) ? container : null);
        if (anchorEl) anchorInInnerScrollers(box, anchorEl);
        const boxRect = box.getBoundingClientRect();
        if (anchorEl && boxRect.height > 0) {
          const safeTop = boxRect.top + ANCHOR_TOP_GAP;
          const anchorRect = anchorEl.getBoundingClientRect();
          if (anchorRect.top < safeTop - 2) {
            const delta = anchorRect.top - safeTop;
            deps.setProgrammaticScroll(box, Math.max(0, box.scrollTop + delta));
          }
        }
        const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
        if (restoreStick && dist <= deps.bottomEpsilon) {
          s.stick = true;
          s.viewAnchor = null;
          setPill("none");
          return;
        }
        if (s.stick && dist > deps.bottomEpsilon) s.stick = false;
        if (!s.stick) {
          s.viewAnchor = captureViewportAnchor(box, flowRef.current);
          updatePillForDist(box, dist);
          deps.syncWindowTop(box);
        }
      },
      onTouchDeferredRelease: (box) => {
        s.stick = false;
        s.jumping = false;
        s.viewAnchor = captureViewportAnchor(box, flowRef.current);
        setPill("fresh");
        deps.syncWindowTop(box, { force: true });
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
