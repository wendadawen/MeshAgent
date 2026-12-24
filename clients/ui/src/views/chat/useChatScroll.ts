// 对话滚动与虚拟窗口：贴底、翻页补偿、视口锚点防跳动、搜索与通知定位共用一套控制器。
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { subscribeHostResume } from "../../state/connection";
import {
  buildOffsets,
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
  resolveChatWindow,
  sameWindowIndices,
  type ChatScrollOptions,
  type ChatScrollState,
} from "./chatWindow";
import {
  captureSavedScrollPosition,
  computeRestoredScrollTop,
  forgetScrollPosition,
  readScrollPosition,
  rememberScrollPosition,
  type SavedScrollPosition,
} from "./scrollMemory";
import {
  BOTTOM_EPSILON,
  cancelScrollRafs,
  createChatScrollActions,
  SHOW_JUMP,
  TOP_LOAD_THRESHOLD,
  type ChatScrollWindowState,
  type ScrollPillState,
} from "./chatScrollActions";
import {
  createEntryResizeObserver,
  createSpacerWriter,
  getCachedOffsets,
  hasUnmeasuredEntries,
  needsWindowShift,
} from "./chatScrollObserver";
import { bindChatScrollInput, NEAR_BOTTOM } from "./chatScrollInput";

const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;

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
  const savedInitRef = useRef<SavedScrollPosition | null | undefined>(undefined);
  if (savedInitRef.current === undefined) {
    savedInitRef.current =
      !notificationTarget && !activeMatchKey ? readScrollPosition(options.memoryKey) : null;
  }
  const s = (ctrl.current ??= (() => {
    const init = createChatScrollState(firstSeq, lastSeq, entries.length);
    if (savedInitRef.current) init.stick = false;
    return init;
  })());
  const [pill, setPill] = useState<ScrollPillState>("none");
  const [win, setWin] = useState<ChatScrollWindowState>(() => ({
    vh: 0,
    top: savedInitRef.current?.top ?? 0,
    epoch: 0,
    released: null,
  }));
  const actionsRef = useRef<ReturnType<typeof createChatScrollActions> | null>(null);
  const act = (actionsRef.current ??= createChatScrollActions({
    state: s,
    optsRef,
    scrollRef: scroll,
    flowRef: flow,
    setPill,
    setWin,
  }));

  const searchNavTick = options.searchNavTick ?? 0;
  const matchFocusKey = activeMatchKey ? `m:${activeMatchKey}:${searchNavTick}` : null;
  const focusKey = notificationTarget ? `n:${notificationTarget.id}` : matchFocusKey;
  s.focusKey = focusKey;
  const rawFocusIdx = useMemo(
    () => findFocusIndex(entries, notificationTarget ? null : activeMatchKey, notificationTarget),
    [entries, activeMatchKey, notificationTarget],
  );
  const focusIndex = focusKey && win.released !== focusKey ? rawFocusIdx : null;
  s.focusIndex = focusIndex;
  s.vh = win.vh;
  const anchorTail = (!s.opened && !savedInitRef.current) || (s.stick && !s.jumping);
  // 切回恢复或大页前插时先把锚点纳入窗口，避免布局阶段找不到锚点跌回估算高度。
  const prepending = s.prevFirstSeq !== null && firstSeq !== null && firstSeq < s.prevFirstSeq;
  const anchorKey = !s.opened ? savedInitRef.current?.anchorKey : s.viewAnchor?.key;
  const anchorIndex = anchorKey ? entries.findIndex((e) => e.key === anchorKey) : -1;
  const windowFocus =
    focusIndex ??
    ((!s.opened || (prepending && !anchorTail)) && anchorIndex >= 0 ? anchorIndex : null);
  const freeReading = s.opened && !anchorTail && !prepending && !s.jumping && windowFocus === null;
  const winChanged =
    win.top !== s.appliedWinTop || win.vh !== s.appliedWinVh || win.epoch !== s.appliedWinEpoch;
  const liveScrollTop = scroll.current
    ? Math.round(scroll.current.scrollTop)
    : Math.round(s.lastScrollTop);
  const offsetsTable = useMemo(
    () =>
      entries.length > CHAT_VIRTUAL_THRESHOLD
        ? getCachedOffsets(s.offsetCache, entries, s.heights, s.heightsVersion, buildOffsets)
        : undefined,
    [entries, s.heightsVersion, win.epoch],
  );
  const range = useMemo(
    () =>
      resolveChatWindow({
        entries,
        heights: s.heights,
        offsets: offsetsTable,
        viewHeight: win.vh,
        narrow,
        anchorTail,
        windowFocus,
        freeReading,
        winTop: win.top,
        winChanged,
        liveScrollTop,
        anchorIndex,
        prevRange: s.range,
        prevVirtualized: s.appliedVirtualized,
        prevLen: s.appliedLen,
      }),
    [
      entries,
      s.heights,
      offsetsTable,
      win.vh,
      narrow,
      anchorTail,
      windowFocus,
      freeReading,
      win.top,
      winChanged,
      liveScrollTop,
      anchorIndex,
    ],
  );

  useLayoutEffect(() => {
    const box = scroll.current;
    const area = flow.current;
    const virtualized = Boolean(
      box && area && entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0,
    );
    s.range = range;
    s.appliedWinTop = win.top;
    s.appliedWinVh = win.vh;
    s.appliedWinEpoch = win.epoch;
    s.appliedVirtualized = virtualized;
    s.appliedLen = entries.length;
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
      !s.jumping &&
      focusIndex === null
    ) {
      if (s.stick) {
        if (spacerChanged) act.pinBottom(box);
      } else {
        const aligned = s.viewAnchor ? act.alignViewport(box) : null;
        const actualTop = Math.round(box.scrollTop);
        if (aligned === null || spacerChanged) {
          s.viewAnchor = captureViewportAnchor(box, area);
        }
        // 仅在丢锚露白或真实逼近已挂载边界时切窗，绝不在尾部来新消息时按滞后坐标强切视口。
        const outOfBuffer = needsWindowShift(
          range,
          entries,
          s.heights,
          actualTop,
          win.vh,
          narrow,
          act.getOffsets().offsets,
        );
        if ((aligned === null && Math.abs(actualTop - win.top) > 2) || outOfBuffer) {
          if (!s.viewAnchor) s.viewAnchor = captureViewportAnchor(box, area);
          setWin((w) => (w.top === actualTop ? w : { ...w, top: actualTop }));
        }
      }
    }
  }, [
    entries.length,
    range.start,
    range.end,
    range.topPx,
    range.bottomPx,
    win.vh,
    win.top,
    win.epoch,
    prepending,
    focusIndex,
    narrow,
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
        { narrow, offsets: act.getOffsets() },
      );
      setWin((w) => (w.vh === ch ? w : { ...w, vh: ch }));
      if (!sameWindowIndices(exactRange, range)) return;
    }
    if (notificationTarget && s.appliedTargetId !== notificationTarget.id) {
      if (rawFocusIdx !== null && (rawFocusIdx < range.start || rawFocusIdx > range.end)) return;
      s.lastMatchKey = matchFocusKey;
      if (matchFocusKey) setWin((w) => ({ ...w, released: matchFocusKey }));
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      if (measureEntryHeights(area, s.heights)) s.heightsVersion += 1;
      act.alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) {
      if (focusIndex !== null && activeMatchKey) {
        s.jumping = s.stick = false;
        return;
      }
      // 从隐藏视图（如窄屏列表或工作区）切回时若 smooth 跳转被中断残留 jumping，主动收敛后再补齐贴底高度。
      if (s.jumping && s.stick) act.settleJump(box);
      else if (s.stick) act.followBottom(box);
      return;
    }
    s.opened = true;
    if (activeMatchKey && rawFocusIdx !== null) {
      s.stick = false;
      return;
    }
    if (measureEntryHeights(area, s.heights)) s.heightsVersion += 1;
    const saved = savedInitRef.current;
    savedInitRef.current = null;
    if (saved) {
      s.stick = false;
      s.jumping = false;
      act.setProgrammaticScroll(box, computeRestoredScrollTop(box, area, saved));
      const distance = box.scrollHeight - box.scrollTop - box.clientHeight;
      s.stick = distance <= BOTTOM_EPSILON;
      s.viewAnchor = s.stick ? null : captureViewportAnchor(box, area);
      setPill(s.stick ? "none" : distance > SHOW_JUMP ? "jump" : "none");
      if (box.scrollTop <= TOP_LOAD_THRESHOLD) act.suppressTopBriefly();
      act.syncWindowTop(box);
      return;
    }
    act.alignToAnchor(box, resolveAnchor(area, null));
  }, [
    loaded,
    visible,
    notificationTarget,
    win.vh,
    entries.length,
    rawFocusIdx,
    focusIndex,
    range.start,
    range.end,
    activeMatchKey,
    matchFocusKey,
    narrow,
  ]);

  // 搜索定位：等待目标条目真实挂载后再一次性居中定位，避免先按估算坐标瞬移歪掉或未挂载就提前消费命中。
  useEffect(() => {
    if (notificationTarget) return;
    if (!activeMatchKey || !matchFocusKey) {
      if (s.lastMatchKey) setWin((w) => (w.released ? { ...w, released: null } : w));
      s.lastMatchKey = null;
      return;
    }
    if (!flow.current || rawFocusIdx === null || s.lastMatchKey === matchFocusKey) return;
    const targetNode = flow.current.querySelector<HTMLElement>(
      `[data-entry-key="${escAttr(activeMatchKey)}"]`,
    );
    const box = scroll.current;
    if (!targetNode) return;
    s.lastMatchKey = matchFocusKey;
    s.jumping = s.stick = false;
    act.suppressTopBriefly();
    if (box) {
      const boxRect = box.getBoundingClientRect();
      const targetRect = targetNode.getBoundingClientRect();
      if (boxRect.height > 0 && targetRect.height > 0) {
        const delta = targetRect.top - boxRect.top - (boxRect.height - targetRect.height) / 2;
        act.setProgrammaticScroll(box, box.scrollTop + delta);
        s.viewAnchor = captureViewportAnchor(box, flow.current);
        act.syncWindowTop(box);
        return;
      }
    }
    targetNode.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }, [
    activeMatchKey,
    matchFocusKey,
    rawFocusIdx,
    entries,
    range.start,
    range.end,
    notificationTarget,
  ]);

  // 向上翻页补齐更早消息时的位置补偿。
  useLayoutEffect(() => {
    const el = scroll.current;
    const addedCount = Math.max(0, entries.length - s.prevEntryCount);
    s.prevFirstSeq = firstSeq;
    s.prevEntryCount = entries.length;
    if (!el) return;
    if (prepending) {
      const virtualized = entries.length > CHAT_VIRTUAL_THRESHOLD && win.vh > 0;
      const aligned = virtualized && s.viewAnchor ? act.alignViewport(el) : null;
      const fallback =
        aligned !== null
          ? 0
          : virtualized && s.viewAnchor
            ? addedCount * ESTIMATED_ENTRY_H
            : computePrependDelta(el, flow.current, s.pendingAnchor, s.lastScrollH);
      s.pendingAnchor = null;
      if (fallback > 0) {
        act.setProgrammaticScroll(el, el.scrollTop + fallback);
        act.syncWindowTop(el);
      }
      if (aligned || fallback > 0) {
        act.suppressTopBriefly();
        s.viewAnchor = captureViewportAnchor(el, flow.current);
        act.suppressFollowBriefly();
      }
    }
    s.lastScrollH = el.scrollHeight;
  }, [firstSeq, entries.length, win.vh, prepending]);

  useEffect(() => {
    if (!loadingMore) s.pendingAnchor = null;
    const el = scroll.current;
    if (!el || !canAutoFill || el.clientHeight <= 0) return;
    if (el.scrollHeight <= el.clientHeight + AUTO_FILL_MARGIN) act.triggerLoadEarlier();
  }, [canAutoFill, firstSeq, loadingMore, options.onLoadEarlier]);

  useLayoutEffect(() => {
    const prevLast = s.prevLastSeq;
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
    if (prevLast > 0 && lastSeq > prevLast && !s.stick) setPill("fresh");
    if (scroll.current) act.followBottom(scroll.current);
  }, [lastSeq]);

  // 单例增量条目 ResizeObserver：短对话也提前沉淀实测高度，平滑跨过虚拟化阈值且拦截上方异变跳动。
  useEffect(() => {
    entryObserverRef.current?.sync(flow.current, entries.length > 0);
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
          act.alignViewport(scrollEl);
        }
      },
    });
    entryObserverRef.current = entryObserver;
    const syncViewH = (box: HTMLDivElement) => {
      const ch = box.clientHeight;
      if (ch <= 0) return;
      if (s.opened && !s.stick && !s.jumping && s.vh !== ch) {
        const freshAnchor = captureViewportAnchor(box, flow.current);
        if (freshAnchor) s.viewAnchor = freshAnchor;
      }
      // 尚未完成首屏定位前只同步视口高度，绝不用初始 scrollTop=0 覆盖已恢复的记忆坐标。
      const top = Math.round(box.scrollTop);
      setWin((w) => (w.vh === ch ? w : s.opened ? { ...w, vh: ch, top } : { ...w, vh: ch }));
    };
    if (el) {
      act.syncMetrics(el);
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
          if (!act.followBottom(box)) {
            s.lastClientH = box.clientHeight;
            s.lastScrollH = box.scrollHeight;
          }
        });
      });
      for (const node of [el, flow.current, dock.current]) if (node) observer.observe(node);
    }
    const onHostResume = () => {
      if (typeof document !== "undefined" && document.hidden) return;
      const box = scroll.current;
      if (!box) return;
      syncViewH(box);
      if (s.stick && !s.jumping) {
        act.followBottom(box);
        act.syncWindowTop(box, { force: true });
      } else {
        const freshAnchor = captureViewportAnchor(box, flow.current);
        if (freshAnchor) s.viewAnchor = freshAnchor;
        act.syncWindowTop(box, { force: !freshAnchor });
      }
    };
    const offResume = subscribeHostResume(onHostResume);
    const unbind =
      el &&
      bindChatScrollInput(el, s, {
        interact: () => optsRef.current.onUserInteract?.(),
        releaseFocus: () => {
          const key = s.focusKey;
          if (key) setWin((w) => (w.released === key ? w : { ...w, released: key }));
        },
        syncWindowTop: (box) => {
          if (!s.stick) s.viewAnchor = captureViewportAnchor(box, flow.current);
          act.syncWindowTop(box, { force: true });
        },
        followBottom: act.followBottom,
        settleJump: act.settleJump,
        onExpandSettled: (box) => {
          if (!s.stick) return;
          const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
          if (dist > BOTTOM_EPSILON) {
            s.stick = false;
            s.viewAnchor = captureViewportAnchor(box, flow.current);
            if (dist > SHOW_JUMP) setPill((p) => (p === "none" ? "jump" : p));
            act.syncWindowTop(box);
          }
        },
      });
    return () => {
      offResume();
      unbind?.();
      observer?.disconnect();
      entryObserver.disconnect();
      entryObserverRef.current = null;
      cancelScrollRafs(s);
    };
  }, []);

  // 卸载前在 DOM 仍可测量的 layout 阶段记录非贴底会话的阅读位置（贴底会话清除记录以始终跟底）。
  useLayoutEffect(
    () => () => {
      const key = optsRef.current.memoryKey;
      if (!key || !s.opened) return;
      const box = scroll.current;
      if (s.stick || !box) {
        forgetScrollPosition(key);
        return;
      }
      // 容器已被隐藏折成 0 高度时保留已有阅读记录，避免把历史定位覆盖成 0。
      if (box.clientHeight <= 0 && box.scrollTop === 0) return;
      rememberScrollPosition(key, captureSavedScrollPosition(box, flow.current));
    },
    [],
  );

  return {
    scroll,
    flow,
    dock,
    topSpacerRef,
    bottomSpacerRef,
    range,
    away: pill !== "none",
    fresh: pill === "fresh",
    onScroll: act.handleScroll,
    jump: act.jump,
    followOnSend: act.followOnSend,
  };
}
