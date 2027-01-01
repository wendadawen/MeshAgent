// 固定/变高行虚拟窗口 Hook：按视口坐标差或 scrollTop 计算可见行范围（支持前缀和高度表），完全屏外返回空窗口，offsets 变更不拆建 ResizeObserver。

import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { observeElementResize } from "./asyncHooks";

interface UseVirtualWindowOptions {
  count: number;
  rowHeight: number;
  /** 可选前缀和高度表（长度 `count + 1`），用于含文件头等多档行高场景消除累积误差。 */
  offsets?: readonly number[];
  threshold: number;
  overscan: number;
  /** 返回实际滚动容器；未就绪时返回 null。 */
  resolveScroller: () => HTMLElement | null;
  /** 内容位于更大滚动容器内时传入内容锚点，按视口坐标差计算偏移以规避 offsetParent 错位。 */
  anchorRef?: RefObject<HTMLElement | null>;
  /** 占位高度写入方式：省略时写 style.height，传入 CSS 变量名时写 style.setProperty。 */
  spacerCssVar?: string;
  /** 额外重测依赖（如滚动容器 ref 变更或 diff 内容替换）。 */
  resetKey?: unknown;
}

/** 二分查找覆盖像素位置 `targetPx` 的项索引（满足 `offsets[i] <= targetPx < offsets[i + 1]`）。 */
function findIndexByOffset(offsets: readonly number[], count: number, targetPx: number): number {
  let lo = 0;
  let hi = count - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >>> 1;
    if ((offsets[mid] ?? 0) <= targetPx) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

export function useVirtualWindow({
  count,
  rowHeight,
  offsets,
  threshold,
  overscan,
  resolveScroller,
  anchorRef,
  spacerCssVar,
  resetKey,
}: UseVirtualWindowOptions) {
  const safeCount = Number.isFinite(count) && count > 0 ? Math.floor(count) : 0;
  const safeThreshold = Number.isFinite(threshold) && threshold >= 0 ? Math.floor(threshold) : 0;
  const safeOverscan = Number.isFinite(overscan) && overscan >= 0 ? Math.floor(overscan) : 0;
  const useOffsets = Boolean(offsets && offsets.length === safeCount + 1);
  const validRowHeight = Number.isFinite(rowHeight) && rowHeight > 0;
  const virtualized = safeCount > safeThreshold && (useOffsets || validRowHeight);
  const defaultEnd = Math.min(safeCount - 1, Math.max(0, safeThreshold - 1));
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const resolveRef = useRef(resolveScroller);
  resolveRef.current = resolveScroller;
  const offsetsRef = useRef<readonly number[] | undefined>(offsets);
  offsetsRef.current = offsets;
  const updateRef = useRef<(() => void) | null>(null);
  const [win, setWin] = useState<{ start: number; end: number; offscreen: boolean }>({
    start: 0,
    end: defaultEnd,
    offscreen: false,
  });

  useEffect(() => {
    if (!virtualized) {
      updateRef.current = null;
      setWin((prev) =>
        !prev.offscreen && prev.start === 0 && prev.end === defaultEnd
          ? prev
          : { start: 0, end: defaultEnd, offscreen: false },
      );
      return;
    }
    const scroller = resolveRef.current();
    if (!scroller) {
      updateRef.current = null;
      setWin((prev) =>
        prev.offscreen || prev.end < 0 ? { start: 0, end: defaultEnd, offscreen: false } : prev,
      );
      return;
    }
    let raf: number | null = null;
    const update = () => {
      const vh = scroller.clientHeight;
      if (!Number.isFinite(vh) || vh <= 0) {
        setWin((prev) =>
          !prev.offscreen && prev.start === 0 && prev.end === defaultEnd
            ? prev
            : { start: 0, end: defaultEnd, offscreen: false },
        );
        return;
      }
      const curOffsets = offsetsRef.current;
      const curUseOffsets = Boolean(curOffsets && curOffsets.length === safeCount + 1);
      const totalHeight =
        curUseOffsets && curOffsets
          ? Math.max(0, curOffsets[safeCount] ?? 0)
          : safeCount * rowHeight;
      const anchor = anchorRef?.current;
      let relTop: number;
      if (anchor && scroller !== anchor) {
        const scrollerRect = scroller.getBoundingClientRect();
        const anchorRect = anchor.getBoundingClientRect();
        // 仅在真实布局测量（rect 有效）且整块完全脱离视口含缓冲区时返回空窗口，保留占位总高零渲染子行。
        if (scrollerRect.height > 0 && anchorRect.height > 0) {
          const visTop = scrollerRect.top - anchorRect.top;
          const visBottom = visTop + vh;
          const overscanPx = safeOverscan * (validRowHeight ? rowHeight : 36);
          if (visBottom < -overscanPx || visTop > totalHeight + overscanPx) {
            setWin((prev) =>
              prev.offscreen && prev.start === 0 && prev.end === -1
                ? prev
                : { start: 0, end: -1, offscreen: true },
            );
            return;
          }
        }
        const raw = scrollerRect.top - anchorRect.top;
        relTop = Number.isFinite(raw) ? Math.max(0, raw) : 0;
      } else {
        const raw = scroller.scrollTop;
        relTop = Number.isFinite(raw) ? Math.max(0, raw) : 0;
      }
      let start: number;
      let end: number;
      if (curUseOffsets && curOffsets) {
        const clampedRelTop = Math.min(relTop, Math.max(0, totalHeight - vh));
        const first = findIndexByOffset(curOffsets, safeCount, clampedRelTop);
        const last = findIndexByOffset(curOffsets, safeCount, clampedRelTop + vh);
        start = Math.max(0, first - safeOverscan);
        end = Math.min(safeCount - 1, last + safeOverscan);
      } else {
        const clampedRelTop = Math.min(relTop, Math.max(0, totalHeight - vh));
        const first = Math.min(safeCount - 1, Math.max(0, Math.floor(clampedRelTop / rowHeight)));
        const visible = Math.ceil(vh / rowHeight);
        start = Math.max(0, first - safeOverscan);
        end = Math.min(safeCount - 1, first + visible + safeOverscan);
      }
      setWin((prev) =>
        !prev.offscreen && prev.start === start && prev.end === end
          ? prev
          : { start, end, offscreen: false },
      );
    };
    updateRef.current = update;
    const onScroll = () => {
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        update();
      });
    };
    update();
    const offScrollerResize = observeElementResize(scroller, onScroll);
    const anchor = anchorRef?.current;
    const offAnchorResize =
      anchor && anchor !== scroller ? observeElementResize(anchor, onScroll) : () => undefined;
    scroller.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onScroll, { passive: true });
    return () => {
      if (updateRef.current === update) updateRef.current = null;
      offScrollerResize();
      offAnchorResize();
      scroller.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, [
    virtualized,
    safeCount,
    rowHeight,
    validRowHeight,
    safeOverscan,
    defaultEnd,
    anchorRef,
    resetKey,
  ]);

  // offsets 引用变化时仅原地重算窗口，不拆建 ResizeObserver 与滚动监听。
  useEffect(() => {
    if (virtualized) updateRef.current?.();
  }, [virtualized, offsets]);

  const totalHeight =
    useOffsets && offsets ? Math.max(0, offsets[safeCount] ?? 0) : safeCount * rowHeight;
  const isEmptyWindow = virtualized && win.offscreen;
  const start = isEmptyWindow
    ? 0
    : virtualized
      ? Math.min(Math.max(0, win.end < 0 ? 0 : win.start), Math.max(0, safeCount - 1))
      : 0;
  const end = isEmptyWindow
    ? -1
    : virtualized
      ? Math.min(Math.max(start, win.end < 0 ? defaultEnd : win.end), safeCount - 1)
      : safeCount - 1;
  const topPx = isEmptyWindow
    ? totalHeight
    : virtualized
      ? useOffsets && offsets
        ? Math.max(0, offsets[start] ?? 0)
        : start * rowHeight
      : 0;
  const bottomPx = isEmptyWindow
    ? 0
    : virtualized
      ? useOffsets && offsets
        ? Math.max(0, totalHeight - (offsets[end + 1] ?? 0))
        : Math.max(0, (safeCount - 1 - end) * rowHeight)
      : 0;

  useLayoutEffect(() => {
    const apply = (el: HTMLDivElement | null, px: number) => {
      if (!el) return;
      const safePx = Number.isFinite(px) && px > 0 ? px : 0;
      if (spacerCssVar) el.style.setProperty(spacerCssVar, `${safePx}px`);
      else el.style.height = `${safePx}px`;
    };
    apply(topSpacerRef.current, virtualized ? topPx : 0);
    apply(bottomSpacerRef.current, virtualized ? bottomPx : 0);
  }, [virtualized, topPx, bottomPx, spacerCssVar]);

  return { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef };
}
