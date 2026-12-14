// 大文件源码虚拟滚动渲染器：仅挂载视口及缓冲行，并对可见行按需语法高亮，保持万行大文件零卡顿。

import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { highlightLine, MAX_HIGHLIGHT_CHARS, MAX_LINE_HIGHLIGHT_LEN } from "./filePreviewHelpers";
import styles from "./FilesTab.module.css";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
const DEFAULT_ROW_HEIGHT = 19;
const DEFAULT_VIEW_HEIGHT = 600;
const MAX_HIGHLIGHT_CACHE = 1500;

function initialViewHeight(): number {
  return typeof window !== "undefined" && window.innerHeight > 0
    ? window.innerHeight
    : DEFAULT_VIEW_HEIGHT;
}

interface VirtualWindow {
  start: number;
  end: number;
  topPx: number;
  bottomPx: number;
}

/** 根据滚动偏移与视口高度计算可见行区间及上下占位高度；大文件在未测得视口高度时绝不退化为全量渲染。 */
export function computeLineWindow(
  total: number,
  scrollTop: number,
  viewHeight: number,
  rowHeight: number,
): VirtualWindow {
  if (total <= 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  if (total <= VIRTUAL_THRESHOLD) {
    return { start: 0, end: total - 1, topPx: 0, bottomPx: 0 };
  }
  if (viewHeight <= 0 || rowHeight <= 0) {
    const end = Math.min(total - 1, VIRTUAL_THRESHOLD - 1);
    const estRow = rowHeight > 0 ? rowHeight : DEFAULT_ROW_HEIGHT;
    return {
      start: 0,
      end,
      topPx: 0,
      bottomPx: Math.round(Math.max(0, total - 1 - end) * estRow),
    };
  }
  const firstVisible = Math.floor(Math.max(0, scrollTop) / rowHeight);
  const visibleCount = Math.ceil(viewHeight / rowHeight);
  const start = Math.max(0, firstVisible - OVERSCAN_LINES);
  const end = Math.min(total - 1, firstVisible + visibleCount + OVERSCAN_LINES);
  const topPx = Math.round(start * rowHeight);
  const bottomPx = Math.round(Math.max(0, total - 1 - end) * rowHeight);
  return { start, end, topPx, bottomPx };
}

export const VirtualCodeLines = memo(function VirtualCodeLines(props: {
  filePath: string;
  lines: readonly string[];
  sourceLength: number;
  lang: string | null;
  targetLine?: number;
  endLine: number;
  matchedLineSet: ReadonlySet<number>;
  activeSearchLine: number | null;
  searchJumpKey: number;
}) {
  const {
    filePath,
    lines,
    sourceLength,
    lang,
    targetLine,
    endLine,
    matchedLineSet,
    activeSearchLine,
    searchJumpKey,
  } = props;
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const hitLineRef = useRef<HTMLDivElement | null>(null);
  const searchHitRef = useRef<HTMLDivElement | null>(null);
  const jumpedTargetRef = useRef("");
  const jumpedSearchRef = useRef("");
  const [scrollTop, setScrollTop] = useState(0);
  const [viewHeight, setViewHeight] = useState(initialViewHeight);
  const [rowHeight, setRowHeight] = useState(DEFAULT_ROW_HEIGHT);

  // 文件切换或源码变更时清空按需高亮缓存，避免旧行号命中旧文本。
  const highlightCache = useMemo(() => new Map<number, ReactNode>(), [lines, lang]);
  const allowHighlight = Boolean(lang) && sourceLength <= MAX_HIGHLIGHT_CHARS * 4;

  // 切换文件时归零滚动位置，避免沿用上一个大文件的滚顶偏移。
  useLayoutEffect(() => {
    setScrollTop(0);
    if (wrapRef.current) wrapRef.current.scrollTop = 0;
  }, [filePath]);

  // 监测滚动容器可视高度与滚动位置（rAF 节流，避免高频触发 React 重渲染）。
  useLayoutEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    const measure = () => {
      const ch = el.clientHeight;
      if (ch > 0) setViewHeight((prev) => (prev === ch ? prev : ch));
      const firstLine = el.querySelector<HTMLElement>("[data-code-line]");
      if (firstLine) {
        const h = firstLine.getBoundingClientRect().height;
        if (h >= 12 && h <= 64) {
          setRowHeight((prev) => (Math.abs(prev - h) < 0.5 ? prev : h));
        }
      }
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [filePath, lines.length]);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    let raf: number | null = null;
    const onScroll = () => {
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        setScrollTop(el.scrollTop);
      });
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, []);

  const win = useMemo(
    () => computeLineWindow(lines.length, scrollTop, viewHeight, rowHeight),
    [lines.length, scrollTop, viewHeight, rowHeight],
  );

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${win.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${win.bottomPx}px`);
  }, [win.topPx, win.bottomPx]);

  // 定位到指定跳转行或搜索命中行：虚拟窗口内优先精准滚动，窗口外按行高直接跳到目标行居中。
  useEffect(() => {
    if (!targetLine || targetLine < 1 || targetLine > lines.length) return;
    const mark = `${filePath}\0${targetLine}`;
    if (jumpedTargetRef.current === mark) return;
    const el = wrapRef.current;
    if (el && lines.length > VIRTUAL_THRESHOLD) {
      if (el.clientHeight <= 0) return;
      const nextTop = Math.max(0, (targetLine - 1) * rowHeight - el.clientHeight / 2);
      el.scrollTop = nextTop;
      setScrollTop(nextTop);
      jumpedTargetRef.current = mark;
      return;
    }
    hitLineRef.current?.scrollIntoView?.({ block: "center" });
    jumpedTargetRef.current = mark;
  }, [targetLine, filePath, lines.length, rowHeight]);

  useEffect(() => {
    if (!activeSearchLine || activeSearchLine < 1 || activeSearchLine > lines.length) return;
    const mark = `${filePath}\0${activeSearchLine}\0${searchJumpKey}`;
    if (jumpedSearchRef.current === mark) return;
    const el = wrapRef.current;
    if (el && lines.length > VIRTUAL_THRESHOLD) {
      if (el.clientHeight <= 0) return;
      const nextTop = Math.max(0, (activeSearchLine - 1) * rowHeight - el.clientHeight / 2);
      el.scrollTop = nextTop;
      setScrollTop(nextTop);
      jumpedSearchRef.current = mark;
      return;
    }
    searchHitRef.current?.scrollIntoView?.({ block: "center" });
    jumpedSearchRef.current = mark;
  }, [activeSearchLine, searchJumpKey, filePath, lines.length, rowHeight]);

  const renderLine = (idx: number): ReactNode => {
    const line = lines[idx] ?? "";
    if (!allowHighlight || !lang || line.length === 0 || line.length > MAX_LINE_HIGHLIGHT_LEN) {
      return line || " ";
    }
    const cached = highlightCache.get(idx);
    if (cached !== undefined) return cached;
    const rendered = highlightLine(line, lang);
    if (highlightCache.size >= MAX_HIGHLIGHT_CACHE) highlightCache.clear();
    highlightCache.set(idx, rendered);
    return rendered;
  };

  const rows: ReactNode[] = [];
  for (let i = win.start; i <= win.end; i += 1) {
    const no = i + 1;
    const isSearchActive = activeSearchLine === no;
    const isSearchMatch = matchedLineSet.has(no);
    const isTargetHit = Boolean(targetLine && no >= targetLine && no <= endLine);
    const lineCls =
      isSearchActive || isTargetHit
        ? `${styles.codeLine} ${styles.codeLineHit}`
        : isSearchMatch
          ? `${styles.codeLine} ${styles.codeLineMatch}`
          : styles.codeLine;
    rows.push(
      <div
        key={no}
        data-code-line={no}
        ref={(el) => {
          if (no === targetLine) hitLineRef.current = el;
          if (isSearchActive) searchHitRef.current = el;
        }}
        className={lineCls}
      >
        <span className={styles.lineNo}>{no}</span>
        <span className={styles.lineText}>{renderLine(i)}</span>
      </div>,
    );
  }

  return (
    <div className={styles.codeWrap} ref={wrapRef}>
      {win.topPx > 0 ? <div ref={topSpacerRef} className={styles.virtualSpacer} /> : null}
      {rows}
      {win.bottomPx > 0 ? <div ref={bottomSpacerRef} className={styles.virtualSpacer} /> : null}
    </div>
  );
});
