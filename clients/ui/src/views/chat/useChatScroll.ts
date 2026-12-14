// 对话滚动与虚拟窗口：贴底、翻页补偿、视口锚点防跳动、搜索与通知定位共用一套控制器。
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Entry } from "../../state/types";
import {
  alignToViewportAnchor,
  buildOffsets,
  capturePrependAnchor,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  computePrependDelta,
  distBottom,
  entryNodes,
  escAttr,
  ESTIMATED_ENTRY_H,
  findFocusIndex,
  measureEntryHeights,
  resolveAnchor,
  sameWindowIndices,
  type ChatWindowRange,
  type PrependAnchor,
  type ScrollNotificationTarget,
  type ViewportAnchor,
} from "./chatWindow";

export {
  buildOffsets,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  type ChatWindowRange,
  type ScrollNotificationTarget,
};

const NEAR_BOTTOM = 90;
const BOTTOM_EPSILON = 20;
const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;
const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;
/** 唤醒卡展开时冒泡，取消当前帧贴底，避免增高把卡片拉出视口。 */
export const CHAT_RELEASE_STICK_EVENT = "mesh:release-stick";

interface ChatScrollOptions {
  entries: readonly Entry[];
  firstSeq: number | null;
  lastSeq: number;
  loaded: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  loadEarlierFailed?: boolean;
  connected?: boolean;
  visible?: boolean;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget | null;
  onLoadEarlier: () => void;
  onNotificationTargetApplied?: (id: number) => void;
  onUserInteract?: () => void;
}

export function useChatScroll(options: ChatScrollOptions) {
  const { entries, firstSeq, lastSeq, loaded, hasMore, loadingMore } = options;
  const visible = options.visible ?? true;
  const activeMatchKey = options.activeMatchKey ?? null;
  const notificationTarget = options.notificationTarget ?? null;
  const canAutoFill =
    (options.connected ?? true) &&
    !options.loadEarlierFailed &&
    firstSeq !== null &&
    hasMore &&
    !loadingMore;
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const dock = useRef<HTMLDivElement>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const optsRef = useRef(options);
  optsRef.current = options;
  const ctrl = useRef({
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
    prevEntryCount: entries.length,
    opened: false,
    appliedTargetId: null as number | null,
    lastMatchKey: null as string | null,
    heights: new Map<string, number>(),
    focusKey: null as string | null,
    focusIndex: null as number | null,
    vh: 0,
    range: { start: 0, end: -1, topPx: 0, bottomPx: 0 } as ChatWindowRange,
  });
  const [pill, setPill] = useState<"none" | "jump" | "fresh">("none");
  const [win, setWin] = useState({ vh: 0, top: 0, epoch: 0, released: null as string | null });
  const focusKey = activeMatchKey
    ? `m:${activeMatchKey}`
    : notificationTarget
      ? `n:${notificationTarget.id}`
      : null;
  ctrl.current.focusKey = focusKey;
  const rawFocusIdx = useMemo(
    () => findFocusIndex(entries, activeMatchKey, notificationTarget),
    [entries, activeMatchKey, notificationTarget],
  );
  const focusIndex = focusKey && win.released !== focusKey ? rawFocusIdx : null;
  ctrl.current.focusIndex = focusIndex;
  ctrl.current.vh = win.vh;
  const anchorTail = !ctrl.current.opened || (ctrl.current.stick && !ctrl.current.jumping);
  const range = useMemo(
    () => computeChatWindow(entries, ctrl.current.heights, win.top, win.vh, anchorTail, focusIndex),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, win.top, win.vh, win.epoch, anchorTail, focusIndex],
  );
  ctrl.current.range = range;

  const syncMetrics = (box: HTMLDivElement) => {
    const s = ctrl.current;
    s.lastClientH = box.clientHeight;
    s.lastScrollH = box.scrollHeight;
    s.lastScrollTop = box.scrollTop;
  };
  const setProgrammaticScroll = (box: HTMLDivElement, nextTop: number) => {
    const clamped = Math.max(0, nextTop);
    box.scrollTop = clamped;
    ctrl.current.programmaticTop = box.scrollTop;
    syncMetrics(box);
  };
  const syncWindowTop = (box: HTMLDivElement) => {
    const top = Math.round(box.scrollTop);
    if (optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && ctrl.current.vh > 0) {
      setWin((w) => (w.top === top ? w : { ...w, top }));
    }
  };
  const suppressTopBriefly = () => {
    ctrl.current.suppressTopLoad = true;
    window.requestAnimationFrame(() => (ctrl.current.suppressTopLoad = false));
  };
  const pinBottom = (box: HTMLDivElement) => {
    ctrl.current.jumping = false;
    setProgrammaticScroll(box, box.scrollHeight - box.clientHeight);
    ctrl.current.viewAnchor = captureViewportAnchor(box, flow.current);
  };
  // 唯一贴底入口。视口变高把滚动夹住时仍钉底；用户主动上滑则放过。
  const followBottom = (box: HTMLDivElement): boolean => {
    const s = ctrl.current;
    const hidden = optsRef.current.visible === false;
    if (s.suppressFollow || s.skipPin || !s.opened || s.jumping || hidden) return false;
    if (!s.stick) return false;
    if (s.touch === "hold") {
      s.touch = "deferred";
      return false;
    }
    if (s.touch !== "idle" || box.clientHeight <= 0) return false;
    const dist = distBottom(box);
    const grew = s.lastClientH > 0 && box.clientHeight > s.lastClientH;
    const minBottom = Math.max(0, s.lastScrollH - box.clientHeight) - BOTTOM_EPSILON;
    const clamped = grew && (dist <= BOTTOM_EPSILON || box.scrollTop >= minBottom);
    if (box.scrollTop + 1 < s.lastScrollTop && !clamped) return false;
    if (dist <= BOTTOM_EPSILON && !clamped) return false;
    pinBottom(box);
    return true;
  };
  const alignToAnchor = (box: HTMLDivElement, target: HTMLElement | null) => {
    const s = ctrl.current;
    s.jumping = false;
    if (!target) {
      pinBottom(box);
      s.stick = true;
      setPill("none");
      syncWindowTop(box);
      return;
    }
    const delta = target.getBoundingClientRect().top - box.getBoundingClientRect().top;
    setProgrammaticScroll(box, box.scrollTop + delta);
    const distance = distBottom(box);
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = captureViewportAnchor(box, flow.current);
    setPill(distance > SHOW_JUMP ? "jump" : "none");
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) suppressTopBriefly();
    syncWindowTop(box);
  };
  const triggerLoadEarlier = () => {
    const cur = optsRef.current;
    if (!scroll.current || !cur.hasMore || cur.loadingMore || cur.connected === false) return;
    ctrl.current.pendingAnchor = capturePrependAnchor(scroll.current, flow.current);
    ctrl.current.viewAnchor = captureViewportAnchor(scroll.current, flow.current);
    cur.onLoadEarlier();
  };

  // 更新虚拟垫片高度；切窗或高度变化后按视口首节点精确回补，彻底消除上滑跳动。
  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${range.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${range.bottomPx}px`);
    const s = ctrl.current;
    const box = scroll.current;
    const area = flow.current;
    if (!box || !area || entries.length <= CHAT_VIRTUAL_THRESHOLD || win.vh <= 0) return;
    measureEntryHeights(area, s.heights);
    if (s.opened && !s.stick && s.viewAnchor) {
      if (alignToViewportAnchor(box, area, s.viewAnchor)) {
        s.programmaticTop = box.scrollTop;
        syncMetrics(box);
      }
      s.viewAnchor = captureViewportAnchor(box, area);
    }
  }, [entries.length, range.start, range.end, range.topPx, range.bottomPx, win.vh]);

  // 首次进入会话或通知定位：长会话先在绘制前就绪真实视口高度，杜绝次帧切虚拟化弹回顶部。
  useLayoutEffect(() => {
    const s = ctrl.current;
    if (!visible) return;
    const box = scroll.current;
    const area = flow.current;
    if (!loaded || !box || !area) return;
    if (
      entries.length > CHAT_VIRTUAL_THRESHOLD &&
      box.clientHeight > 0 &&
      win.vh !== box.clientHeight
    ) {
      setWin((w) => (w.vh === box.clientHeight ? w : { ...w, vh: box.clientHeight }));
      return;
    }
    if (notificationTarget && s.appliedTargetId !== notificationTarget.id) {
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      measureEntryHeights(area, s.heights);
      alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) return;
    s.opened = true;
    measureEntryHeights(area, s.heights);
    alignToAnchor(box, resolveAnchor(area, null));
  }, [loaded, visible, notificationTarget, win.vh, entries.length]);

  // 搜索定位：仅在选中匹配项切换时滚动，不在流式输出更新 entries 时把用户拽回。
  useEffect(() => {
    const s = ctrl.current;
    if (!activeMatchKey) {
      s.lastMatchKey = null;
      return;
    }
    if (!flow.current || s.lastMatchKey === activeMatchKey) return;
    s.lastMatchKey = activeMatchKey;
    s.jumping = s.stick = false;
    const box = scroll.current;
    if (box && rawFocusIdx !== null && entries.length > CHAT_VIRTUAL_THRESHOLD) {
      const top = Math.max(
        0,
        (buildOffsets(entries, s.heights).offsets[rawFocusIdx] ?? 0) - box.clientHeight / 2,
      );
      setProgrammaticScroll(box, top);
      setWin((w) => (w.top === top ? w : { ...w, top }));
    }
    flow.current
      .querySelector<HTMLElement>(`[data-entry-key="${escAttr(activeMatchKey)}"]`)
      ?.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }, [activeMatchKey, rawFocusIdx, entries]);

  // 向上翻页补齐更早消息时的位置补偿。
  useLayoutEffect(() => {
    const s = ctrl.current;
    const el = scroll.current;
    const prev = s.prevFirstSeq;
    const addedCount = Math.max(0, entries.length - s.prevEntryCount);
    s.prevFirstSeq = firstSeq;
    s.prevEntryCount = entries.length;
    if (!el) return;
    if (firstSeq !== null && prev !== null && firstSeq < prev) {
      const virtualized = entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0;
      let adjusted = false;
      if (virtualized && s.viewAnchor) {
        adjusted = alignToViewportAnchor(el, flow.current, s.viewAnchor);
        if (!adjusted && addedCount > 0) {
          el.scrollTop += addedCount * ESTIMATED_ENTRY_H;
          adjusted = true;
        }
      } else {
        const delta = computePrependDelta(el, flow.current, s.pendingAnchor, s.lastScrollH);
        if (delta > 0) {
          el.scrollTop += delta;
          adjusted = true;
        }
      }
      s.pendingAnchor = null;
      if (adjusted) {
        suppressTopBriefly();
        s.programmaticTop = el.scrollTop;
        syncMetrics(el);
        s.viewAnchor = captureViewportAnchor(el, flow.current);
        s.suppressFollow = true;
        const top = Math.round(el.scrollTop);
        setWin((w) => (w.top === top ? w : { ...w, top }));
        window.requestAnimationFrame(() => {
          s.suppressFollow = false;
        });
      }
    }
    s.lastScrollH = el.scrollHeight;
  }, [firstSeq, entries.length, win.vh]);

  useEffect(() => {
    if (!loadingMore) ctrl.current.pendingAnchor = null;
    const el = scroll.current;
    if (!el || !canAutoFill || el.clientHeight <= 0) return;
    if (el.scrollHeight <= el.clientHeight + AUTO_FILL_MARGIN) triggerLoadEarlier();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [canAutoFill, firstSeq, loadingMore, options.onLoadEarlier]);

  useLayoutEffect(() => {
    const s = ctrl.current;
    const prev = s.prevLastSeq;
    s.prevLastSeq = lastSeq;
    if (lastSeq === 0) {
      s.stick = true;
      s.jumping = false;
      s.pendingAnchor = null;
      s.viewAnchor = null;
      s.lastScrollTop = 0;
      s.programmaticTop = null;
      setPill("none");
      return;
    }
    if (prev > 0 && lastSeq > prev && !s.stick) setPill("fresh");
    if (scroll.current) followBottom(scroll.current);
  }, [lastSeq]);

  // 监听已挂载条目的异步尺寸变化（如图片/折叠块）：静默记高并按锚点保稳，不触发无效整窗重渲。
  useEffect(() => {
    if (entries.length <= CHAT_VIRTUAL_THRESHOLD || win.vh <= 0) return;
    const flowEl = flow.current;
    const scrollEl = scroll.current;
    if (!flowEl || !scrollEl || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => {
      const s = ctrl.current;
      measureEntryHeights(flowEl, s.heights);
      if (s.opened && !s.stick && s.viewAnchor) {
        if (alignToViewportAnchor(scrollEl, flowEl, s.viewAnchor)) {
          s.programmaticTop = scrollEl.scrollTop;
          syncMetrics(scrollEl);
        }
      }
    });
    for (const child of entryNodes(flowEl)) ro.observe(child);
    return () => ro.disconnect();
  }, [entries.length, range.start, range.end, win.vh]);

  useEffect(() => {
    const s = ctrl.current;
    const el = scroll.current;
    const syncViewH = (box: HTMLDivElement) => {
      const ch = box.clientHeight;
      if (ch <= 0) return;
      const top = Math.round(box.scrollTop);
      setWin((w) => (w.vh === ch ? w : { ...w, vh: ch, top }));
    };
    if (el) {
      syncMetrics(el);
      syncViewH(el);
    }
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(() => {
        const box = scroll.current;
        if (!box) return;
        syncViewH(box);
        if (!followBottom(box)) {
          s.lastClientH = box.clientHeight;
          s.lastScrollH = box.scrollHeight;
        }
      });
      for (const node of [el, flow.current, dock.current]) if (node) observer.observe(node);
    }
    const ac = new AbortController();
    const winOpts = { passive: true, signal: ac.signal };
    const on = <K extends keyof HTMLElementEventMap>(
      type: K,
      fn: (e: HTMLElementEventMap[K]) => void,
      capture = false,
    ) => el?.addEventListener(type, fn, { ...winOpts, capture });
    const releaseFocus = () =>
      s.focusKey && setWin((w) => (w.released === s.focusKey ? w : { ...w, released: s.focusKey }));
    const abortJump = () => {
      if (!scroll.current || !s.jumping) return;
      s.jumping = false;
      if (distBottom(scroll.current) >= NEAR_BOTTOM) s.stick = false;
    };
    const unlockStick = (box: HTMLDivElement | null) => {
      const wasStick = s.stick;
      s.jumping = s.stick = false;
      if (wasStick && box) syncWindowTop(box);
    };
    const onWheel = (e: WheelEvent) => {
      optsRef.current.onUserInteract?.();
      releaseFocus();
      if (scroll.current && e.deltaY < 0 && scroll.current.scrollTop > 0) {
        unlockStick(scroll.current);
      } else {
        abortJump();
      }
    };
    const onTouchStart = (e: TouchEvent) => {
      optsRef.current.onUserInteract?.();
      releaseFocus();
      s.touch = "hold";
      s.touchY = e.touches?.[0]?.clientY ?? null;
      abortJump();
    };
    const onTouchMove = (e: TouchEvent) => {
      if (s.touch === "idle" || s.touchY === null) return;
      const y = e.touches?.[0]?.clientY;
      // 手指向下拖动即向上翻阅历史，立即释放贴底以保留原生惯性滑动。
      if (typeof y === "number" && y > s.touchY + 4 && (scroll.current?.scrollTop ?? 0) > 0) {
        s.touch = "scrolled";
        unlockStick(scroll.current);
      }
    };
    const onTouchEnd = () => {
      s.touchY = null;
      if (s.touch === "idle") return;
      const pin = s.touch === "deferred" && s.stick;
      s.touch = "idle";
      if (pin && scroll.current) followBottom(scroll.current);
    };
    const armSkipPin = () => {
      s.skipPin = true;
      if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
      s.skipRaf = window.requestAnimationFrame(() => {
        s.skipRaf = window.requestAnimationFrame(() => {
          s.skipRaf = null;
          s.skipPin = false;
        });
      });
    };
    el?.addEventListener(CHAT_RELEASE_STICK_EVENT, armSkipPin, winOpts);
    on("wheel", onWheel, true);
    on("touchstart", onTouchStart, true);
    on("touchmove", onTouchMove, true);
    window.addEventListener("touchend", onTouchEnd, winOpts);
    window.addEventListener("touchcancel", onTouchEnd, winOpts);
    on("pointerdown", () => (releaseFocus(), abortJump()));
    on("keydown", abortJump);
    on("scrollend", () => {
      if (!scroll.current || !s.jumping) return;
      s.jumping = false;
      s.stick = distBottom(scroll.current) < NEAR_BOTTOM;
    });
    return () => {
      ac.abort();
      observer?.disconnect();
      if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
      if (s.windowRaf !== null) window.cancelAnimationFrame(s.windowRaf);
      if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
      s.followRaf = s.windowRaf = s.skipRaf = null;
    };
  }, []);

  const onScroll = () => {
    const s = ctrl.current;
    const el = scroll.current;
    if (!el) return;
    if (s.programmaticTop !== null) {
      const expected = s.programmaticTop;
      s.programmaticTop = null;
      if (el.clientHeight === s.lastClientH && Math.abs(el.scrollTop - expected) <= 2) {
        syncMetrics(el);
        return;
      }
    }
    const { lastScrollTop: prevTop, lastClientH: prevClientH } = s;
    const dist = distBottom(el);
    if (el.clientHeight !== prevClientH) {
      const before = el.scrollTop;
      if (followBottom(el) || el.scrollTop !== before) return;
    }
    syncMetrics(el);
    s.viewAnchor = captureViewportAnchor(el, flow.current);
    const movingUp = el.scrollTop < prevTop;
    if (s.jumping) {
      if (dist < NEAR_BOTTOM || el.scrollTop >= s.jumpTarget - BOTTOM_EPSILON) {
        if (dist >= NEAR_BOTTOM) pinBottom(el);
        s.jumping = false;
        s.stick = true;
        return;
      }
      if (el.scrollTop > prevTop) return;
      s.jumping = s.stick = false;
    }
    const wasStick = s.stick;
    if (movingUp && dist > BOTTOM_EPSILON) {
      if (s.touch !== "idle") s.touch = "scrolled";
      s.stick = false;
    } else if (s.touch !== "idle" && s.stick) return;
    else s.stick = dist < NEAR_BOTTOM;
    if (wasStick && !s.stick) syncWindowTop(el);
    if (s.stick) setPill("none");
    else if (dist > SHOW_JUMP) setPill((p) => (p === "none" ? "jump" : p));
    if (
      optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD &&
      s.vh > 0 &&
      s.windowRaf === null
    ) {
      s.windowRaf = window.requestAnimationFrame(() => {
        s.windowRaf = null;
        const box = scroll.current;
        if (!box) return;
        const top = Math.round(box.scrollTop);
        const curEntries = optsRef.current.entries;
        const nextRange = computeChatWindow(
          curEntries,
          s.heights,
          top,
          s.vh,
          !s.opened || (s.stick && !s.jumping),
          s.focusIndex,
        );
        // 仅当起止索引实际变化时才触发重渲，缓冲带内保持零重渲纯原生滚动。
        if (!sameWindowIndices(nextRange, s.range)) {
          setWin((w) => (w.top === top ? { ...w, epoch: w.epoch + 1 } : { ...w, top }));
        }
      });
    }
    if (!s.suppressTopLoad && movingUp && !s.stick && el.scrollTop <= TOP_LOAD_THRESHOLD) {
      triggerLoadEarlier();
    }
  };

  const followIfSticky = useCallback(() => {
    const s = ctrl.current;
    if (!s.stick) return;
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    s.followRaf = window.requestAnimationFrame(() => {
      s.followRaf = null;
      if (scroll.current) followBottom(scroll.current);
    });
  }, []);

  const jump = () => {
    const s = ctrl.current;
    const el = scroll.current;
    Object.assign(s, { stick: true, jumping: true });
    if (s.focusKey) setWin((w) => ({ ...w, released: s.focusKey }));
    setPill("none");
    s.jumpTarget = el ? Math.max(0, el.scrollHeight - el.clientHeight) : 0;
    el?.scrollTo({ top: s.jumpTarget, behavior: "smooth" });
    if (el && distBottom(el) < NEAR_BOTTOM) {
      s.jumping = false;
      s.lastScrollTop = el.scrollTop;
    }
  };

  return {
    scroll,
    flow,
    dock,
    topSpacerRef,
    bottomSpacerRef,
    range,
    away: pill !== "none",
    fresh: pill === "fresh",
    onScroll,
    jump,
    followIfSticky,
  };
}
