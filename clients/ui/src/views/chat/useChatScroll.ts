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
  createChatScrollState,
  distBottom,
  entryNodes,
  escAttr,
  ESTIMATED_ENTRY_H,
  findFocusIndex,
  measureEntryHeights,
  resolveAnchor,
  sameWindowIndices,
  type ChatScrollState,
  type ScrollNotificationTarget,
} from "./chatWindow";
import { bindChatScrollInput, NEAR_BOTTOM } from "./chatScrollInput";

const BOTTOM_EPSILON = 20;
const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;
const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;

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
  const ctrl = useRef<ChatScrollState | null>(null);
  const s = (ctrl.current ??= createChatScrollState(firstSeq, lastSeq, entries.length));
  const [pill, setPill] = useState<"none" | "jump" | "fresh">("none");
  const [win, setWin] = useState({ vh: 0, top: 0, epoch: 0, released: null as string | null });
  const focusKey = notificationTarget
    ? `n:${notificationTarget.id}`
    : activeMatchKey
      ? `m:${activeMatchKey}`
      : null;
  s.focusKey = focusKey;
  const rawFocusIdx = useMemo(
    () => findFocusIndex(entries, notificationTarget ? null : activeMatchKey, notificationTarget),
    [entries, activeMatchKey, notificationTarget],
  );
  const focusIndex = focusKey && win.released !== focusKey ? rawFocusIdx : null;
  s.focusIndex = focusIndex;
  s.vh = win.vh;
  const anchorTail = !s.opened || (s.stick && !s.jumping);
  // 大页插入时先把旧锚点纳入窗口，避免布局阶段只能按条数猜高度。
  const prev = s.prevFirstSeq;
  const prepending = prev !== null && firstSeq !== null && firstSeq < prev;
  const anchorIndex =
    prepending && !anchorTail && s.viewAnchor
      ? entries.findIndex((e) => e.key === s.viewAnchor?.key)
      : -1;
  const windowFocus = focusIndex ?? (anchorIndex < 0 ? null : anchorIndex);
  const range = useMemo(
    () => computeChatWindow(entries, s.heights, win.top, win.vh, anchorTail, windowFocus),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, win.top, win.vh, win.epoch, anchorTail, windowFocus],
  );
  s.range = range;

  const syncMetrics = (box: HTMLDivElement) => {
    s.lastClientH = box.clientHeight;
    s.lastScrollH = box.scrollHeight;
    s.lastScrollTop = box.scrollTop;
  };
  const setProgrammaticScroll = (box: HTMLDivElement, nextTop: number) => {
    const clamped = Math.max(0, nextTop);
    box.scrollTop = clamped;
    s.programmaticTop = box.scrollTop;
    syncMetrics(box);
  };
  const syncWindowTop = (box: HTMLDivElement) => {
    const top = Math.round(box.scrollTop);
    if (optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && s.vh > 0) {
      setWin((w) => (w.top === top ? w : { ...w, top }));
    }
  };
  const alignViewport = (box: HTMLDivElement) => {
    const adjusted = alignToViewportAnchor(box, flow.current, s.viewAnchor);
    if (adjusted) {
      s.programmaticTop = box.scrollTop;
      syncMetrics(box);
      syncWindowTop(box);
    }
    return adjusted;
  };
  const suppressTopBriefly = () => {
    s.suppressTopLoad = true;
    window.requestAnimationFrame(() => (s.suppressTopLoad = false));
  };
  const pinBottom = (box: HTMLDivElement) => {
    s.jumping = false;
    setProgrammaticScroll(box, box.scrollHeight - box.clientHeight);
    s.viewAnchor = captureViewportAnchor(box, flow.current);
  };
  const settleJump = (box: HTMLDivElement) => {
    s.stick = true;
    pinBottom(box);
    syncWindowTop(box);
  };
  // 唯一贴底入口。视口变高把滚动夹住时仍钉底；用户主动上滑则放过。
  const followBottom = (box: HTMLDivElement): boolean => {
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
    s.jumping = false;
    if (!target) {
      settleJump(box);
      setPill("none");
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
    s.pendingAnchor = capturePrependAnchor(scroll.current, flow.current);
    s.viewAnchor = captureViewportAnchor(scroll.current, flow.current);
    cur.onLoadEarlier();
  };

  // 更新虚拟垫片高度；切窗或高度变化后按视口首节点精确回补，彻底消除上滑跳动。
  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${range.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${range.bottomPx}px`);
    const box = scroll.current;
    const area = flow.current;
    if (!box || !area || entries.length <= CHAT_VIRTUAL_THRESHOLD || win.vh <= 0) return;
    measureEntryHeights(area, s.heights);
    // 翻页由专门的布局阶段独占补偿；新定位也不能先被历史锚点拉回。
    if (!prepending && s.opened && !s.stick && !s.jumping && s.viewAnchor && focusIndex === null) {
      alignViewport(box);
      s.viewAnchor = captureViewportAnchor(box, area);
    }
  }, [
    entries.length,
    range.start,
    range.end,
    range.topPx,
    range.bottomPx,
    win.vh,
    prepending,
    focusIndex,
  ]);

  // 首次进入会话或通知定位：先确认真实视口高度，再对齐已挂载的目标。
  useLayoutEffect(() => {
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
      // 已加载但已折叠/过期的目标按 resolveAnchor 降级；搜索焦点不能抢回窗口。
      if (rawFocusIdx !== null && (rawFocusIdx < range.start || rawFocusIdx > range.end)) return;
      s.lastMatchKey = activeMatchKey;
      if (activeMatchKey) setWin((w) => ({ ...w, released: `m:${activeMatchKey}` }));
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      measureEntryHeights(area, s.heights);
      alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) return;
    s.opened = true;
    if (activeMatchKey && rawFocusIdx !== null) return;
    measureEntryHeights(area, s.heights);
    alignToAnchor(box, resolveAnchor(area, null));
  }, [
    loaded,
    visible,
    notificationTarget,
    win.vh,
    entries.length,
    rawFocusIdx,
    range.start,
    range.end,
    activeMatchKey,
  ]);

  // 搜索定位：仅在选中匹配项切换时滚动，不在流式输出更新 entries 时把用户拽回。
  useEffect(() => {
    if (notificationTarget) return;
    if (!activeMatchKey) {
      if (s.lastMatchKey) setWin((w) => (w.released ? { ...w, released: null } : w));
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
      syncWindowTop(box);
      s.viewAnchor = captureViewportAnchor(box, flow.current);
    }
    flow.current
      .querySelector<HTMLElement>(`[data-entry-key="${escAttr(activeMatchKey)}"]`)
      ?.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }, [activeMatchKey, rawFocusIdx, entries, notificationTarget]);

  // 向上翻页补齐更早消息时的位置补偿。
  useLayoutEffect(() => {
    const el = scroll.current;
    const addedCount = Math.max(0, entries.length - s.prevEntryCount);
    s.prevFirstSeq = firstSeq;
    s.prevEntryCount = entries.length;
    if (!el) return;
    if (prepending) {
      const virtualized = entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0;
      const aligned = virtualized && s.viewAnchor ? alignViewport(el) : null;
      const fallback =
        aligned !== null
          ? 0
          : virtualized && s.viewAnchor
            ? addedCount * ESTIMATED_ENTRY_H
            : computePrependDelta(el, flow.current, s.pendingAnchor, s.lastScrollH);
      s.pendingAnchor = null;
      if (fallback > 0) {
        setProgrammaticScroll(el, el.scrollTop + fallback);
        syncWindowTop(el);
      }
      if (aligned || fallback > 0) {
        suppressTopBriefly();
        s.viewAnchor = captureViewportAnchor(el, flow.current);
        s.suppressFollow = true;
        window.requestAnimationFrame(() => {
          s.suppressFollow = false;
        });
      }
    }
    s.lastScrollH = el.scrollHeight;
  }, [firstSeq, entries.length, win.vh, prepending]);

  useEffect(() => {
    if (!loadingMore) s.pendingAnchor = null;
    const el = scroll.current;
    if (!el || !canAutoFill || el.clientHeight <= 0) return;
    if (el.scrollHeight <= el.clientHeight + AUTO_FILL_MARGIN) triggerLoadEarlier();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [canAutoFill, firstSeq, loadingMore, options.onLoadEarlier]);

  useLayoutEffect(() => {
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
      measureEntryHeights(flowEl, s.heights);
      if (s.opened && !s.stick && !s.jumping && s.viewAnchor && s.focusIndex === null)
        alignViewport(scrollEl);
    });
    for (const child of entryNodes(flowEl)) ro.observe(child);
    return () => ro.disconnect();
  }, [entries.length, range.start, range.end, win.vh]);

  useEffect(() => {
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
    const unbind =
      el &&
      bindChatScrollInput(el, s, {
        interact: () => optsRef.current.onUserInteract?.(),
        releaseFocus: () => {
          const key = s.focusKey;
          if (key) setWin((w) => (w.released === key ? w : { ...w, released: key }));
        },
        syncWindowTop,
        followBottom,
        settleJump,
      });
    return () => {
      unbind?.();
      observer?.disconnect();
      if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
      if (s.windowRaf !== null) window.cancelAnimationFrame(s.windowRaf);
      s.followRaf = s.windowRaf = null;
    };
  }, []);

  const onScroll = () => {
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
    const movingUp = el.scrollTop < prevTop;
    if (s.jumping) {
      if (dist < NEAR_BOTTOM || el.scrollTop >= s.jumpTarget - BOTTOM_EPSILON) {
        settleJump(el);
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
    if (!s.suppressTopLoad && movingUp && !s.stick && el.scrollTop <= TOP_LOAD_THRESHOLD) {
      triggerLoadEarlier();
    }
  };

  const followIfSticky = useCallback(() => {
    if (!s.stick) return;
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    s.followRaf = window.requestAnimationFrame(() => {
      s.followRaf = null;
      if (scroll.current) followBottom(scroll.current);
    });
  }, []);

  const jump = () => {
    const el = scroll.current;
    Object.assign(s, { stick: true, jumping: true });
    if (s.focusKey) setWin((w) => ({ ...w, released: s.focusKey }));
    setPill("none");
    s.jumpTarget = el ? Math.max(0, el.scrollHeight - el.clientHeight) : 0;
    el?.scrollTo({ top: s.jumpTarget, behavior: "smooth" });
    if (el && distBottom(el) < NEAR_BOTTOM) settleJump(el);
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
