// Diff 面板右上角浮层精简搜索条与配套搜索控制 Hook（仿 VS Code 浮层，不占文档流高度）。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react";
import {
  buildSearchRangeMap,
  collectSplitSearchMatches,
  collectUnifiedSearchMatches,
  MAX_DIFF_SEARCH_MATCHES,
  type DiffDisplayItem,
  type ExpandedSideBySideRow,
} from "./diffContext";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import { Icon } from "./Icon";
import { IconButton } from "./controls";
import {
  hasBlockingOverlay,
  isEditableTarget,
  isNativeImeEvent,
  useCompositionGuard,
} from "./keys";
import { registerEscapeHandler } from "./overlayCore";
import styles from "./DiffSearchBar.module.css";

function isElementVisible(el: HTMLElement): boolean {
  if (el.closest("[hidden], [inert]")) return false;
  let cur: HTMLElement | null = el;
  while (cur) {
    if (window.getComputedStyle(cur).display === "none") return false;
    cur = cur.parentElement;
  }
  return true;
}

function scrollVerticalSmooth(scroller: HTMLElement, targetTop: number) {
  const safeTop = Math.max(0, targetTop);
  if (typeof scroller.scrollTo === "function") {
    scroller.scrollTo({ top: safeTop, behavior: "smooth" });
  } else {
    scroller.scrollTop = safeTop;
    scroller.dispatchEvent(new Event("scroll"));
  }
}

export interface SearchableFlatLine {
  kind: "header" | "gap" | "line";
  key: string;
  line?: ParsedDiffLine;
}

/** 管理 Diff 面板内搜索状态、⌘F/Ctrl+F 监听、匹配扫描、自动换行批次放开与命中平滑居中滚动。 */
export function useDiffPaneSearch(opts: {
  enabled: boolean;
  hasBlocks: boolean;
  isSplit: boolean;
  wordWrap: boolean;
  useUnifiedLayout: boolean;
  blocks: readonly DiffFileBlock[];
  blockItems: readonly (readonly DiffDisplayItem[])[];
  sideBySideBlocks: readonly (readonly ExpandedSideBySideRow[])[];
  flatRows: readonly SearchableFlatLine[];
  collapsedMap: Readonly<Record<string, boolean>>;
  offsets: readonly number[] | undefined;
  rowHeight: number;
  wrapLimit: number;
  wrapBatchSize: number;
  setWrapLimit: (next: number) => void;
  controlledOpen?: boolean;
  onOpenChange?: (open: boolean) => void;
  externalFocusTick?: number;
  paneHostRef: RefObject<HTMLDivElement | null>;
  scrollerRef: RefObject<HTMLPreElement | null>;
}) {
  const {
    enabled,
    hasBlocks,
    isSplit,
    wordWrap,
    useUnifiedLayout,
    blocks,
    blockItems,
    sideBySideBlocks,
    flatRows,
    collapsedMap,
    offsets,
    rowHeight,
    wrapLimit,
    wrapBatchSize,
    setWrapLimit,
    controlledOpen,
    onOpenChange,
    externalFocusTick = 0,
    paneHostRef,
    scrollerRef,
  } = opts;

  const [internalOpen, setInternalOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [navTick, setNavTick] = useState(0);
  const [internalFocusTick, setInternalFocusTick] = useState(0);

  const isControlled = controlledOpen !== undefined;
  const searchOpen = enabled && (isControlled ? controlledOpen : internalOpen);

  useEffect(() => {
    setActiveHitIdx(0);
  }, [blocks, query]);

  const setOpen = useCallback(
    (next: boolean) => {
      if (!isControlled) setInternalOpen(next);
      onOpenChange?.(next);
    },
    [isControlled, onOpenChange],
  );

  const openSearch = useCallback(() => {
    setOpen(true);
    setInternalFocusTick((t) => t + 1);
  }, [setOpen]);

  const closeSearch = useCallback(() => {
    setOpen(false);
    setQuery("");
    setActiveHitIdx(0);
  }, [setOpen]);

  useEffect(() => {
    if (!enabled || !hasBlocks) return;
    const onKey = (e: KeyboardEvent) => {
      if (
        !(e.metaKey || e.ctrlKey) ||
        e.key.toLowerCase() !== "f" ||
        e.shiftKey ||
        e.altKey ||
        e.defaultPrevented ||
        isNativeImeEvent(e)
      ) {
        return;
      }
      const host = paneHostRef.current;
      if (!host || !isElementVisible(host) || hasBlockingOverlay(host)) return;
      const scope =
        host.closest("[data-diff-search-scope]") ?? host.closest("[data-workspace-panel]");
      const inFullscreen = Boolean(host.closest("[data-fullscreen-overlay]"));
      const targetNode = e.target instanceof Node ? e.target : null;
      const activeNode = document.activeElement instanceof Node ? document.activeElement : null;
      if (scope) {
        const owned =
          inFullscreen ||
          (targetNode !== null && scope.contains(targetNode)) ||
          (activeNode !== null && scope.contains(activeNode));
        if (!owned) return;
      } else {
        const inHost =
          (targetNode !== null && host.contains(targetNode)) ||
          (activeNode !== null && host.contains(activeNode));
        if (!inHost) {
          if (isEditableTarget(e.target)) return;
          if (activeNode !== null && activeNode !== document.body) return;
        }
      }
      e.preventDefault();
      e.stopPropagation();
      openSearch();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [enabled, hasBlocks, paneHostRef, openSearch]);

  const { matches, truncated } = useMemo(() => {
    if (!searchOpen || !query) return { matches: [], truncated: false };
    const cap = MAX_DIFF_SEARCH_MATCHES + 1;
    let raw: ReturnType<typeof collectUnifiedSearchMatches>;
    if (isSplit) {
      const visibleBlocks = blocks
        .map((b, bi) => (collapsedMap[b.key] ? [] : (sideBySideBlocks[bi] ?? [])))
        .filter((rows) => rows.length > 0);
      raw = collectSplitSearchMatches(visibleBlocks, query, cap);
    } else if (useUnifiedLayout) {
      const entries: Array<{ rowKey: string; line: ParsedDiffLine; flatIndex: number }> = [];
      for (let i = 0; i < flatRows.length; i += 1) {
        const row = flatRows[i]!;
        if (row.kind === "line" && row.line) {
          entries.push({ rowKey: row.key, line: row.line, flatIndex: i });
        }
      }
      raw = collectUnifiedSearchMatches(entries, query, cap);
    } else {
      const entries: Array<{ rowKey: string; line: ParsedDiffLine }> = [];
      for (let bi = 0; bi < blocks.length; bi += 1) {
        const block = blocks[bi]!;
        if (collapsedMap[block.key]) continue;
        const items = blockItems[bi]!;
        for (let i = 0; i < items.length; i += 1) {
          const item = items[i]!;
          if (item.kind === "line") entries.push({ rowKey: `${block.key}:${i}`, line: item.line });
        }
      }
      raw = collectUnifiedSearchMatches(entries, query, cap);
    }
    const isTruncated = raw.length > MAX_DIFF_SEARCH_MATCHES;
    return {
      matches: isTruncated ? raw.slice(0, MAX_DIFF_SEARCH_MATCHES) : raw,
      truncated: isTruncated,
    };
  }, [
    searchOpen,
    query,
    isSplit,
    blocks,
    collapsedMap,
    sideBySideBlocks,
    useUnifiedLayout,
    flatRows,
    blockItems,
  ]);

  const safeHitIdx =
    matches.length > 0 ? ((activeHitIdx % matches.length) + matches.length) % matches.length : 0;
  const activeMatch = matches[safeHitIdx] ?? null;

  const rangeMap = useMemo(
    () => (searchOpen && matches.length > 0 ? buildSearchRangeMap(matches, safeHitIdx) : undefined),
    [searchOpen, matches, safeHitIdx],
  );

  const stepSearch = useCallback(
    (delta: -1 | 1) => {
      if (matches.length === 0) return;
      setNavTick((t) => t + 1);
      setActiveHitIdx((i) => (i + delta + matches.length) % matches.length);
    },
    [matches.length],
  );

  useEffect(() => {
    if ((!wordWrap && !isSplit) || !activeMatch) return;
    let rowIdx = 0;
    if (isSplit) {
      for (let bi = 0; bi < blocks.length; bi += 1) {
        if (collapsedMap[blocks[bi]!.key]) continue;
        for (const row of sideBySideBlocks[bi] ?? []) {
          rowIdx += 1;
          if (`${row.key}:l` === activeMatch.rowKey || `${row.key}:r` === activeMatch.rowKey) {
            if (rowIdx > wrapLimit) setWrapLimit(Math.ceil(rowIdx / wrapBatchSize) * wrapBatchSize);
            return;
          }
        }
      }
      return;
    }
    for (let bi = 0; bi < blocks.length; bi += 1) {
      const block = blocks[bi]!;
      if (collapsedMap[block.key]) continue;
      const items = blockItems[bi]!;
      for (let i = 0; i < items.length; i += 1) {
        rowIdx += 1;
        if (`${block.key}:${i}` === activeMatch.rowKey) {
          if (rowIdx > wrapLimit) setWrapLimit(Math.ceil(rowIdx / wrapBatchSize) * wrapBatchSize);
          return;
        }
      }
    }
  }, [
    wordWrap,
    activeMatch,
    isSplit,
    blocks,
    collapsedMap,
    sideBySideBlocks,
    blockItems,
    wrapLimit,
    wrapBatchSize,
    setWrapLimit,
  ]);

  useLayoutEffect(() => {
    if (!searchOpen || !activeMatch || !scrollerRef.current) return;
    const scroller = scrollerRef.current;
    if (useUnifiedLayout && activeMatch.flatIndex !== undefined && offsets) {
      const rowTop = offsets[activeMatch.flatIndex] ?? 0;
      const targetTop = Math.max(0, rowTop - Math.max(0, scroller.clientHeight - rowHeight) / 2);
      scrollVerticalSmooth(scroller, targetTop);
      return;
    }
    const hit =
      scroller.querySelector<HTMLElement>('[data-diff-search-hit="active"]') ??
      Array.from(scroller.querySelectorAll<HTMLElement>("[data-diff-row-key]")).find(
        (el) => el.dataset.diffRowKey === activeMatch.rowKey,
      ) ??
      null;
    if (!hit) return;
    const scrollerRect = scroller.getBoundingClientRect();
    const hitRect = hit.getBoundingClientRect();
    if (scrollerRect.height > 0 && hitRect.height > 0) {
      const targetTop =
        scroller.scrollTop +
        (hitRect.top - scrollerRect.top) -
        (scrollerRect.height - hitRect.height) / 2;
      scrollVerticalSmooth(scroller, targetTop);
    } else {
      hit.scrollIntoView?.({ block: "center", behavior: "smooth" });
    }
  }, [
    searchOpen,
    activeMatch,
    navTick,
    useUnifiedLayout,
    offsets,
    rowHeight,
    wrapLimit,
    scrollerRef,
  ]);

  return {
    searchOpen,
    query,
    setQuery,
    total: matches.length,
    truncated,
    activeIndex: safeHitIdx,
    focusTick: externalFocusTick + internalFocusTick,
    rangeMap,
    stepSearch,
    closeSearch,
  };
}

export const DiffSearchBar = memo(function DiffSearchBar(props: {
  query: string;
  total: number;
  truncated?: boolean;
  activeIndex: number;
  focusTick?: number;
  onChange: (next: string) => void;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  const {
    query,
    total,
    truncated = false,
    activeIndex,
    focusTick = 0,
    onChange,
    onPrev,
    onNext,
    onClose,
  } = props;
  const barRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const prevFocusRef = useRef<Element | null>(null);
  const restoreFocusRef = useRef(false);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const ime = useCompositionGuard();

  const closeWithRestore = useCallback(() => {
    restoreFocusRef.current = true;
    onCloseRef.current();
  }, []);

  useEffect(() => {
    prevFocusRef.current = document.activeElement;
    inputRef.current?.focus({ preventScroll: true });
    inputRef.current?.select();
    return () => {
      if (!restoreFocusRef.current) return;
      restoreFocusRef.current = false;
      const cur = document.activeElement;
      const prev = prevFocusRef.current;
      if (
        prev instanceof HTMLElement &&
        prev.isConnected &&
        !prev.closest("[hidden], [inert]") &&
        !("disabled" in prev && Boolean((prev as HTMLButtonElement).disabled)) &&
        (cur === document.body || cur === null || Boolean(barRef.current?.contains(cur)))
      ) {
        prev.focus({ preventScroll: true });
      }
    };
  }, []);

  useEffect(() => {
    if (focusTick <= 0) return;
    inputRef.current?.focus({ preventScroll: true });
    inputRef.current?.select();
  }, [focusTick]);

  useEffect(() => {
    return registerEscapeHandler(() => {
      const bar = barRef.current;
      if (!bar || !isElementVisible(bar)) return false;
      const activeSearch = document.activeElement?.closest("[data-diff-search-bar]");
      if (activeSearch && activeSearch !== bar) return false;
      if (hasBlockingOverlay(bar)) return false;
      closeWithRestore();
      return true;
    }, 1);
  }, [closeWithRestore]);

  const hasQuery = query.length > 0;
  const safeTotal = Number.isFinite(total) && total > 0 ? Math.trunc(total) : 0;
  const rawActive = Number.isFinite(activeIndex) ? Math.trunc(activeIndex) : 0;
  const clampedActive = safeTotal > 0 ? Math.min(Math.max(0, rawActive), safeTotal - 1) : 0;
  const counter = !hasQuery
    ? ""
    : safeTotal === 0
      ? "0 / 0"
      : `${clampedActive + 1} / ${safeTotal}${truncated ? "+" : ""}`;

  return (
    <div
      ref={barRef}
      data-diff-search-bar=""
      className={styles.floatBar}
      role="search"
      aria-label="Diff 内搜索"
      onKeyDown={(e) => {
        if (e.key !== "Escape") return;
        if (ime.shouldIgnoreKeyDown(e)) {
          e.preventDefault();
          e.stopPropagation();
          return;
        }
        if (hasBlockingOverlay(barRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        closeWithRestore();
      }}
    >
      <div className={styles.field}>
        <Icon name="search" size={13} className={styles.ico} />
        <input
          ref={inputRef}
          type="text"
          className={styles.input}
          value={query}
          placeholder="查找 Diff…"
          aria-label="在 Diff 内查找"
          onChange={(e) => onChange(e.target.value)}
          onCompositionStart={ime.onCompositionStart}
          onCompositionEnd={ime.onCompositionEnd}
          onKeyDown={(e) => {
            if (ime.shouldIgnoreKeyDown(e)) {
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
              }
              return;
            }
            if (e.key === "Escape") {
              if (hasBlockingOverlay(barRef.current)) return;
              e.preventDefault();
              e.stopPropagation();
              closeWithRestore();
            } else if (e.key === "Enter") {
              e.preventDefault();
              if (safeTotal > 0) {
                if (e.shiftKey) onPrev();
                else onNext();
              }
            } else if (e.key === "ArrowDown") {
              e.preventDefault();
              if (safeTotal > 0) onNext();
            } else if (e.key === "ArrowUp") {
              e.preventDefault();
              if (safeTotal > 0) onPrev();
            }
          }}
        />
        {query ? (
          <button
            type="button"
            className={styles.clear}
            aria-label="清空搜索"
            onClick={() => {
              onChange("");
              inputRef.current?.focus({ preventScroll: true });
            }}
          >
            <Icon name="x" size={11} />
          </button>
        ) : null}
      </div>
      {counter ? (
        <span
          className={safeTotal === 0 ? `${styles.count} ${styles.countZero}` : styles.count}
          title={truncated ? `仅统计前 ${safeTotal} 处匹配` : undefined}
        >
          {counter}
        </span>
      ) : null}
      <IconButton
        size="sm"
        title="上一处（Shift+Enter / ↑）"
        aria-label="上一处匹配"
        disabled={safeTotal === 0}
        onClick={onPrev}
      >
        <Icon name="up" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title="下一处（Enter / ↓）"
        aria-label="下一处匹配"
        disabled={safeTotal === 0}
        onClick={onNext}
      >
        <Icon name="down" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title="关闭搜索（Esc）"
        aria-label="关闭搜索"
        onClick={closeWithRestore}
      >
        <Icon name="x" size={13} />
      </IconButton>
    </div>
  );
});
