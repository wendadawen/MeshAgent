// Diff 面板内搜索控制 Hook（⌘F/Ctrl+F 监听、匹配扫描、稳定 matchesByRow + 轻量活跃索引与命中平滑居中滚动）。

import { useCallback, useEffect, useLayoutEffect, useMemo, useState, type RefObject } from "react";
import {
  buildSearchRangeMap,
  collectSplitSearchMatches,
  collectUnifiedSearchMatches,
  MAX_DIFF_SEARCH_MATCHES,
  type DiffDisplayItem,
  type SourceText,
} from "./diffContext";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import type { SideBySideRow } from "./diffWord";
import { hasBlockingOverlay, isEditableTarget, isNativeImeEvent } from "./keys";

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
  kind: "header" | "line";
  key: string;
  line?: ParsedDiffLine;
}

/** 管理 Diff 面板内搜索状态、⌘F/Ctrl+F 监听、匹配扫描、稳定行级高亮映射与命中平滑居中滚动。 */
export function useDiffPaneSearch(opts: {
  enabled: boolean;
  hasBlocks: boolean;
  isSplit: boolean;
  useUnifiedLayout: boolean;
  blocks: readonly DiffFileBlock[];
  blockItems: readonly (readonly DiffDisplayItem[])[];
  sideBySideBlocks: readonly (readonly SideBySideRow[])[];
  flatRows: readonly SearchableFlatLine[];
  source: SourceText;
  collapsedMap: Readonly<Record<string, boolean>>;
  offsets: readonly number[] | undefined;
  rowHeight: number;
  headerHeight?: number;
  showFileHeaders?: boolean;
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
    useUnifiedLayout,
    blocks,
    blockItems,
    sideBySideBlocks,
    flatRows,
    source,
    collapsedMap,
    offsets,
    rowHeight,
    headerHeight = 32,
    showFileHeaders = false,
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
      raw = collectSplitSearchMatches(visibleBlocks, query, cap, source);
    } else if (useUnifiedLayout) {
      const entries: Array<{ rowKey: string; line: ParsedDiffLine; flatIndex: number }> = [];
      for (let i = 0; i < flatRows.length; i += 1) {
        const row = flatRows[i]!;
        if (row.kind === "line" && row.line) {
          entries.push({ rowKey: row.key, line: row.line, flatIndex: i });
        }
      }
      raw = collectUnifiedSearchMatches(entries, query, cap, source);
    } else {
      const entries: Array<{ rowKey: string; line: ParsedDiffLine }> = [];
      for (let bi = 0; bi < blocks.length; bi += 1) {
        const block = blocks[bi]!;
        if (collapsedMap[block.key]) continue;
        const items = blockItems[bi]!;
        for (let i = 0; i < items.length; i += 1) {
          const item = items[i]!;
          entries.push({ rowKey: `${block.key}:${i}`, line: item.line });
        }
      }
      raw = collectUnifiedSearchMatches(entries, query, cap, source);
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
    source,
  ]);

  const safeHitIdx =
    matches.length > 0 ? ((activeHitIdx % matches.length) + matches.length) % matches.length : 0;
  const activeMatch = matches[safeHitIdx] ?? null;

  // 仅随 matches 重建稳定映射（不依赖 safeHitIdx），步进搜索时只重渲染旧/新两行。
  const matchesByRow = useMemo(
    () => (searchOpen && matches.length > 0 ? buildSearchRangeMap(matches, -1) : undefined),
    [searchOpen, matches],
  );

  const stepSearch = useCallback(
    (delta: -1 | 1) => {
      if (matches.length === 0) return;
      setNavTick((t) => t + 1);
      setActiveHitIdx((i) => (i + delta + matches.length) % matches.length);
    },
    [matches.length],
  );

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
    if (hit) {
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
      return;
    }
    // 分栏虚拟滚动中命中行在屏外时，按行序估算纵向偏移平滑滚入视口。
    if (isSplit) {
      let accY = 0;
      for (let bi = 0; bi < blocks.length; bi += 1) {
        if (showFileHeaders) accY += headerHeight;
        if (collapsedMap[blocks[bi]!.key]) continue;
        for (const row of sideBySideBlocks[bi] ?? []) {
          if (`${row.key}:l` === activeMatch.rowKey || `${row.key}:r` === activeMatch.rowKey) {
            const targetTop = Math.max(
              0,
              accY - Math.max(0, scroller.clientHeight - rowHeight) / 2,
            );
            scrollVerticalSmooth(scroller, targetTop);
            return;
          }
          accY += rowHeight;
        }
      }
    }
  }, [
    searchOpen,
    activeMatch,
    navTick,
    useUnifiedLayout,
    offsets,
    rowHeight,
    headerHeight,
    showFileHeaders,
    isSplit,
    blocks,
    collapsedMap,
    sideBySideBlocks,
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
    matchesByRow,
    activeRowKey: activeMatch?.rowKey ?? null,
    activeMirrorRowKey: activeMatch?.mirrorRowKey ?? null,
    activeMatchIndex: activeMatch ? activeMatch.index : -1,
    stepSearch,
    closeSearch,
  };
}
