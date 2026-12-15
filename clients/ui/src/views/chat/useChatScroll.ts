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
  escAttr,
  ESTIMATED_ENTRY_H,
  findFocusIndex,
  measureEntryHeights,
  resolveAnchor,
  sameWindowIndices,
  type ChatScrollState,
  type ScrollNotificationTarget,
} from "./chatWindow";
import {
  canFollowBottom,
  createEntryResizeObserver,
  createSpacerWriter,
  getCachedOffsets,
  hasUnmeasuredEntries,
} from "./chatScrollObserver";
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
  narrow?: boolean;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget | null;
  onLoadEarlier: () => void;
  onNotificationTargetApplied?: (id: number) => void;
  onUserInteract?: () => void;
}

export function useChatScroll(options: ChatScrollOptions) {
  const { entries, firstSeq, lastSeq, loaded, hasMore, loadingMore } = options;
  const visible = options.visible ?? true;
  const narrow = options.narrow ?? false;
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
  const spacerWriterRef = useRef<ReturnType<typeof createSpacerWriter> | null>(null);
  const spacerWriter = (spacerWriterRef.current ??= createSpacerWriter());
  const entryObserverRef = useRef<ReturnType<typeof createEntryResizeObserver> | null>(null);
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
  const offsetsTable = useMemo(
    () =>
      entries.length > CHAT_VIRTUAL_THRESHOLD
        ? getCachedOffsets(s.offsetCache, entries, s.heights, s.heightsVersion, buildOffsets)
        : undefined,
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, s.heightsVersion, win.epoch],
  );
  const range = useMemo(
    () =>
      computeChatWindow(entries, s.heights, win.top, win.vh, anchorTail, windowFocus, {
        narrow,
        offsets: offsetsTable,
      }),
    [entries, s.heights, win.top, win.vh, anchorTail, windowFocus, narrow, offsetsTable],
  );
  s.range = range;

  const getOffsets = () =>
    getCachedOffsets(
      s.offsetCache,
      optsRef.current.entries,
      s.heights,
      s.heightsVersion,
      buildOffsets,
    );
  const syncMetrics = (box: HTMLDivElement) => {
    Object.assign(s, {
      lastClientH: box.clientHeight,
      lastScrollH: box.scrollHeight,
      lastScrollTop: box.scrollTop,
    });
  };
  const setProgrammaticScroll = (box: HTMLDivElement, nextTop: number) => {
    const clamped = Math.max(0, nextTop);
    box.scrollTop = clamped;
    s.programmaticTop = box.scrollTop;
    syncMetrics(box);
  };
  const syncWindowTop = (box: HTMLDivElement) => {
    const top = Math.round(box.scrollTop);
    const curEntries = optsRef.current.entries;
    if (curEntries.length <= CHAT_VIRTUAL_THRESHOLD || s.vh <= 0) return;
    const nextRange = computeChatWindow(
      curEntries,
      s.heights,
      top,
      s.vh,
      !s.opened || (s.stick && !s.jumping),
      s.focusIndex,
      { narrow: optsRef.current.narrow, offsets: getOffsets() },
    );
    if (!sameWindowIndices(nextRange, s.range) || s.focusIndex !== null) {
      setWin((w) => (w.top === top ? { ...w, epoch: w.epoch + 1 } : { ...w, top }));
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
    s.viewAnchor = null;
  };
  const settleJump = (box: HTMLDivElement) => {
    s.stick = true;
    pinBottom(box);
    syncWindowTop(box);
  };
  // 唯一贴底入口。视口变高把滚动夹住时仍钉底；用户主动上滑则放过。
  const followBottom = (box: HTMLDivElement): boolean => {
    if (!canFollowBottom(box, s, optsRef.current.visible === false, BOTTOM_EPSILON)) return false;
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
    const distance = s.lastScrollH - s.lastScrollTop - s.lastClientH;
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = s.stick ? null : captureViewportAnchor(box, flow.current);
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

  useLayoutEffect(() => {
    const box = scroll.current;
    const area = flow.current;
    const virtualized = Boolean(
      box && area && entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0,
    );
    if (
      virtualized &&
      area &&
      hasUnmeasuredEntries(area, s.heights) &&
      measureEntryHeights(area, s.heights)
    ) {
      s.heightsVersion += 1;
    }
    const spacerChanged = spacerWriter.apply(
      topSpacerRef.current,
      range.topPx,
      bottomSpacerRef.current,
      range.bottomPx,
    );
    if (
      virtualized &&
      box &&
      area &&
      !prepending &&
      s.opened &&
      !s.stick &&
      !s.jumping &&
      s.viewAnchor &&
      focusIndex === null &&
      spacerChanged
    ) {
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

  useLayoutEffect(() => {
    if (!visible) return;
    const box = scroll.current;
    const area = flow.current;
    if (!loaded || !box || !area) return;
    const ch = box.clientHeight;
    if (entries.length > CHAT_VIRTUAL_THRESHOLD && ch > 0 && win.vh !== ch) {
      s.vh = ch;
      const exactRange = computeChatWindow(
        entries,
        s.heights,
        win.top,
        ch,
        anchorTail,
        windowFocus,
        {
          narrow,
          offsets: getOffsets(),
        },
      );
      setWin((w) => (w.vh === ch ? w : { ...w, vh: ch }));
      if (!sameWindowIndices(exactRange, range)) return;
    }
    if (notificationTarget && s.appliedTargetId !== notificationTarget.id) {
      if (rawFocusIdx !== null && (rawFocusIdx < range.start || rawFocusIdx > range.end)) return;
      s.lastMatchKey = activeMatchKey;
      if (activeMatchKey) setWin((w) => ({ ...w, released: `m:${activeMatchKey}` }));
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      if (measureEntryHeights(area, s.heights)) s.heightsVersion += 1;
      alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) return;
    s.opened = true;
    if (activeMatchKey && rawFocusIdx !== null) return;
    if (measureEntryHeights(area, s.heights)) s.heightsVersion += 1;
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
    narrow,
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
      const top = Math.max(0, (getOffsets().offsets[rawFocusIdx] ?? 0) - box.clientHeight / 2);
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

  // 单例增量条目 ResizeObserver：切窗时仅 diff 增删 observe/unobserve，不销毁重建。
  useEffect(() => {
    entryObserverRef.current?.sync(
      flow.current,
      entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0,
    );
  }, [entries.length, range.start, range.end, win.vh]);

  useEffect(() => {
    const el = scroll.current;
    const entryObserver = createEntryResizeObserver({
      getFlow: () => flow.current,
      heights: s.heights,
      onHeightChanged: () => {
        s.heightsVersion += 1;
      },
      onMeasure: () => {
        const scrollEl = scroll.current;
        if (
          scrollEl &&
          s.opened &&
          !s.stick &&
          !s.jumping &&
          s.viewAnchor &&
          s.focusIndex === null
        ) {
          alignViewport(scrollEl);
        }
      },
    });
    entryObserverRef.current = entryObserver;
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
        if (s.resizeRaf !== null) return;
        s.resizeRaf = window.requestAnimationFrame(() => {
          s.resizeRaf = null;
          const box = scroll.current;
          if (!box) return;
          syncViewH(box);
          if (!followBottom(box)) {
            s.lastClientH = box.clientHeight;
            s.lastScrollH = box.scrollHeight;
          }
        });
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
      entryObserver.disconnect();
      entryObserverRef.current = null;
      if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
      if (s.windowRaf !== null) window.cancelAnimationFrame(s.windowRaf);
      if (s.resizeRaf !== null) window.cancelAnimationFrame(s.resizeRaf);
      s.followRaf = s.windowRaf = s.resizeRaf = null;
    };
  }, []);

  const onScroll = () => {
    const el = scroll.current;
    if (!el) return;
    const ch = el.clientHeight;
    const sh = el.scrollHeight;
    const st = el.scrollTop;
    if (s.programmaticTop !== null) {
      const expected = s.programmaticTop;
      s.programmaticTop = null;
      if (ch === s.lastClientH && Math.abs(st - expected) <= 2) {
        s.lastClientH = ch;
        s.lastScrollH = sh;
        s.lastScrollTop = st;
        return;
      }
    }
    const { lastScrollTop: prevTop, lastClientH: prevClientH } = s;
    const dist = sh - st - ch;
    if (ch !== prevClientH) {
      if (followBottom(el) || el.scrollTop !== st) return;
    }
    s.lastClientH = ch;
    s.lastScrollH = sh;
    s.lastScrollTop = st;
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
          { narrow: optsRef.current.narrow, offsets: getOffsets() },
        );
        if (!s.stick && s.opened && !s.jumping) {
          s.viewAnchor = captureViewportAnchor(box, flow.current);
        }
        // 仅当起止索引实际变化时才触发重渲，缓冲带内保持零重渲纯原生滚动。
        if (!sameWindowIndices(nextRange, s.range)) {
          setWin((w) => (w.top === top ? { ...w, epoch: w.epoch + 1 } : { ...w, top }));
        }
      });
    }
    const movingUp = st < prevTop;
    if (s.jumping) {
      if (dist < NEAR_BOTTOM || st >= s.jumpTarget - BOTTOM_EPSILON) {
        settleJump(el);
        return;
      }
      if (st > prevTop) return;
      s.jumping = s.stick = false;
    }
    const wasStick = s.stick;
    if (movingUp && dist > BOTTOM_EPSILON) {
      if (s.touch !== "idle") s.touch = "scrolled";
      s.stick = false;
    } else if (s.touch !== "idle" && s.stick) return;
    else s.stick = dist < NEAR_BOTTOM;
    if (wasStick && !s.stick) {
      s.viewAnchor = captureViewportAnchor(el, flow.current);
      syncWindowTop(el);
    }
    if (s.stick) {
      s.viewAnchor = null;
      setPill("none");
    } else if (dist > SHOW_JUMP) {
      setPill((p) => (p === "none" ? "jump" : p));
    }
    if (!s.suppressTopLoad && movingUp && !s.stick && st <= TOP_LOAD_THRESHOLD) {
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
    if (el) {
      const target = Math.max(0, el.scrollHeight - el.clientHeight);
      s.jumpTarget = target;
      el.scrollTo({ top: target, behavior: "smooth" });
      if (target - el.scrollTop < NEAR_BOTTOM) settleJump(el);
    } else {
      s.jumpTarget = 0;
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
