// 侧栏轻量固定行高虚拟列表：超过 40 行时仅挂载可视区及缓冲行，零 ResizeObserver、无内联样式属性。

import { useRef, type ReactNode, type RefObject } from "react";
import { useVirtualWindow } from "../../components/useVirtualWindow";

const VIRTUAL_THRESHOLD = 40;
const OVERSCAN_ROWS = 12;

export function SidebarVirtualList<T>(props: {
  items: readonly T[];
  rowHeight: number;
  offsets?: readonly number[];
  scrollRef: RefObject<HTMLDivElement | null>;
  renderItem: (item: T) => ReactNode;
}) {
  const { items, rowHeight, offsets, scrollRef, renderItem } = props;
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: items.length,
      rowHeight,
      offsets,
      threshold: VIRTUAL_THRESHOLD,
      overscan: OVERSCAN_ROWS,
      resolveScroller: () => scrollRef.current,
      anchorRef,
      resetKey: scrollRef,
    });

  if (!virtualized) {
    return <>{items.map((item) => renderItem(item))}</>;
  }

  return (
    <div ref={anchorRef}>
      {topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
      {end >= start ? items.slice(start, end + 1).map((item) => renderItem(item)) : null}
      {bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
    </div>
  );
}
