// 对话滚动与虚拟窗口：贴底、翻页补偿、视口锚点防跳动、搜索与通知定位共用一套控制器。
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { subscribeHostResume } from "../../state/connection";
import {
  buildOffsets,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  computePrependDelta,
  createChatScrollState,
  distBottom,
  escAttr,
  ESTIMATED_ENTRY_H,
  findFocusIndex,
  measureEntryHeights,
  resolveAnchor,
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
} from "./chatScrollActions";
import {
  createEntryResizeObserver,
  createSpacerWriter,
  getCachedOffsets,
  hasUnmeasuredEntries,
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
  const jumpTimerRef = useRef<number | null>(null);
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
  const [pill, setPill] = useState<"none" | "jump" | "fresh">("none");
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
  const anchorTail = (!s.opened && !savedInitRef.current) || (s.stick && !s.jumping);
  // 切回恢复或大页前插时先把锚点纳入窗口，避免布局阶段找不到锚点跌回估算高度。
  const prepending = s.prevFirstSeq !== null && firstSeq !== null && firstSeq < s.prevFirstSeq;
  const anchorKey = !s.opened
    ? savedInitRef.current?.anchorKey
    : prepending && !anchorTail
      ? s.viewAnchor?.key
      : null;
  const anchorIndex = anchorKey ? entries.findIndex((e) => e.key === anchorKey) : -1;
  const windowFocus = focusIndex ?? (anchorIndex < 0 ? null : anchorIndex);
  const offsetsTable = useMemo(
    () =>
      entries.length > CHAT_VIRTUAL_THRESHOLD
        ? getCachedOffsets(s.offsetCache, entries, s.heights, s.heightsVersion, buildOffsets)
        : undefined,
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
        // 时间线重载或宿主页恢复后若实际滚动位置已偏离虚拟窗口坐标，立刻回对齐防止露白垫片。
        if (
          (aligned === null && Math.abs(actualTop - win.top) > 2) ||
          Math.abs(actualTop - win.top) > Math.max(120, Math.round(win.vh * 0.25))
        ) {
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
        { narrow, offsets: act.getOffsets() },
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
      act.alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) {
      // 从隐藏视图（如窄屏列表或工作区）切回时若 smooth 跳转被中断残留 jumping，主动收敛后再补齐贴底高度。
      if (s.jumping && s.stick) act.settleJump(box);
      else if (s.stick) act.followBottom(box);
      return;
    }
    s.opened = true;
    if (activeMatchKey && rawFocusIdx !== null) return;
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
      act.syncWindowTop(box, { force: true });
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
    range.start,
    range.end,
    activeMatchKey,
    narrow,
  ]);

  // 搜索定位：仅在选中匹配项切换且目标条目已加载时滚动，不在流式更新 entries 时把用户拽回。
  useEffect(() => {
    if (notificationTarget) return;
    if (!activeMatchKey) {
      if (s.lastMatchKey) setWin((w) => (w.released ? { ...w, released: null } : w));
      s.lastMatchKey = null;
      return;
    }
    if (!flow.current || rawFocusIdx === null || s.lastMatchKey === activeMatchKey) return;
    const targetNode = flow.current.querySelector<HTMLElement>(
      `[data-entry-key="${escAttr(activeMatchKey)}"]`,
    );
    const box = scroll.current;
    if (!targetNode && !(box && entries.length > CHAT_VIRTUAL_THRESHOLD)) return;
    s.lastMatchKey = activeMatchKey;
    s.jumping = s.stick = false;
    act.suppressTopBriefly();
    if (box && entries.length > CHAT_VIRTUAL_THRESHOLD) {
      const top = Math.max(0, (act.getOffsets().offsets[rawFocusIdx] ?? 0) - box.clientHeight / 2);
      act.setProgrammaticScroll(box, top);
      act.syncWindowTop(box);
      s.viewAnchor = captureViewportAnchor(box, flow.current);
    }
    targetNode?.scrollIntoView?.({ block: "center", behavior: "smooth" });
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
          act.alignViewport(scrollEl);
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
        const actualTop = Math.round(box.scrollTop);
        setWin((w) => (w.top === actualTop ? w : { ...w, top: actualTop }));
        act.syncWindowTop(box, { force: true });
      }
    };
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onHostResume);
    }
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
          if (!s.stick && !s.viewAnchor) s.viewAnchor = captureViewportAnchor(box, flow.current);
          act.syncWindowTop(box, { force: true });
        },
        followBottom: act.followBottom,
        settleJump: act.settleJump,
      });
    return () => {
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onHostResume);
      }
      offResume();
      unbind?.();
      observer?.disconnect();
      entryObserver.disconnect();
      entryObserverRef.current = null;
      if (jumpTimerRef.current !== null) window.clearTimeout(jumpTimerRef.current);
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
      rememberScrollPosition(key, captureSavedScrollPosition(box, flow.current));
    },
    [],
  );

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
      if (act.followBottom(el) || el.scrollTop !== st) return;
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
        if (scroll.current) act.syncWindowTop(scroll.current, { captureAnchor: true });
      });
    }
    const movingUp = st < prevTop;
    if (s.jumping) {
      if (dist < NEAR_BOTTOM || st >= s.jumpTarget - BOTTOM_EPSILON) {
        act.settleJump(el);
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
    else s.stick = dist <= BOTTOM_EPSILON;
    if (wasStick && !s.stick) {
      s.viewAnchor = captureViewportAnchor(el, flow.current);
      act.syncWindowTop(el, { force: true });
    }
    if (s.stick) {
      s.viewAnchor = null;
      setPill("none");
      forgetScrollPosition(optsRef.current.memoryKey);
    } else if (dist > SHOW_JUMP) {
      setPill((p) => (p === "none" ? "jump" : p));
    }
    if (!s.suppressTopLoad && movingUp && !s.stick && st <= TOP_LOAD_THRESHOLD) {
      act.triggerLoadEarlier();
    }
  };

  /** 用户在贴底或近底区域（未达「回到底部」阈值）主动发消息时恢复贴底跟随并连续两帧滚到底部；远距翻看历史时不打断阅读。 */
  const followOnSend = useCallback(() => {
    const cur = scroll.current;
    if (!s.stick && (!cur || distBottom(cur) > SHOW_JUMP)) return;
    Object.assign(s, {
      stick: true,
      jumping: false,
      skipPin: false,
      suppressFollow: false,
      touch: "idle",
      viewAnchor: null,
    });
    if (s.focusKey) {
      setWin((w) => (w.released === s.focusKey ? w : { ...w, released: s.focusKey }));
    }
    setPill("none");
    forgetScrollPosition(optsRef.current.memoryKey);
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    s.followRaf = window.requestAnimationFrame(() => {
      const box = scroll.current;
      if (!box || !s.stick) {
        s.followRaf = null;
        return;
      }
      act.settleJump(box);
      s.followRaf = window.requestAnimationFrame(() => {
        s.followRaf = null;
        if (scroll.current && s.stick) act.pinBottom(scroll.current);
      });
    });
  }, []);

  const jump = () => {
    const el = scroll.current;
    Object.assign(s, { stick: true, jumping: true });
    if (s.focusKey) setWin((w) => ({ ...w, released: s.focusKey }));
    setPill("none");
    if (jumpTimerRef.current !== null) window.clearTimeout(jumpTimerRef.current);
    jumpTimerRef.current = null;
    if (!el) {
      s.jumpTarget = 0;
      return;
    }
    const target = Math.max(0, el.scrollHeight - el.clientHeight);
    s.jumpTarget = target;
    el.scrollTo({ top: target, behavior: "smooth" });
    if (target - el.scrollTop < NEAR_BOTTOM) act.settleJump(el);
    else {
      jumpTimerRef.current = window.setTimeout(() => {
        jumpTimerRef.current = null;
        if (scroll.current && s.jumping && s.stick) act.settleJump(scroll.current);
      }, 800);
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
    followOnSend,
  };
}
