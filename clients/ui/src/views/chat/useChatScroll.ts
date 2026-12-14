// 统一对话滚动与长对话虚拟窗口控制器：
// 共享同一套 DOM 观察器与手势监听，协调贴底追随、视口缩放、向前翻页锚点补偿、
// 长对话虚拟窗口以及搜索/通知精准定位。

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { NotifyKind } from "../../bridge/interface";
import type { Entry } from "../../state/types";

const NEAR_BOTTOM = 90;
const BOTTOM_EPSILON = 20;
const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;
const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;
export const CHAT_VIRTUAL_THRESHOLD = 40;
const ESTIMATED_ENTRY_H = 160;
const OVERSCAN_PX = 1400;
const INITIAL_TAIL_COUNT = 28;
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

const escAttr = (v: string) =>
  typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(v)
    : v.replace(/\\/g, "\\\\").replace(/"/g, '\\"');

const distBottom = (el: HTMLDivElement) => el.scrollHeight - el.scrollTop - el.clientHeight;

const entryNodes = (flowEl: HTMLDivElement) =>
  Array.from(flowEl.children).filter(
    (c): c is HTMLElement => c instanceof HTMLElement && Boolean(c.dataset.entryKey),
  );

/** 构造所有条目的累加高度前缀表（`offsets[i]` 为第 i 条顶部偏移，`total` 为总高度）。 */
export function buildOffsets(entries: readonly Entry[], heights: ReadonlyMap<string, number>) {
  const offsets = new Array<number>(entries.length);
  let y = 0;
  for (let i = 0; i < entries.length; i += 1) {
    offsets[i] = y;
    y += heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;
  }
  return { offsets, total: y };
}

/** 根据当前滚动位置和估算/实测高度表计算可见窗口及上下占位高度。 */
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
  if (n <= CHAT_VIRTUAL_THRESHOLD || viewHeight <= 0) {
    return { start: 0, end: n - 1, topPx: 0, bottomPx: 0 };
  }
  const { offsets, total } = buildOffsets(entries, heights);
  const hAt = (i: number) => heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;
  let start: number;
  let end: number;
  if (focusIndex !== null && focusIndex >= 0 && focusIndex < n) {
    start = Math.max(0, focusIndex - 10);
    end = Math.min(n - 1, focusIndex + 16);
  } else if (anchorTail) {
    start = Math.max(0, n - INITIAL_TAIL_COUNT);
    end = n - 1;
  } else {
    const minTop = Math.max(0, scrollTop - OVERSCAN_PX);
    const maxBottom = scrollTop + viewHeight + OVERSCAN_PX;
    start = 0;
    while (start < n - 1 && offsets[start]! + hAt(start) < minTop) start += 1;
    end = scrollTop + viewHeight >= total - OVERSCAN_PX ? n - 1 : start;
    while (end < n - 1 && offsets[end + 1]! <= maxBottom) end += 1;
  }
  const topPx = Math.round(offsets[start] ?? 0);
  const bottomPx =
    end >= n - 1 ? 0 : Math.round(Math.max(0, total - ((offsets[end] ?? 0) + hAt(end))));
  return { start, end, topPx, bottomPx };
}

function resolveAnchor(area: HTMLDivElement, target: ScrollNotificationTarget | null) {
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

function findFocusIndex(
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

function captureAnchorFor(el: HTMLDivElement, flowEl: HTMLDivElement | null) {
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

type PrependAnchor = ReturnType<typeof captureAnchorFor>;

function computePrependDelta(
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

function measureFlowHeights(
  flowEl: HTMLDivElement,
  scrollEl: HTMLDivElement,
  heights: Map<string, number>,
): boolean {
  let changed = false;
  let aboveDelta = 0;
  const boxTop = scrollEl.getBoundingClientRect().top;
  const nearBottom = distBottom(scrollEl) <= 120;
  for (const child of entryNodes(flowEl)) {
    const key = child.dataset.entryKey!;
    const rect = child.getBoundingClientRect();
    const measured = Math.ceil(rect.height);
    if (measured <= 0) continue;
    const prev = heights.get(key);
    if (prev === undefined || Math.abs(prev - measured) >= 2) {
      if (!nearBottom && rect.bottom < boxTop) aboveDelta += measured - (prev ?? ESTIMATED_ENTRY_H);
      if (heights.size >= MAX_HEIGHT_CACHE && !heights.has(key)) heights.clear();
      heights.set(key, measured);
      changed = true;
    }
  }
  if (aboveDelta !== 0) scrollEl.scrollTop = Math.max(0, scrollEl.scrollTop + aboveDelta);
  return changed;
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
    anchorTail: true,
    jumping: false,
    jumpTarget: 0,
    touch: "idle" as "idle" | "hold" | "deferred" | "scrolled",
    lastClientH: 0,
    lastScrollH: 0,
    lastScrollTop: 0,
    followRaf: null as number | null,
    windowRaf: null as number | null,
    suppressTopLoad: false,
    pendingAnchor: null as PrependAnchor | null,
    prevFirstSeq: firstSeq,
    prevLastSeq: lastSeq,
    opened: false,
    appliedTargetId: null as number | null,
    heights: new Map<string, number>(),
    focusKey: null as string | null,
  });

  const [pill, setPill] = useState<"none" | "jump" | "fresh">("none");
  const [win, setWin] = useState({ vh: 0, top: 0, epoch: 0, released: null as string | null });

  // 搜索或通知目标在首帧即纳入虚拟窗口，避免 DOM 尚未挂载导致定位扑空；用户交互立即释放。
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
  const { heights, anchorTail } = ctrl.current;
  const range = useMemo(
    () => computeChatWindow(entries, heights, win.top, win.vh, anchorTail, focusIndex),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, win.top, win.vh, win.epoch, focusIndex],
  );

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${range.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${range.bottomPx}px`);
  }, [range.topPx, range.bottomPx]);

  const syncMetrics = (box: HTMLDivElement) => {
    const s = ctrl.current;
    s.lastClientH = box.clientHeight;
    s.lastScrollH = box.scrollHeight;
    s.lastScrollTop = box.scrollTop;
  };
  const suppressTopBriefly = () => {
    ctrl.current.suppressTopLoad = true;
    window.requestAnimationFrame(() => (ctrl.current.suppressTopLoad = false));
  };
  const pinBottom = (box: HTMLDivElement) => {
    ctrl.current.jumping = false;
    box.scrollTop = Math.max(0, box.scrollHeight - box.clientHeight);
    syncMetrics(box);
  };
  const pinOrDefer = (box: HTMLDivElement) => {
    const s = ctrl.current;
    if (s.touch === "idle") pinBottom(box);
    else if (s.touch === "hold") s.touch = "deferred";
  };
  const alignToAnchor = (box: HTMLDivElement, target: HTMLElement | null) => {
    const s = ctrl.current;
    s.jumping = false;
    if (!target) {
      pinBottom(box);
      s.stick = true;
      setPill("none");
      return;
    }
    const delta = target.getBoundingClientRect().top - box.getBoundingClientRect().top;
    box.scrollTop = Math.max(0, box.scrollTop + delta);
    const distance = distBottom(box);
    // 仅当整段答复完全落在底端才恢复贴底，避免略超一屏时开头被拉出视口。
    s.stick = distance <= BOTTOM_EPSILON;
    if (!s.stick) s.anchorTail = false;
    syncMetrics(box);
    setPill(distance > SHOW_JUMP ? "jump" : "none");
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) suppressTopBriefly();
  };
  const triggerLoadEarlier = () => {
    const cur = optsRef.current;
    if (!scroll.current || !cur.hasMore || cur.loadingMore || cur.connected === false) return;
    ctrl.current.pendingAnchor = captureAnchorFor(scroll.current, flow.current);
    cur.onLoadEarlier();
  };

  // 初次进入可见会话或收到通知定位目标时对齐锚点（通知目标仅消费一次）。
  useLayoutEffect(() => {
    const s = ctrl.current;
    if (!visible) {
      s.opened = false;
      return;
    }
    const box = scroll.current;
    const area = flow.current;
    if (!loaded || !box || !area) return;
    if (notificationTarget && s.appliedTargetId !== notificationTarget.id) {
      s.opened = true;
      s.appliedTargetId = notificationTarget.id;
      alignToAnchor(box, resolveAnchor(area, notificationTarget));
      optsRef.current.onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (s.opened) return;
    s.opened = true;
    alignToAnchor(box, resolveAnchor(area, null));
  }, [loaded, visible, notificationTarget]);

  // 搜索命中目标切换时：先同步估算滚顶（虚拟化长对话），再平滑居中目标条目。
  useEffect(() => {
    if (!activeMatchKey || !flow.current) return;
    const s = ctrl.current;
    s.jumping = s.stick = s.anchorTail = false;
    const box = scroll.current;
    if (box && rawFocusIdx !== null && entries.length > CHAT_VIRTUAL_THRESHOLD) {
      const top = Math.max(
        0,
        (buildOffsets(entries, s.heights).offsets[rawFocusIdx] ?? 0) - box.clientHeight / 2,
      );
      box.scrollTop = s.lastScrollTop = top;
      setWin((w) => (w.top === top ? w : { ...w, top }));
    }
    flow.current
      .querySelector<HTMLElement>(`[data-entry-key="${escAttr(activeMatchKey)}"]`)
      ?.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }, [activeMatchKey, rawFocusIdx, entries]);

  // 向前翻页插入更早历史时，按真实 DOM 锚点位移同步补偿 scrollTop。
  useLayoutEffect(() => {
    const s = ctrl.current;
    const el = scroll.current;
    const prev = s.prevFirstSeq;
    s.prevFirstSeq = firstSeq;
    if (!el) return;
    if (firstSeq !== null && prev !== null && firstSeq < prev) {
      const delta = computePrependDelta(el, flow.current, s.pendingAnchor, s.lastScrollH);
      s.pendingAnchor = null;
      if (delta > 0) {
        suppressTopBriefly();
        el.scrollTop += delta;
        s.lastScrollTop = el.scrollTop;
      }
    }
    s.lastScrollH = el.scrollHeight;
  }, [firstSeq]);

  // 加载态结束时清理过期锚点；在线且未失败、内容不足一屏且仍有更早历史时自动补拉一页。
  useEffect(() => {
    if (!loadingMore) ctrl.current.pendingAnchor = null;
    const el = scroll.current;
    if (!el || !canAutoFill || el.clientHeight <= 0) return;
    if (el.scrollHeight <= el.clientHeight + AUTO_FILL_MARGIN) triggerLoadEarlier();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [canAutoFill, firstSeq, loadingMore, options.onLoadEarlier]);

  // 尾部事件增长：贴底则紧跟，浏览历史则仅点亮「新消息」胶囊。
  useLayoutEffect(() => {
    const s = ctrl.current;
    const prev = s.prevLastSeq;
    s.prevLastSeq = lastSeq;
    if (lastSeq === 0) {
      s.stick = s.anchorTail = true;
      s.jumping = false;
      s.pendingAnchor = null;
      s.lastScrollTop = 0;
      setPill("none");
      return;
    }
    if (prev <= 0 || lastSeq <= prev) return;
    if (!s.stick) setPill("fresh");
    else if (scroll.current && s.opened) pinOrDefer(scroll.current);
  }, [lastSeq]);

  // 唯一 DOM 观察器与被动交互监听：合并视口/内容尺寸监测、跳底打断、触摸保护、焦点释放与已读触发。
  useEffect(() => {
    const s = ctrl.current;
    const el = scroll.current;
    const syncViewH = (ch: number) => ch > 0 && setWin((w) => (w.vh === ch ? w : { ...w, vh: ch }));
    if (el) {
      syncMetrics(el);
      syncViewH(el.clientHeight);
    }
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(() => {
        const box = scroll.current;
        if (!box) return;
        s.lastClientH = box.clientHeight;
        syncViewH(box.clientHeight);
        if (s.stick) pinOrDefer(box);
        else s.lastScrollH = box.scrollHeight;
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
    const onWheel = (e: WheelEvent) => {
      optsRef.current.onUserInteract?.();
      releaseFocus();
      if (scroll.current && e.deltaY < 0 && scroll.current.scrollTop > 0)
        s.jumping = s.stick = false;
      else abortJump();
    };
    const onTouchStart = () => {
      optsRef.current.onUserInteract?.();
      releaseFocus();
      s.touch = "hold";
      abortJump();
    };
    const onTouchEnd = () => {
      if (s.touch === "idle") return;
      const shouldPin = s.touch === "deferred" && s.stick;
      s.touch = "idle";
      if (shouldPin && scroll.current) pinBottom(scroll.current);
    };
    on("wheel", onWheel, true);
    on("touchstart", onTouchStart, true);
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
      s.followRaf = s.windowRaf = null;
    };
  }, []);

  // 虚拟化启用时采集已挂载条目真实高度，并补偿视口上方条目高度差避免跳动。
  useLayoutEffect(() => {
    if (entries.length <= CHAT_VIRTUAL_THRESHOLD || win.vh <= 0) return;
    const flowEl = flow.current;
    const scrollEl = scroll.current;
    if (!flowEl || !scrollEl) return;
    const measureAll = () => {
      const changed = measureFlowHeights(flowEl, scrollEl, ctrl.current.heights);
      ctrl.current.lastScrollTop = scrollEl.scrollTop;
      if (changed) setWin((w) => ({ ...w, epoch: w.epoch + 1 }));
    };
    measureAll();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measureAll);
    for (const child of entryNodes(flowEl)) ro.observe(child);
    return () => ro.disconnect();
  }, [entries.length, range.start, range.end, win.vh]);

  const onScroll = () => {
    const s = ctrl.current;
    const el = scroll.current;
    if (!el) return;
    const { lastScrollTop: prevTop, lastClientH: prevClientH, lastScrollH: prevScrollH } = s;
    const dist = distBottom(el);
    if (el.clientHeight !== prevClientH) {
      s.lastClientH = el.clientHeight;
      const minB = Math.max(0, prevScrollH - el.clientHeight) - BOTTOM_EPSILON;
      const clamped =
        el.clientHeight > prevClientH &&
        (dist <= BOTTOM_EPSILON || (prevScrollH > 0 && el.scrollTop >= minB));
      if (
        prevClientH > 0 &&
        s.stick &&
        s.touch === "idle" &&
        (el.scrollTop >= prevTop || clamped)
      ) {
        pinBottom(el);
        return;
      }
    }
    s.lastScrollTop = el.scrollTop;
    s.lastScrollH = el.scrollHeight;
    if (optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && s.windowRaf === null) {
      s.windowRaf = window.requestAnimationFrame(() => {
        s.windowRaf = null;
        s.anchorTail = false;
        setWin((w) => (w.top === el.scrollTop ? w : { ...w, top: el.scrollTop }));
      });
    }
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
    if (movingUp && dist > BOTTOM_EPSILON) {
      if (s.touch !== "idle") s.touch = "scrolled";
      s.stick = false;
    } else if (s.touch !== "idle" && s.stick) return;
    else s.stick = dist < NEAR_BOTTOM;
    if (s.stick) setPill("none");
    else if (dist > SHOW_JUMP) setPill((p) => (p === "none" ? "jump" : p));
    if (!s.suppressTopLoad && movingUp && !s.stick && el.scrollTop <= TOP_LOAD_THRESHOLD) {
      triggerLoadEarlier();
    }
  };

  const followIfSticky = useCallback(() => {
    const s = ctrl.current;
    if (!scroll.current || !s.stick) return;
    if (s.touch === "idle") pinBottom(scroll.current);
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    s.followRaf = window.requestAnimationFrame(() => {
      s.followRaf = null;
      if (scroll.current && s.stick && s.touch === "idle") pinBottom(scroll.current);
    });
  }, []);

  const jump = () => {
    const s = ctrl.current;
    const el = scroll.current;
    Object.assign(s, { stick: true, anchorTail: true, jumping: true });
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
