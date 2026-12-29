// 大文件源码虚拟滚动渲染器：支持粘性行号、自动换行、滚动位置记忆、标识符全仓搜引用与按需语法高亮。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { observeElementResize } from "../../components/asyncHooks";
import { computeLineIndents, detectIndentStep } from "../../components/syntaxEnhance";
import { extractIdentifierFromSelection } from "../../lib/codeOutline";
import { getFileScroll, saveFileScroll } from "../../state/codeReader";
import { usePrefs } from "../../state/prefs";
import { openWorkspaceSearch } from "../../state/ui";
import {
  highlightDocumentLines,
  highlightLine,
  MAX_HIGHLIGHT_CHARS,
  MAX_LINE_HIGHLIGHT_LEN,
  renderSyntaxNodes,
} from "./filePreviewHelpers";
import syntaxStyles from "../../components/syntax.module.css";
import readerStyles from "./CodeReader.module.css";
import styles from "./FilesTab.module.css";

const VIRTUAL_THRESHOLD = 200;
const WRAP_BATCH_SIZE = 600;
const OVERSCAN_LINES = 40;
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
  sessionId?: string;
  scopeKey?: string;
  wordWrap?: boolean;
  onSearchSymbol?: (symbol: string) => void;
  filePath: string;
  lines: readonly string[];
  sourceLength: number;
  lang: string | null;
  targetLine?: number;
  endLine: number;
  jumpTick?: number;
  matchedLineSet: ReadonlySet<number>;
  activeSearchLine: number | null;
  searchJumpKey: number | string;
}) {
  const {
    sessionId,
    scopeKey,
    wordWrap = false,
    onSearchSymbol,
    filePath,
    lines,
    sourceLength,
    lang,
    targetLine,
    endLine,
    jumpTick,
    matchedLineSet,
    activeSearchLine,
    searchJumpKey,
  } = props;
  const fontScalePref = usePrefs((s) => s.fontScale);
  const canSearchSymbol = Boolean(sessionId || onSearchSymbol);
  const [selectedSymbol, setSelectedSymbol] = useState<string | null>(null);
  const [wrapLimit, setWrapLimit] = useState(WRAP_BATCH_SIZE);

  useEffect(() => {
    setSelectedSymbol(null);
  }, [sessionId, filePath, lines, canSearchSymbol]);

  const syncSelectedSymbol = useCallback(() => {
    if (!canSearchSymbol) {
      setSelectedSymbol(null);
      return;
    }
    const raw = window.getSelection?.()?.toString() ?? "";
    setSelectedSymbol(extractIdentifierFromSelection(raw));
  }, [canSearchSymbol]);

  const wrapRef = useRef<HTMLDivElement | null>(null);
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const hitLineRef = useRef<HTMLDivElement | null>(null);
  const searchHitRef = useRef<HTMLDivElement | null>(null);
  const jumped = useRef({ target: "", search: "" });
  const jumpAttemptsRef = useRef({ mark: "", count: 0, roughFallbackUsed: false });
  const scrollTrackRef = useRef({ scopeKey: "", filePath: "", lastTop: 0, dirty: false });
  const pendingRestoreRef = useRef<{ key: string; top: number } | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewHeight, setViewHeight] = useState(0);
  const [rowHeight, setRowHeight] = useState(DEFAULT_ROW_HEIGHT);

  // 文件切换或源码变更时清空按需高亮缓存，避免旧行号命中旧文本。
  const highlightCache = useMemo(() => new Map<number, ReactNode>(), [lines, lang]);
  const allowHighlight = Boolean(lang) && sourceLength <= MAX_HIGHLIGHT_CHARS * 4;
  const docTokens = useMemo(
    () => (allowHighlight ? highlightDocumentLines(lines, lang, sourceLength) : null),
    [allowHighlight, lines, lang, sourceLength],
  );
  const indentStep = useMemo(() => detectIndentStep(lines, lang), [lines, lang]);
  const lineIndents = useMemo(() => computeLineIndents(lines, indentStep), [lines, indentStep]);

  // 切换文件或作用域时先刷入旧文件滚动位置，再按需恢复新文件上次阅读位置（存在显式行号跳转时让位给定位）。
  useLayoutEffect(() => {
    flushScrollTrack(scrollTrackRef.current);
    setWrapLimit(WRAP_BATCH_SIZE);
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

  // 监测滚动容器可视高度与真实行高（从隐藏态恢复或字号/换行切换时同步重测行高）。
  useLayoutEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    const syncMetrics = () => {
      const ch = el.clientHeight;
      setViewHeight((prev) => (prev === ch ? prev : ch));
      if (ch <= 0 || wordWrap) return;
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
  }, [filePath, lines.length, fontScalePref, wordWrap]);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    let raf: number | null = null;
    const onScroll = () => {
      const curTop = el.scrollTop;
      scrollTrackRef.current.lastTop = curTop;
      scrollTrackRef.current.dirty = Boolean(scrollTrackRef.current.scopeKey);
      pendingRestoreRef.current = null;
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        const latestTop = el.scrollTop;
        setScrollTop(latestTop);
        scrollTrackRef.current.lastTop = latestTop;
        flushScrollTrack(scrollTrackRef.current);
      });
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
      flushScrollTrack(scrollTrackRef.current);
    };
  }, []);

  const focusLine = activeSearchLine ?? targetLine;
  const effectiveWrapLimit = useMemo(() => {
    if (!wordWrap || lines.length <= WRAP_BATCH_SIZE) return lines.length;
    const needed =
      focusLine && focusLine >= 1 ? Math.ceil(focusLine / WRAP_BATCH_SIZE) * WRAP_BATCH_SIZE : 0;
    return Math.min(lines.length, Math.max(wrapLimit, needed));
  }, [wordWrap, lines.length, wrapLimit, focusLine]);

  const win = useMemo<VirtualWindow>(() => {
    if (wordWrap) {
      return { start: 0, end: effectiveWrapLimit - 1, topPx: 0, bottomPx: 0 };
    }
    return computeLineWindow(lines.length, scrollTop, viewHeight, rowHeight);
  }, [wordWrap, effectiveWrapLimit, lines.length, scrollTop, viewHeight, rowHeight]);

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${win.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${win.bottomPx}px`);
    const pending = pendingRestoreRef.current;
    const curKey = `${scopeKey ?? ""}\0${filePath}`;
    if (pending && pending.key === curKey && wrapRef.current && !targetLine && !activeSearchLine) {
      wrapRef.current.scrollTop = pending.top;
      pendingRestoreRef.current = null;
    }
  }, [win.topPx, win.bottomPx, scopeKey, filePath, targetLine, activeSearchLine]);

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
    if (!wordWrap && lines.length > VIRTUAL_THRESHOLD) {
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
    wordWrap,
    rowHeight,
    viewHeight,
    win.start,
    win.end,
  ]);

  const renderLine = (idx: number): ReactNode => {
    const line = lines[idx] ?? "";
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
    const isHit = isSearchActive || isTargetHit;
    const lineCls = [
      styles.codeLine,
      wordWrap ? readerStyles.codeLineWrap : "",
      isHit ? styles.codeLineHit : isSearchMatch ? styles.codeLineMatch : "",
    ]
      .filter(Boolean)
      .join(" ");
    const lineNoCls = [
      styles.lineNo,
      wordWrap ? readerStyles.lineNoStatic : readerStyles.lineNoSticky,
      isHit ? readerStyles.lineNoHit : isSearchMatch ? readerStyles.lineNoMatch : "",
    ]
      .filter(Boolean)
      .join(" ");
    const lineTextCls = wordWrap
      ? `${styles.lineText} ${readerStyles.lineTextWrap}`
      : styles.lineText;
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
      <div key={no} data-code-line={no} ref={lineRef} className={lineCls}>
        <span className={lineNoCls}>{no}</span>
        <span className={lineTextCls} data-indent={lineIndents[i] ? lineIndents[i] : undefined}>
          {renderLine(i)}
        </span>
      </div>,
    );
  }

  const remainingWrapLines = wordWrap ? Math.max(0, lines.length - effectiveWrapLimit) : 0;
  const wrapCls = [styles.codeWrap, syntaxStyles.syntax, wordWrap ? readerStyles.codeWrapOn : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <>
      {selectedSymbol && canSearchSymbol ? (
        <div className={readerStyles.symbolBar} role="region" aria-label="标识符引用搜索">
          <button
            type="button"
            className={readerStyles.symbolSearchBtn}
            aria-label={`查找「${selectedSymbol}」的全仓引用`}
            onClick={() => {
              const sym = selectedSymbol;
              setSelectedSymbol(null);
              if (onSearchSymbol) onSearchSymbol(sym);
              else if (sessionId) openWorkspaceSearch(sessionId, sym);
            }}
          >
            <Icon name="search" size={12} />
            <span className={readerStyles.symbolSearchLabel}>全仓引用</span>
            <code className={readerStyles.symbolName}>{selectedSymbol}</code>
          </button>
          <IconButton
            size="sm"
            title="关闭"
            aria-label="关闭"
            onClick={() => setSelectedSymbol(null)}
          >
            <Icon name="x" size={12} />
          </IconButton>
        </div>
      ) : null}
      <div
        className={wrapCls}
        data-indent-step={indentStep}
        data-word-wrap={wordWrap ? "true" : undefined}
        ref={wrapRef}
        onDoubleClick={syncSelectedSymbol}
        onMouseUp={syncSelectedSymbol}
      >
        {win.topPx > 0 ? <div ref={topSpacerRef} className={styles.virtualSpacer} /> : null}
        {rows}
        {win.bottomPx > 0 ? <div ref={bottomSpacerRef} className={styles.virtualSpacer} /> : null}
        {remainingWrapLines > 0 ? (
          <div className={readerStyles.loadMoreWrap}>
            <button
              type="button"
              className={readerStyles.loadMoreBtn}
              onClick={() =>
                setWrapLimit((prev) =>
                  Math.min(lines.length, Math.max(prev, effectiveWrapLimit) + WRAP_BATCH_SIZE),
                )
              }
            >
              继续加载更多行（剩余 {remainingWrapLines} 行）
            </button>
          </div>
        ) : null}
      </div>
    </>
  );
});
