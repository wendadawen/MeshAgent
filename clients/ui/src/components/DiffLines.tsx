// 纯展示统一 Diff 视图：超过 200 行自动启用固定行高虚拟滚动，保持 256 KB（5000+ 行）秒开与流畅滚动。

import { memo, useMemo, useRef } from "react";
import { useVirtualWindow } from "./useVirtualWindow";
import styles from "./DiffLines.module.css";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
const PANE_ROW_H = 19;
const CARD_ROW_H = 17;

function lineClass(line: string): string | undefined {
  if (line.startsWith("+") && !line.startsWith("+++")) return `${styles.line} ${styles.add}`;
  if (line.startsWith("-") && !line.startsWith("---")) return `${styles.line} ${styles.del}`;
  if (line.startsWith("@@")) return `${styles.line} ${styles.hunk}`;
  return styles.line;
}

function findScrollContainer(el: HTMLElement, selfScroll: boolean): HTMLElement {
  if (selfScroll) return el;
  let cur = el.parentElement;
  while (cur) {
    const oy = window.getComputedStyle(cur).overflowY;
    if (oy === "auto" || oy === "scroll") return cur;
    cur = cur.parentElement;
  }
  return el;
}

export const DiffLines = memo(function DiffLines(props: {
  diff: string;
  variant?: "card" | "pane";
}) {
  const { diff, variant = "card" } = props;
  const lines = useMemo(() => (diff ? diff.split("\n") : []), [diff]);
  const rowHeight = variant === "pane" ? PANE_ROW_H : CARD_ROW_H;
  const preRef = useRef<HTMLPreElement | null>(null);
  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: lines.length,
      rowHeight,
      threshold: VIRTUAL_THRESHOLD,
      overscan: OVERSCAN_LINES,
      resolveScroller: () =>
        preRef.current ? findScrollContainer(preRef.current, variant === "pane") : null,
      anchorRef: preRef,
      resetKey: diff,
    });

  const cls = variant === "pane" ? `${styles.pre} ${styles.pane}` : styles.pre;
  if (!virtualized) {
    return (
      <pre ref={preRef} className={cls}>
        {lines.map((line, i) => (
          <div key={i} className={lineClass(line)}>
            {line || " "}
          </div>
        ))}
      </pre>
    );
  }

  const rows = [];
  for (let i = start; i <= end; i += 1) {
    const line = lines[i] ?? "";
    rows.push(
      <div key={i} className={lineClass(line)}>
        {line || " "}
      </div>,
    );
  }
  return (
    <pre ref={preRef} className={cls}>
      {topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
      {rows}
      {bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
    </pre>
  );
});
