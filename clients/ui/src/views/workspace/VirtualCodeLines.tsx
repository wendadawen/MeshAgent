// 大文件源码虚拟滚动渲染器：支持粘性行号、滚动位置记忆、词级搜索高亮与按需语法高亮。

import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { useSyntaxLanguage } from "../../components/syntax";
import { computeLineIndents, detectIndentStep } from "../../components/syntaxEnhance";
import { getFileScroll, saveFileScroll } from "../../state/codeReader";
import { usePrefs } from "../../state/prefs";
import {
  highlightDocumentLines,
  highlightLine,
  MAX_HIGHLIGHT_CHARS,
  MAX_LINE_HIGHLIGHT_LEN,
  renderLineWithSearchMarks,
  renderSyntaxNodes,
} from "./filePreviewHelpers";
import syntaxStyles from "../../components/syntax.module.css";
import readerStyles from "./CodeReader.module.css";
import styles from "./FilesTab.module.css";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
/** 离已读末尾还有这么多行时就续读，正常滚动不会停在底部等。 */
const PREFETCH_LINES = 300;
const DEFAULT_ROW_HEIGHT = 19;
const MAX_HIGHLIGHT_CACHE = 1500;
/** 浏览器单容器 CSS 最大安全高度（px）；超过后启用比例压缩映射，保证百万行级文件仍可滚到末行。 */
export const MAX_VIRTUAL_SCROLL_PX = 10_000_000;

interface VirtualWindow {
  start: number;
  end: number;
  topPx: number;
  bottomPx: number;
}

/** 将目标行号映射为虚拟滚动容器的粗略 `scrollTop`（兼容超高文件的比例压缩映射）。 */
export function computeRoughLineScrollTop(
  total: number,
  line: number,
  rowHeight: number,
  viewHeight: number,
): number {
  if (
    !Number.isFinite(total) ||
    !Number.isFinite(line) ||
    !Number.isFinite(rowHeight) ||
    !Number.isFinite(viewHeight)
  ) {
    return 0;
  }
  const safeTotal = Math.floor(total);
  if (safeTotal <= 0 || rowHeight <= 0 || viewHeight <= 0) return 0;
  const virtualHeight = safeTotal * rowHeight;
  if (virtualHeight <= MAX_VIRTUAL_SCROLL_PX) {
    return Math.max(0, (line - 1) * rowHeight - viewHeight / 2);
  }
  const visibleCount = Math.ceil(viewHeight / rowHeight);
  const maxFirstVisible = Math.max(1, safeTotal - visibleCount);
  const targetFirst = Math.max(
    0,
    Math.min(maxFirstVisible, line - 1 - Math.floor(visibleCount / 2)),
  );
  const maxScrollTop = Math.max(0, MAX_VIRTUAL_SCROLL_PX - viewHeight);
  return Math.round((targetFirst / maxFirstVisible) * maxScrollTop);
}

/** 将 DOM 像素偏移 `domDelta` 换算为容器 `scrollTop` 增量（超高压缩模式下按压缩比等比例缩放，避免放大跳出视口）。 */
export function computeAdjustedLineScrollTop(
  total: number,
  currentScrollTop: number,
  domDelta: number,
  rowHeight: number,
  viewHeight: number,
): number {
  const safeTop = Number.isFinite(currentScrollTop) ? Math.max(0, currentScrollTop) : 0;
  if (
    !Number.isFinite(total) ||
    !Number.isFinite(rowHeight) ||
    !Number.isFinite(viewHeight) ||
    !Number.isFinite(domDelta)
  ) {
    return safeTop;
  }
  const safeTotal = Math.floor(total);
  if (safeTotal <= 0 || rowHeight <= 0 || viewHeight <= 0) {
    return safeTop;
  }
  const virtualHeight = safeTotal * rowHeight;
  if (virtualHeight <= MAX_VIRTUAL_SCROLL_PX) {
    return Math.max(0, safeTop + domDelta);
  }
  const maxVirtualScroll = Math.max(1, virtualHeight - viewHeight);
  const maxCompressedScroll = Math.max(0, MAX_VIRTUAL_SCROLL_PX - viewHeight);
  const scale = maxCompressedScroll / maxVirtualScroll;
  return Math.max(0, Math.min(maxCompressedScroll, safeTop + domDelta * scale));
}

/** 根据滚动偏移与视口高度计算可见行区间及上下占位高度；拦截 NaN/越界偏移并在超高时启用比例压缩。 */
export function computeLineWindow(
  total: number,
  scrollTop: number,
  viewHeight: number,
  rowHeight: number,
): VirtualWindow {
  if (!Number.isFinite(total) || total <= 0) return { start: 0, end: -1, topPx: 0, bottomPx: 0 };
  const safeTotal = Math.floor(total);
  if (safeTotal <= VIRTUAL_THRESHOLD) {
    return { start: 0, end: safeTotal - 1, topPx: 0, bottomPx: 0 };
  }
  const safeRowHeight = Number.isFinite(rowHeight) && rowHeight > 0 ? rowHeight : 0;
  const safeViewHeight = Number.isFinite(viewHeight) && viewHeight > 0 ? viewHeight : 0;
  if (safeViewHeight <= 0 || safeRowHeight <= 0) {
    const end = Math.min(safeTotal - 1, VIRTUAL_THRESHOLD - 1);
    const estRow = safeRowHeight > 0 ? safeRowHeight : DEFAULT_ROW_HEIGHT;
    return {
      start: 0,
      end,
      topPx: 0,
      bottomPx: Math.min(
        MAX_VIRTUAL_SCROLL_PX,
        Math.round(Math.max(0, safeTotal - 1 - end) * estRow),
      ),
    };
  }
  const safeScrollTop = Number.isFinite(scrollTop) ? Math.max(0, scrollTop) : 0;
  const visibleCount = Math.ceil(safeViewHeight / safeRowHeight);
  const maxFirstVisible = Math.max(0, safeTotal - visibleCount);
  const virtualHeight = safeTotal * safeRowHeight;
  if (virtualHeight <= MAX_VIRTUAL_SCROLL_PX) {
    const firstVisible = Math.min(maxFirstVisible, Math.floor(safeScrollTop / safeRowHeight));
    const start = Math.max(0, Math.min(safeTotal - 1, firstVisible - OVERSCAN_LINES));
    const end = Math.min(safeTotal - 1, firstVisible + visibleCount + OVERSCAN_LINES);
    const topPx = Math.round(start * safeRowHeight);
    const bottomPx = Math.round(Math.max(0, safeTotal - 1 - end) * safeRowHeight);
    return { start, end, topPx, bottomPx };
  }
  const maxScrollTop = Math.max(0, MAX_VIRTUAL_SCROLL_PX - safeViewHeight);
  const ratio = maxScrollTop > 0 ? Math.min(1, safeScrollTop / maxScrollTop) : 0;
  const firstVisible = Math.min(maxFirstVisible, Math.round(ratio * maxFirstVisible));
  const start = Math.max(0, Math.min(safeTotal - 1, firstVisible - OVERSCAN_LINES));
  const end = Math.min(safeTotal - 1, firstVisible + visibleCount + OVERSCAN_LINES);
  const renderedHeight = (end - start + 1) * safeRowHeight;
  const maxTopPx = Math.max(0, MAX_VIRTUAL_SCROLL_PX - renderedHeight);
  const topPx = Math.max(
    0,
    Math.min(maxTopPx, Math.round(safeScrollTop - (firstVisible - start) * safeRowHeight)),
  );
  const bottomPx = Math.max(0, maxTopPx - topPx);
  return { start, end, topPx, bottomPx };
}

function flushScrollTrack(track: {
  scopeKey: string;
  filePath: string;
  lastTop: number;
  dirty: boolean;
}) {
  if (!track.dirty || !track.scopeKey || !track.filePath) return;
  track.dirty = false;
  saveFileScroll(track.scopeKey, track.filePath, track.lastTop);
}

export const VirtualCodeLines = memo(function VirtualCodeLines(props: {
  scopeKey?: string;
  filePath: string;
  lines: readonly string[];
  sourceLength: number;
  lang: string | null;
  targetLine?: number;
  endLine: number;
  jumpTick?: number;
  searchQuery?: string;
  matchedLineSet: ReadonlySet<number>;
  activeSearchLine: number | null;
  searchJumpKey: number | string;
  /** 后面还有内容时提供；快滚到底、目标行或上次位置还没读到时调用。 */
  onNeedMore?: () => void;
  footer?: ReactNode;
}) {
  const {
    scopeKey,
    filePath,
    lines,
    sourceLength,
    lang,
    targetLine,
    endLine,
    jumpTick,
    searchQuery = "",
    matchedLineSet,
    activeSearchLine,
    searchJumpKey,
    onNeedMore,
    footer,
  } = props;
  const fontScalePref = usePrefs((s) => s.fontScale);
  const hasSearchQuery = searchQuery.trim().length > 0;

  const wrapRef = useRef<HTMLDivElement | null>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const hitLineRef = useRef<HTMLDivElement | null>(null);
  const searchHitRef = useRef<HTMLDivElement | null>(null);
  const jumped = useRef({ target: "", search: "" });
  const jumpAttemptsRef = useRef({ mark: "", count: 0, roughFallbackUsed: false });
  const scrollTrackRef = useRef({ scopeKey: "", filePath: "", lastTop: 0, dirty: false });
  const pendingRestoreRef = useRef<{ key: string; top: number; applied?: number } | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewHeight, setViewHeight] = useState(0);
  const [rowHeight, setRowHeight] = useState(DEFAULT_ROW_HEIGHT);

  const syntaxReady = useSyntaxLanguage(lang);

  // 文件切换、源码变更或冷门语言懒加载就绪时刷新按需高亮缓存，避免旧行号命中旧文本。
  const highlightCache = useMemo(() => new Map<number, ReactNode>(), [lines, lang, syntaxReady]);
  const allowHighlight = Boolean(lang) && syntaxReady && sourceLength <= MAX_HIGHLIGHT_CHARS * 4;
  const docTokens = useMemo(
    () => (allowHighlight ? highlightDocumentLines(lines, lang, sourceLength) : null),
    [allowHighlight, lines, lang, sourceLength],
  );
  const indentStep = useMemo(() => detectIndentStep(lines, lang), [lines, lang]);
  const lineIndents = useMemo(() => computeLineIndents(lines, indentStep), [lines, indentStep]);

  // 切换文件或作用域时先刷入旧文件滚动位置，再按需恢复新文件上次阅读位置（存在显式行号跳转时让位给定位）。
  useLayoutEffect(() => {
    flushScrollTrack(scrollTrackRef.current);
    const hasJumpTarget = Boolean(
      (activeSearchLine && activeSearchLine >= 1) || (targetLine && targetLine >= 1),
    );
    const saved = !hasJumpTarget && scopeKey ? getFileScroll(scopeKey, filePath) : 0;
    const initialTop = saved > 0 ? saved : 0;
    pendingRestoreRef.current =
      initialTop > 0 && scopeKey ? { key: `${scopeKey}\0${filePath}`, top: initialTop } : null;
    scrollTrackRef.current = {
      scopeKey: scopeKey ?? "",
      filePath,
      lastTop: initialTop,
      dirty: false,
    };
    setScrollTop(initialTop);
    if (wrapRef.current) wrapRef.current.scrollTop = initialTop;
  }, [filePath, scopeKey]);

  // 卸载时强制刷入尚未被 rAF 提交的最后滚动位置。
  useEffect(() => () => flushScrollTrack(scrollTrackRef.current), []);

  // 监测滚动容器可视高度与真实行高（从隐藏态恢复或字号切换时同步重测行高）。
  useLayoutEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    const syncMetrics = () => {
      const ch = el.clientHeight;
      setViewHeight((prev) => (prev === ch ? prev : ch));
      if (ch <= 0) return;
      const firstLine = el.querySelector<HTMLElement>("[data-code-line]");
      if (!firstLine) return;
      const h = firstLine.getBoundingClientRect().height;
      if (h >= 12 && h <= 64) {
        setRowHeight((prev) => (Math.abs(prev - h) < 0.05 ? prev : h));
      }
    };
    syncMetrics();
    const raf = window.requestAnimationFrame(syncMetrics);
    const stopResize = observeElementResize(el, syncMetrics);
    return () => {
      window.cancelAnimationFrame(raf);
      stopResize();
    };
  }, [filePath, lines.length, fontScalePref]);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    let raf: number | null = null;
    let saveTimer: number | null = null;
    const onScroll = () => {
      const curTop = el.scrollTop;
      const pending = pendingRestoreRef.current;
      // 内容还没续读到上次位置，这次滚动是恢复过程自己触发的。
      if (pending && pending.applied === curTop) return setScrollTop(curTop);
      scrollTrackRef.current.lastTop = curTop;
      scrollTrackRef.current.dirty = Boolean(scrollTrackRef.current.scopeKey);
      pendingRestoreRef.current = null;
      if (saveTimer !== null) window.clearTimeout(saveTimer);
      saveTimer = window.setTimeout(() => {
        saveTimer = null;
        flushScrollTrack(scrollTrackRef.current);
      }, 150);
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        const latestTop = el.scrollTop;
        setScrollTop(latestTop);
        scrollTrackRef.current.lastTop = latestTop;
      });
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
      if (saveTimer !== null) window.clearTimeout(saveTimer);
      flushScrollTrack(scrollTrackRef.current);
    };
  }, []);

  const win = useMemo<VirtualWindow>(
    () => computeLineWindow(lines.length, scrollTop, viewHeight, rowHeight),
    [lines.length, scrollTop, viewHeight, rowHeight],
  );

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${win.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${win.bottomPx}px`);
    const pending = pendingRestoreRef.current;
    const curKey = `${scopeKey ?? ""}\0${filePath}`;
    if (pending && pending.key === curKey && wrapRef.current && !targetLine && !activeSearchLine) {
      wrapRef.current.scrollTop = pending.top;
      pending.applied = wrapRef.current.scrollTop;
      if (!onNeedMore || pending.top - pending.applied < 1) pendingRestoreRef.current = null;
    }
  }, [win.topPx, win.bottomPx, scopeKey, filePath, targetLine, activeSearchLine, onNeedMore]);

  useEffect(() => {
    if (!onNeedMore || viewHeight <= 0) return;
    const beyond = Boolean(targetLine && targetLine > lines.length);
    if (beyond || pendingRestoreRef.current || win.end + PREFETCH_LINES >= lines.length) {
      onNeedMore();
    }
  }, [onNeedMore, viewHeight, targetLine, lines.length, win.end]);

  // 跳转校准：先粗定位让目标行挂入虚拟窗口，挂载后按压缩比校准并重检视口，防极端压缩下振荡或提前锁死。
  useLayoutEffect(() => {
    const done = jumped.current;
    if (!activeSearchLine) done.search = "";
    if (!targetLine) done.target = "";
    const line = activeSearchLine ?? targetLine;
    const el = wrapRef.current;
    if (!el || !line || line < 1 || line > lines.length) return;
    const kind = activeSearchLine ? "search" : "target";
    const mark = `${filePath}\0${line}\0${activeSearchLine ? searchJumpKey : (jumpTick ?? "")}`;
    if (done[kind] === mark) return;
    const hit = activeSearchLine ? searchHitRef.current : hitLineRef.current;
    const ch = el.clientHeight;
    if (ch <= 0) return;
    if (lines.length > VIRTUAL_THRESHOLD) {
      const attempt = jumpAttemptsRef.current;
      if (attempt.mark !== mark) {
        jumpAttemptsRef.current = { mark, count: 1, roughFallbackUsed: false };
      } else if ((attempt.count += 1) > 8) {
        done[kind] = mark;
        return;
      }
      const firstLine = el.querySelector<HTMLElement>("[data-code-line]");
      const measuredH = firstLine?.getBoundingClientRect().height ?? 0;
      const effectiveRowH = measuredH >= 12 && measuredH <= 64 ? measuredH : rowHeight;
      if (measuredH >= 12 && measuredH <= 64 && Math.abs(measuredH - rowHeight) >= 0.05) {
        setRowHeight(measuredH);
      }
      if (!hit) {
        el.scrollTop = computeRoughLineScrollTop(lines.length, line, effectiveRowH, ch);
        setScrollTop(el.scrollTop);
        return;
      }
      const hitRect = hit.getBoundingClientRect();
      const elRect = el.getBoundingClientRect();
      if (hitRect.height > 0 && elRect.height > hitRect.height * 2) {
        const delta = hitRect.top - elRect.top - (elRect.height - hitRect.height) / 2;
        const prevTop = el.scrollTop;
        el.scrollTop = computeAdjustedLineScrollTop(
          lines.length,
          prevTop,
          delta,
          effectiveRowH,
          ch,
        );
        setScrollTop(el.scrollTop);
        const afterHit = hit.getBoundingClientRect();
        const inViewportAfter =
          afterHit.height > 0
            ? afterHit.bottom > elRect.top && afterHit.top < elRect.bottom
            : hitRect.bottom > elRect.top && hitRect.top < elRect.bottom;
        if (!inViewportAfter) {
          if (Math.abs(el.scrollTop - prevTop) >= 1) return;
          if (!jumpAttemptsRef.current.roughFallbackUsed) {
            jumpAttemptsRef.current.roughFallbackUsed = true;
            const roughTop = computeRoughLineScrollTop(lines.length, line, effectiveRowH, ch);
            if (Math.abs(roughTop - prevTop) >= 1) {
              el.scrollTop = roughTop;
              setScrollTop(el.scrollTop);
              return;
            }
          }
        }
      } else {
        const prevTop = el.scrollTop;
        el.scrollTop = computeRoughLineScrollTop(lines.length, line, effectiveRowH, ch);
        setScrollTop(el.scrollTop);
        if (Math.abs(el.scrollTop - prevTop) >= 1) return;
      }
      done[kind] = mark;
      return;
    }

    if (!hit) return;
    const hitRect = hit.getBoundingClientRect();
    const elRect = el.getBoundingClientRect();
    if (hitRect.height > 0 && elRect.height > hitRect.height * 2) {
      const delta = hitRect.top - elRect.top - (elRect.height - hitRect.height) / 2;
      el.scrollTop = Math.max(0, el.scrollTop + delta);
    } else {
      hit.scrollIntoView?.({ block: "center" });
    }
    done[kind] = mark;
  }, [
    targetLine,
    activeSearchLine,
    searchJumpKey,
    jumpTick,
    filePath,
    lines.length,
    rowHeight,
    viewHeight,
    win.start,
    win.end,
  ]);

  const renderLine = (idx: number, isSearchMatch: boolean, isSearchActive: boolean): ReactNode => {
    const line = lines[idx] ?? "";
    if (hasSearchQuery && isSearchMatch && line.length > 0) {
      return renderLineWithSearchMarks(
        line,
        lang,
        docTokens?.[idx],
        allowHighlight,
        searchQuery,
        isSearchActive ? readerStyles.searchMarkActive : readerStyles.searchMark,
        isSearchActive ? "active" : "match",
        `s${idx}`,
      );
    }
    if (!allowHighlight || !lang || line.length === 0 || line.length > MAX_LINE_HIGHLIGHT_LEN) {
      return line || " ";
    }
    const cached = highlightCache.get(idx);
    if (cached !== undefined) {
      highlightCache.delete(idx);
      highlightCache.set(idx, cached);
      return cached;
    }
    const docLine = docTokens?.[idx];
    const rendered =
      docLine !== undefined
        ? docLine.length > 0
          ? renderSyntaxNodes(docLine, `d${idx}`)
          : " "
        : highlightLine(line, lang);
    if (highlightCache.size >= MAX_HIGHLIGHT_CACHE) {
      const oldest = highlightCache.keys().next().value;
      if (oldest !== undefined) highlightCache.delete(oldest);
    }
    highlightCache.set(idx, rendered);
    return rendered;
  };

  const rows: ReactNode[] = [];
  for (let i = win.start; i <= win.end; i += 1) {
    const no = i + 1;
    const isSearchActive = activeSearchLine === no;
    const isSearchMatch = matchedLineSet.has(no);
    const isTargetHit = Boolean(targetLine && targetLine >= 1 && no >= targetLine && no <= endLine);
    // 搜索当前命中行始终以暖琥珀轨最高优先展示，彻底与蓝色跳转区间分色，避免命中淹没在蓝底中。
    const lineCls = [
      styles.codeLine,
      isSearchActive
        ? styles.codeLineSearchActive
        : isTargetHit
          ? styles.codeLineHit
          : isSearchMatch
            ? styles.codeLineMatch
            : "",
    ]
      .filter(Boolean)
      .join(" ");
    const lineNoCls = [
      styles.lineNo,
      readerStyles.lineNoSticky,
      isSearchActive
        ? readerStyles.lineNoSearchActive
        : isSearchMatch
          ? readerStyles.lineNoMatch
          : isTargetHit
            ? readerStyles.lineNoHit
            : "",
    ]
      .filter(Boolean)
      .join(" ");
    const lineRef =
      no === targetLine && isSearchActive
        ? (el: HTMLDivElement | null) => {
            hitLineRef.current = el;
            searchHitRef.current = el;
          }
        : no === targetLine
          ? hitLineRef
          : isSearchActive
            ? searchHitRef
            : undefined;
    rows.push(
      <div
        key={no}
        data-code-line={no}
        data-search-active={isSearchActive ? "true" : undefined}
        ref={lineRef}
        className={lineCls}
      >
        <span className={lineNoCls}>{no}</span>
        <span className={styles.lineText} data-indent={lineIndents[i] ? lineIndents[i] : undefined}>
          {renderLine(i, isSearchMatch, isSearchActive)}
        </span>
      </div>,
    );
  }

  const wrapCls = `${styles.codeWrap} ${syntaxStyles.syntax}`;

  return (
    <div className={wrapCls} data-indent-step={indentStep} ref={wrapRef}>
      {win.topPx > 0 ? <div ref={topSpacerRef} className={styles.virtualSpacer} /> : null}
      {rows}
      {win.bottomPx > 0 ? <div ref={bottomSpacerRef} className={styles.virtualSpacer} /> : null}
      {footer}
    </div>
  );
});
