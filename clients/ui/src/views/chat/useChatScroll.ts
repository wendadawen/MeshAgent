// 对话滚动与虚拟窗口：贴底、翻页补偿、视口锚点防跳动、搜索与通知定位共用一套控制器。
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Entry } from "../../state/types";
import {
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  createChatScrollState,
  distBottom,
  findFocusIndex,
  getCachedOffsets,
  measureEntryHeights,
  resolveAnchor,
  resolveChatWindow,
  sameWindowIndices,
  type ChatScrollOptions,
  type ChatScrollState,
} from "./chatWindow";
import {
  captureSavedScrollPosition,
  forgetScrollPosition,
  readScrollPosition,
  rememberScrollPosition,
  type SavedScrollPosition,
} from "./scrollMemory";
import {
  BOTTOM_EPSILON,
  canAutoFillTimeline,
  cancelScrollRafs,
  createChatScrollActions,
  getPillThresholds,
  type ChatScrollWindowState,
  type ScrollPillState,
} from "./chatScrollActions";
import {
  bindChatScrollRuntime,
  createSpacerWriter,
  hasUnmeasuredEntries,
  type EntryObserverController,
} from "./chatScrollObserver";

/** 计算尾部可见内容签名，仅在新增可见消息或末条正文/部件真实变化时递增，过滤 context_updated 等元事件。 */
function getTailContentSignature(entries: readonly Entry[]): string {
  const len = entries.length;
  if (len === 0) return "";
  const tail = entries[len - 1]!;
  switch (tail.kind) {
    case "user":
      return `u:${tail.key}:${tail.text.length}:${tail.images.length}`;
    case "note":
      return `n:${tail.key}:${tail.text.length}`;
    case "error":
      return `e:${tail.key}:${tail.error.code}:${tail.error.detail.length}`;
    case "turn": {
      let partChars = 0;
      let partStates = 0;
      for (const p of tail.parts) {
        if (p.kind === "text" || p.kind === "think" || p.kind === "steer") {
          partChars += p.text.length;
        } else if (p.kind === "tool") {
          partChars += p.output?.length ?? 0;
          if (p.ok !== null) partStates += 1;
        } else if (p.kind === "approval") {
          if (p.decision !== null || p.cancelled) partStates += 1;
        } else if (p.kind === "question") {
          if (p.answer !== null || p.cancelled) partStates += 1;
        }
      }
      return `t:${tail.key}:${tail.state}:${tail.parts.length}:${partChars}:${partStates}:${tail.error ? `${tail.error.code}:${tail.error.detail.length}` : ""}`;
    }
  }
}

export function useChatScroll(options: ChatScrollOptions) {
  const { entries, firstSeq, lastSeq, loaded, loadingMore } = options;
  const visible = options.visible ?? true;
  const narrow = options.narrow ?? false;
  const activeMatchKey = options.activeMatchKey ?? null;
  const notificationTarget = options.notificationTarget ?? null;
  const canAutoFill = canAutoFillTimeline(options);
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const dock = useRef<HTMLDivElement>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const spacerWriterRef = useRef<ReturnType<typeof createSpacerWriter> | null>(null);
  const spacerWriter = (spacerWriterRef.current ??= createSpacerWriter());
  const entryObserverRef = useRef<EntryObserverController | null>(null);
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

  const activeMatchPartId = options.activeMatchPartId ?? null;
  const searchNavTick = options.searchNavTick ?? 0;
  const matchFocusKey = activeMatchKey
    ? `m:${activeMatchKey}:${activeMatchPartId ?? ""}:${searchNavTick}`
    : null;
  const focusKey = notificationTarget ? `n:${notificationTarget.id}` : matchFocusKey;
  s.focusKey = focusKey;
  const rawFocusIdx = useMemo(
    () => findFocusIndex(entries, notificationTarget ? null : activeMatchKey, notificationTarget),
    [entries, activeMatchKey, notificationTarget],
  );
  const focusIndex = focusKey && win.released !== focusKey ? rawFocusIdx : null;
  s.focusIndex = focusIndex;
  s.vh = win.vh;
  const prepending = s.prevFirstSeq !== null && firstSeq !== null && firstSeq < s.prevFirstSeq;
  const resolveAnchorIndex = () => {
    if (!s.opened) {
      const key = savedInitRef.current?.anchorKey;
      return key ? entries.findIndex((e) => e.key === key) : -1;
    }
    if (prepending && s.pendingAnchor) {
      for (const cand of s.pendingAnchor.candidates) {
        const idx = entries.findIndex((e) => e.key === cand.key);
        if (idx >= 0) return idx;
      }
    }
    const key = s.viewAnchor?.key;
    return key ? entries.findIndex((e) => e.key === key) : -1;
  };
  const anchorIndex = resolveAnchorIndex();
  const hasValidSaved = Boolean(
    savedInitRef.current &&
    (!savedInitRef.current.anchorKey || entries.length === 0 || anchorIndex >= 0),
  );
  // 用户在离线缓存水合期间已主动上滚脱离贴底（!s.stick）时立即退出尾锚，避免切窗回拽；失效记忆直接回落尾锚。
  const anchorTail =
    !s.jumping && (s.opened ? s.stick : !hasValidSaved || (s.stick && !savedInitRef.current));
  const windowFocus =
    focusIndex ??
    ((!s.opened || (prepending && !anchorTail)) && anchorIndex >= 0 ? anchorIndex : null);
  const freeReading = s.opened && !anchorTail && !prepending && !s.jumping && windowFocus === null;
  const winChanged =
    win.top !== s.appliedWinTop || win.vh !== s.appliedWinVh || win.epoch !== s.appliedWinEpoch;
  if (loaded && !s.prevLoaded) s.offsetCache.length = -1;
  s.prevLoaded = loaded;
  const liveScrollTop = Math.round(s.lastScrollTop);
  const headKey = entries.length > 0 ? (entries[0]?.key ?? null) : null;
  const tailKey = entries.length > 0 ? (entries[entries.length - 1]?.key ?? null) : null;
  const offsetsTable = useMemo(
    () =>
      entries.length > CHAT_VIRTUAL_THRESHOLD
        ? getCachedOffsets(
            s.offsetCache,
            entries,
            s.heights,
            s.heightsVersion,
            firstSeq,
            s.lastChangedHeightKey,
          )
        : undefined,
    [firstSeq, entries.length, headKey, tailKey, s.heightsVersion, win.epoch, loaded],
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
      s.lastChangedHeightKey = null;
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
      focusIndex === null &&
      !(s.stick && !spacerChanged)
    ) {
      act.reconcileVirtualLayout(box, area, range, win.top, win.vh, narrow, spacerChanged);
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
    if (!visible) {
      s.prevVisible = false;
      return;
    }
    if (!s.prevVisible) s.resumedVisible = true;
    s.prevVisible = true;
    const box = scroll.current;
    const area = flow.current;
    const ready = loaded || entries.length > 0;
    if (!ready || !box || !area) return;
    const ch = box.clientHeight;
    if (entries.length > CHAT_VIRTUAL_THRESHOLD && ch > 0 && win.vh !== ch) {
      s.vh = ch;
      const liveTop = Math.round(box.scrollTop);
      const exactRange = computeChatWindow(
        entries,
        s.heights,
        liveTop,
        ch,
        anchorTail,
        windowFocus,
        { narrow, offsets: act.getOffsets() },
      );
      setWin((w) => (w.vh === ch && w.top === liveTop ? w : { ...w, vh: ch, top: liveTop }));
      // 首帧 win.vh === 0 时先同步视口高度使虚拟化就绪，再消费 s.opened = true。
      if (win.vh === 0 || !sameWindowIndices(exactRange, range)) return;
    }
    const resumedVisible = s.resumedVisible;
    s.resumedVisible = false;
    if (
      notificationTarget &&
      s.appliedTargetId !== notificationTarget.id &&
      (loaded || rawFocusIdx !== null)
    ) {
      if (rawFocusIdx !== null && (rawFocusIdx < range.start || rawFocusIdx > range.end)) return;
      s.lastMatchKey = matchFocusKey;
      if (matchFocusKey) setWin((w) => ({ ...w, released: matchFocusKey }));
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      if (measureEntryHeights(area, s.heights)) s.heightsVersion += 1;
      act.alignToAnchor(box, resolveAnchor(area, notificationTarget), notificationTarget.kind);
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) {
      if (focusIndex !== null && activeMatchKey) {
        s.jumping = s.stick = false;
        return;
      }
      // 仅在从隐藏视图切回时收敛中断残留的 smooth jump，防止正常切窗掐断正在进行的 jump()。
      if (s.jumping && s.stick) {
        if (resumedVisible) act.settleJump(box);
      } else if (s.stick) {
        act.followBottom(box);
      }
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
      act.restoreSavedPosition(box, area, saved);
      return;
    }
    // 离线缓存水合期间用户已主动上滚脱离底部时，绝不因后续 loaded: true 强行拽回底部。
    if (!s.stick) {
      const distance = box.scrollHeight - box.scrollTop - box.clientHeight;
      s.viewAnchor = captureViewportAnchor(box, area);
      const { showAt } = getPillThresholds(box.clientHeight);
      setPill(distance > showAt ? "jump" : "none");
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

  // 搜索定位改用 useLayoutEffect，在 paint 前一次性落位，彻底消除首帧闪烁。
  useLayoutEffect(() => {
    if (notificationTarget) return;
    if (!activeMatchKey || !matchFocusKey) {
      if (s.lastMatchKey) {
        s.reconcileStreak = 0;
        s.reconcileLastSig = null;
        setWin((w) => (w.released ? { ...w, released: null } : w));
      }
      s.lastMatchKey = null;
      return;
    }
    if (rawFocusIdx === null || s.lastMatchKey === matchFocusKey) return;
    act.scrollToSearchMatch(activeMatchKey, matchFocusKey);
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
    if (prepending) act.compensatePrepend(el, addedCount, win.vh);
    s.lastScrollH = el.scrollHeight;
  }, [firstSeq, entries.length, win.vh, prepending]);

  useEffect(() => {
    if (!loadingMore) s.pendingAnchor = null;
    if (!loaded || options.connected === false || options.loadEarlierFailed) {
      s.lastAutoFillKey = null;
      s.autoFillPages = 0;
    }
    const el = scroll.current;
    if (el && canAutoFill) act.maybeAutoFill(el);
  }, [
    canAutoFill,
    loaded,
    options.connected,
    options.loadEarlierFailed,
    firstSeq,
    entries.length,
    loadingMore,
    options.onLoadEarlier,
  ]);

  const tailSig = getTailContentSignature(entries);
  useLayoutEffect(() => {
    const prevLast = s.prevLastSeq;
    const prevSig = s.prevTailSig;
    s.prevLastSeq = lastSeq;
    s.prevTailSig = tailSig;
    if (lastSeq === 0) {
      s.stick = true;
      s.jumping = false;
      s.pendingAnchor = null;
      s.viewAnchor = null;
      s.lastScrollTop = 0;
      s.programmaticTop = null;
      s.lastAutoFillKey = null;
      s.autoFillPages = 0;
      s.reconcileStreak = 0;
      s.reconcileLastSig = null;
      s.offsetCache.length = -1;
      setPill("none");
      return;
    }
    const box = scroll.current;
    const tailGrew = prevSig !== "" && tailSig !== "" && tailSig !== prevSig && !prepending;
    if (tailGrew && prevLast > 0 && lastSeq >= prevLast && !s.stick && box) {
      const { hideAt } = getPillThresholds(box.clientHeight);
      if (distBottom(box) > hideAt) setPill("fresh");
    }
    if (box) {
      if (s.stick) {
        act.followBottom(box);
      } else if (
        s.opened &&
        !s.jumping &&
        s.touch === "idle" &&
        s.viewAnchor &&
        s.focusIndex === null
      ) {
        // 回合完成自动折叠执行过程或正文变化时，在浏览器 paint 前同步按语义子锚点回补 scrollTop，彻底消除闪跳。
        act.alignViewport(box);
      }
      act.maybeAutoFill(box);
    }
  }, [lastSeq, tailSig, prepending]);

  // 单例增量条目 ResizeObserver：短对话也提前沉淀实测高度，平滑跨过虚拟化阈值且拦截上方异变跳动。
  useEffect(() => {
    entryObserverRef.current?.sync(flow.current, entries.length > 0);
  }, [entries.length, range.start, range.end, win.vh]);

  useEffect(
    () =>
      bindChatScrollRuntime({
        state: s,
        optsRef,
        scrollRef: scroll,
        flowRef: flow,
        dockRef: dock,
        entryObserverRef,
        bottomEpsilon: BOTTOM_EPSILON,
        getPillThresholds,
        setPill,
        setWin,
        syncMetrics: act.syncMetrics,
        setProgrammaticScroll: act.setProgrammaticScroll,
        alignViewport: act.alignViewport,
        followBottom: act.followBottom,
        settleJump: act.settleJump,
        syncWindowTop: act.syncWindowTop,
        maybeAutoFill: act.maybeAutoFill,
        onPullTopLoadEarlier: act.triggerLoadEarlier,
        cancelRafs: () => cancelScrollRafs(s),
      }),
    [],
  );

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
    loadEarlier: act.triggerLoadEarlier,
    jump: act.jump,
    followOnSend: act.followOnSend,
  };
}
