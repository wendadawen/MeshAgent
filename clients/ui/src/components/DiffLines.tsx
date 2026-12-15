// 纯展示统一 Diff 视图：超过 200 行自动启用固定行高虚拟滚动，保持 256 KB（5000+ 行）秒开与流畅滚动。

import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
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
  const virtualized = lines.length > VIRTUAL_THRESHOLD;
  const rowHeight = variant === "pane" ? PANE_ROW_H : CARD_ROW_H;
  const preRef = useRef<HTMLPreElement | null>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const [win, setWin] = useState({
    start: 0,
    end: Math.min(lines.length - 1, VIRTUAL_THRESHOLD - 1),
  });

  useEffect(() => {
    if (!virtualized) return;
    const pre = preRef.current;
    if (!pre) return;
    const scroller = findScrollContainer(pre, variant === "pane");
    let raf: number | null = null;
    const update = () => {
      const vh = scroller.clientHeight;
      if (vh <= 0) {
        setWin((prev) => {
          const end = Math.min(lines.length - 1, VIRTUAL_THRESHOLD - 1);
          return prev.start === 0 && prev.end === end ? prev : { start: 0, end };
        });
        return;
      }
      // 统一按视口坐标差计算滚动相对偏移，彻底摆脱嵌套 offsetParent 导致的错位空白。
      const relTop =
        scroller === pre
          ? Math.max(0, scroller.scrollTop)
          : Math.max(0, scroller.getBoundingClientRect().top - pre.getBoundingClientRect().top);
      const first = Math.floor(relTop / rowHeight);
      const count = Math.ceil(vh / rowHeight);
      const start = Math.max(0, first - OVERSCAN_LINES);
      const end = Math.min(lines.length - 1, first + count + OVERSCAN_LINES);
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
  }, [virtualized, diff, lines.length, rowHeight, variant]);

  const safeStart = virtualized ? Math.min(win.start, Math.max(0, lines.length - 1)) : 0;
  const safeEnd = virtualized
    ? Math.min(Math.max(safeStart, win.end), lines.length - 1)
    : lines.length - 1;
  const topPx = virtualized ? safeStart * rowHeight : 0;
  const bottomPx = virtualized ? Math.max(0, (lines.length - 1 - safeEnd) * rowHeight) : 0;

  useLayoutEffect(() => {
    if (!virtualized) return;
    if (topSpacerRef.current) topSpacerRef.current.style.height = `${topPx}px`;
    if (bottomSpacerRef.current) bottomSpacerRef.current.style.height = `${bottomPx}px`;
  }, [virtualized, topPx, bottomPx]);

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
  for (let i = safeStart; i <= safeEnd; i += 1) {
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
