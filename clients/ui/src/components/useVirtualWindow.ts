// 固定/变高行虚拟窗口 Hook：按视口坐标差或 scrollTop 计算可见行范围（支持前缀和高度表），并同步上下占位高度。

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
  const virtualized = count > threshold;
  const useOffsets = Boolean(offsets && offsets.length === count + 1);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const resolveRef = useRef(resolveScroller);
  resolveRef.current = resolveScroller;
  const [win, setWin] = useState({
    start: 0,
    end: Math.min(count - 1, threshold - 1),
  });

  useEffect(() => {
    if (!virtualized) return;
    const scroller = resolveRef.current();
    if (!scroller) return;
    let raf: number | null = null;
    const update = () => {
      const vh = scroller.clientHeight;
      if (vh <= 0) {
        setWin((prev) => {
          const end = Math.min(count - 1, threshold - 1);
          return prev.start === 0 && prev.end === end ? prev : { start: 0, end };
        });
        return;
      }
      const anchor = anchorRef?.current;
      const relTop =
        anchor && scroller !== anchor
          ? Math.max(0, scroller.getBoundingClientRect().top - anchor.getBoundingClientRect().top)
          : Math.max(0, scroller.scrollTop);
      let start: number;
      let end: number;
      if (useOffsets && offsets) {
        const first = findIndexByOffset(offsets, count, relTop);
        const last = findIndexByOffset(offsets, count, relTop + vh);
        start = Math.max(0, first - overscan);
        end = Math.min(count - 1, last + overscan);
      } else {
        const first = Math.floor(relTop / rowHeight);
        const visible = Math.ceil(vh / rowHeight);
        start = Math.max(0, first - overscan);
        end = Math.min(count - 1, first + visible + overscan);
      }
      setWin((prev) => (prev.start === start && prev.end === end ? prev : { start, end }));
    };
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
      offScrollerResize();
      offAnchorResize();
      scroller.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, [
    virtualized,
    count,
    rowHeight,
    offsets,
    useOffsets,
    threshold,
    overscan,
    anchorRef,
    resetKey,
  ]);

  const start = virtualized ? Math.min(win.start, Math.max(0, count - 1)) : 0;
  const end = virtualized ? Math.min(Math.max(start, win.end), count - 1) : count - 1;
  const topPx = virtualized
    ? useOffsets && offsets
      ? (offsets[start] ?? 0)
      : start * rowHeight
    : 0;
  const bottomPx = virtualized
    ? useOffsets && offsets
      ? Math.max(0, (offsets[count] ?? 0) - (offsets[end + 1] ?? 0))
      : Math.max(0, (count - 1 - end) * rowHeight)
    : 0;

  useLayoutEffect(() => {
    if (!virtualized) return;
    const apply = (el: HTMLDivElement | null, px: number) => {
      if (!el) return;
      if (spacerCssVar) el.style.setProperty(spacerCssVar, `${px}px`);
      else el.style.height = `${px}px`;
    };
    apply(topSpacerRef.current, topPx);
    apply(bottomSpacerRef.current, bottomPx);
  }, [virtualized, topPx, bottomPx, spacerCssVar]);

  return { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef };
}
