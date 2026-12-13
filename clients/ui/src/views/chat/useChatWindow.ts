// 长对话虚拟滚动窗口：基于已测条目高度与二分查找，仅挂载视口及缓冲窗口内的消息，
// 保持贴底追随、向上翻页锚点、搜索跳转与通知定位全部无感工作。

import { useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import type { Entry } from "../../state/types";
import type { ScrollNotificationTarget } from "./useChatScroll";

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

/** 构造所有条目的累加高度前缀表（`offsets[i]` 为第 i 条顶部偏移，`total` 为总高度）。 */
export function buildOffsets(
  entries: readonly Entry[],
  heights: ReadonlyMap<string, number>,
): { offsets: number[]; total: number } {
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
  const heightAt = (i: number) => heights.get(entries[i]!.key) ?? ESTIMATED_ENTRY_H;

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

    // 二分查找第一条底边 >= minTop 的条目
    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (offsets[mid]! + heightAt(mid) < minTop) lo = mid + 1;
      else hi = mid;
    }
    start = lo;

    // 二分查找最后一条顶边 <= maxBottom 的条目
    lo = start;
    hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (offsets[mid]! > maxBottom) hi = mid - 1;
      else lo = mid;
    }
    end = lo;

    // 接近底部时始终锚住末尾，避免流式增长时底部出现残留占位块。
    if (scrollTop + viewHeight >= total - OVERSCAN_PX) {
      end = n - 1;
    }
  }

  const topPx = Math.round(offsets[start] ?? 0);
  const endBottom = (offsets[end] ?? 0) + heightAt(end);
  const bottomPx = end >= n - 1 ? 0 : Math.round(Math.max(0, total - endBottom));
  return { start, end, topPx, bottomPx };
}

function findNotificationIndex(
  entries: readonly Entry[],
  target: ScrollNotificationTarget | null | undefined,
): number | null {
  if (!target) return null;
  if (target.turnId) {
    const idx = entries.findIndex((e) => e.kind === "turn" && e.turnId === target.turnId);
    if (idx !== -1) return idx;
  }
  if (target.requestId) {
    const idx = entries.findIndex(
      (e) =>
        e.kind === "turn" &&
        e.parts.some(
          (p) => (p.kind === "approval" || p.kind === "question") && p.id === target.requestId,
        ),
    );
    if (idx !== -1) return idx;
  }
  return null;
}

export function useChatWindow(params: {
  sessionId: string;
  entries: readonly Entry[];
  scrollRef?: RefObject<HTMLDivElement | null>;
  flowRef?: RefObject<HTMLDivElement | null>;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget | null;
  onUnstick?: () => void;
}) {
  const { sessionId, entries, scrollRef, flowRef, activeMatchKey, notificationTarget, onUnstick } =
    params;
  const heightsRef = useRef<Map<string, number>>(new Map());
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const anchorTailRef = useRef(true);
  const lastSessionRef = useRef(sessionId);
  const [viewHeight, setViewHeight] = useState(0);
  const [scrollTop, setScrollTop] = useState(0);
  const [heightEpoch, setHeightEpoch] = useState(0);
  const [pinnedFocus, setPinnedFocus] = useState<number | null>(null);

  if (lastSessionRef.current !== sessionId) {
    lastSessionRef.current = sessionId;
    heightsRef.current = new Map();
    anchorTailRef.current = true;
  }

  // 切换会话时重置滚顶偏移与临时锚点，避免旧会话状态串入新会话。
  useLayoutEffect(() => {
    setScrollTop(0);
    setPinnedFocus(null);
  }, [sessionId]);

  // 监测滚动容器视口高度与滚动偏移（rAF 节流）。
  useLayoutEffect(() => {
    const el = scrollRef?.current;
    if (!el) return;
    const syncSize = () => {
      const ch = el.clientHeight;
      if (ch > 0) setViewHeight((prev) => (prev === ch ? prev : ch));
    };
    syncSize();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(syncSize);
    ro.observe(el);
    return () => ro.disconnect();
  }, [scrollRef, sessionId]);

  useEffect(() => {
    const el = scrollRef?.current;
    if (!el) return;
    let raf: number | null = null;
    const onScroll = () => {
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        anchorTailRef.current = false;
        setScrollTop(el.scrollTop);
      });
    };
    const releaseFocus = () => setPinnedFocus(null);
    el.addEventListener("scroll", onScroll, { passive: true });
    el.addEventListener("wheel", releaseFocus, { passive: true });
    el.addEventListener("touchstart", releaseFocus, { passive: true });
    el.addEventListener("pointerdown", releaseFocus, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      el.removeEventListener("wheel", releaseFocus);
      el.removeEventListener("touchstart", releaseFocus);
      el.removeEventListener("pointerdown", releaseFocus);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, [scrollRef, sessionId]);

  const activeMatchIndex = useMemo(() => {
    if (!activeMatchKey) return null;
    const idx = entries.findIndex((e) => e.key === activeMatchKey);
    return idx === -1 ? null : idx;
  }, [entries, activeMatchKey]);

  const notifyIndex = useMemo(
    () => findNotificationIndex(entries, notificationTarget),
    [entries, notificationTarget],
  );

  // 搜索或通知切换目标时单次锚定窗口；用户手动滚轮/触屏即刻释放，不再锁死视口。
  useLayoutEffect(() => {
    setPinnedFocus(activeMatchIndex ?? notifyIndex);
  }, [activeMatchKey, activeMatchIndex, notificationTarget?.id, notifyIndex]);

  const focusIndex = pinnedFocus;

  // 搜索命中的条目当前不在窗口内时，按估算位置快速跳转滚动条以便挂载该条目并居中呈现。
  useEffect(() => {
    if (activeMatchIndex === null || entries.length <= CHAT_VIRTUAL_THRESHOLD) return;
    const el = scrollRef?.current;
    if (!el || el.clientHeight <= 0) return;
    const existing = flowRef?.current?.querySelector(
      `[data-entry-key="${CSS.escape(entries[activeMatchIndex]!.key)}"]`,
    );
    if (existing) return;
    anchorTailRef.current = false;
    onUnstick?.();
    const { offsets } = buildOffsets(entries, heightsRef.current);
    const nextTop = Math.max(0, (offsets[activeMatchIndex] ?? 0) - el.clientHeight / 2);
    el.scrollTop = nextTop;
    setScrollTop(nextTop);
  }, [activeMatchIndex, entries, scrollRef, flowRef, onUnstick]);

  const range = useMemo(
    () =>
      computeChatWindow(
        entries,
        heightsRef.current,
        scrollTop,
        viewHeight,
        anchorTailRef.current,
        focusIndex,
      ),
    // heightEpoch 用于在已测高度发生明显变化时刷新占位高度。
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [entries, scrollTop, viewHeight, focusIndex, heightEpoch],
  );

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${range.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${range.bottomPx}px`);
  }, [range.topPx, range.bottomPx]);

  // 采集已挂载条目的真实高度；当视口上方未测条目首次挂载导致高度差时，同步补偿 scrollTop 消除跳动。
  useLayoutEffect(() => {
    if (entries.length <= CHAT_VIRTUAL_THRESHOLD || viewHeight <= 0) return;
    const flowEl = flowRef?.current;
    const scrollEl = scrollRef?.current;
    if (!flowEl || !scrollEl) return;

    const measureAll = () => {
      const map = heightsRef.current;
      let changed = false;
      let aboveDelta = 0;
      const boxTop = scrollEl.getBoundingClientRect().top;
      const nearBottom = scrollEl.scrollHeight - scrollEl.clientHeight - scrollEl.scrollTop <= 120;

      for (const child of Array.from(flowEl.children)) {
        if (!(child instanceof HTMLElement)) continue;
        const key = child.dataset.entryKey;
        if (!key) continue;
        const rect = child.getBoundingClientRect();
        const measured = Math.ceil(rect.height);
        if (measured <= 0) continue;
        const prev = map.get(key);
        if (prev === undefined || Math.abs(prev - measured) >= 2) {
          const oldH = prev ?? ESTIMATED_ENTRY_H;
          if (!nearBottom && rect.bottom < boxTop) {
            aboveDelta += measured - oldH;
          }
          if (map.size >= MAX_HEIGHT_CACHE && !map.has(key)) map.clear();
          map.set(key, measured);
          changed = true;
        }
      }
      if (aboveDelta !== 0) {
        scrollEl.scrollTop = Math.max(0, scrollEl.scrollTop + aboveDelta);
      }
      if (changed) setHeightEpoch((n) => n + 1);
    };

    measureAll();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measureAll);
    for (const child of Array.from(flowEl.children)) {
      if (child instanceof HTMLElement && child.dataset.entryKey) ro.observe(child);
    }
    return () => ro.disconnect();
  }, [entries.length, range.start, range.end, viewHeight, flowRef, scrollRef]);

  return { range, topSpacerRef, bottomSpacerRef };
}
