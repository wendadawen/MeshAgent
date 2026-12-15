// 侧栏轻量固定行高虚拟列表：超过 40 行时仅挂载可视区及缓冲行，零 ResizeObserver、无内联样式属性。

import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";

const VIRTUAL_THRESHOLD = 40;
const OVERSCAN_ROWS = 12;

export function SidebarVirtualList<T>(props: {
  items: readonly T[];
  rowHeight: number;
  scrollRef: RefObject<HTMLDivElement | null>;
  renderItem: (item: T) => ReactNode;
}) {
  const { items, rowHeight, scrollRef, renderItem } = props;
  const virtualized = items.length > VIRTUAL_THRESHOLD;
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const [win, setWin] = useState({
    start: 0,
    end: Math.min(items.length - 1, VIRTUAL_THRESHOLD - 1),
  });

  useEffect(() => {
    if (!virtualized) return;
    const scroller = scrollRef.current;
    if (!scroller) return;
    let raf: number | null = null;
    const update = () => {
      const vh = scroller.clientHeight;
      if (vh <= 0) {
        setWin((prev) => {
          const end = Math.min(items.length - 1, VIRTUAL_THRESHOLD - 1);
          return prev.start === 0 && prev.end === end ? prev : { start: 0, end };
        });
        return;
      }
      // 按视口坐标差计算滚动相对偏移，规避外层带定位容器时 offsetTop 基准错位。
      const relTop = anchorRef.current
        ? Math.max(
            0,
            scroller.getBoundingClientRect().top - anchorRef.current.getBoundingClientRect().top,
          )
        : Math.max(0, scroller.scrollTop);
      const first = Math.floor(relTop / rowHeight);
      const count = Math.ceil(vh / rowHeight);
      const start = Math.max(0, first - OVERSCAN_ROWS);
      const end = Math.min(items.length - 1, first + count + OVERSCAN_ROWS);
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
    scroller.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onScroll, { passive: true });
    return () => {
      scroller.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, [virtualized, items.length, rowHeight, scrollRef]);

  const safeStart = virtualized ? Math.min(win.start, Math.max(0, items.length - 1)) : 0;
  const safeEnd = virtualized
    ? Math.min(Math.max(safeStart, win.end), items.length - 1)
    : items.length - 1;
  const topPx = virtualized ? safeStart * rowHeight : 0;
  const bottomPx = virtualized ? Math.max(0, (items.length - 1 - safeEnd) * rowHeight) : 0;

  useLayoutEffect(() => {
    if (!virtualized) return;
    if (topSpacerRef.current) topSpacerRef.current.style.height = `${topPx}px`;
    if (bottomSpacerRef.current) bottomSpacerRef.current.style.height = `${bottomPx}px`;
  }, [virtualized, topPx, bottomPx]);

  if (!virtualized) {
    return <>{items.map((item) => renderItem(item))}</>;
  }

  const visible = items.slice(safeStart, safeEnd + 1);
  return (
    <div ref={anchorRef}>
      {topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
      {visible.map((item) => renderItem(item))}
      {bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
    </div>
  );
}
