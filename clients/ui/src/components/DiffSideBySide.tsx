// 纯展示宽屏左右分栏（Side-by-Side）Diff 视图：支持虚拟滚动、双列同步横滚与稳定搜索高亮。

import { memo, useCallback, useEffect, useLayoutEffect, useRef, type MouseEvent } from "react";
import {
  applySearchHighlight,
  type DiffGapDescriptor,
  type ExpandDirection,
  type ExpandedSideBySideRow,
  type LineSearchRange,
} from "./diffContext";
import { highlightDiffLine } from "./diffHighlight";
import { splitDiffLinePrefix, type WordDiffSegment } from "./diffWord";
import type { ParsedDiffLine } from "./diffParser";
import {
  DiffGapRow,
  isLineSelected,
  type DiffLineClickInfo,
  type DiffSelectedRange,
} from "./DiffFileSection";
import { useVirtualWindow } from "./useVirtualWindow";
import searchStyles from "./SearchControls.module.css";
import styles from "./DiffLines.module.css";

const SPLIT_VIRTUAL_THRESHOLD = 200;
const SPLIT_OVERSCAN = 40;

function splitCellClass(
  line: ParsedDiffLine | null,
  selected: boolean,
  clickable: boolean,
): string {
  const parts = [styles.splitCell];
  if (!line) {
    parts.push(styles.splitEmpty);
    return parts.join(" ");
  }
  if (line.kind === "add") parts.push(styles.add);
  else if (line.kind === "del") parts.push(styles.del);
  if (clickable) parts.push(styles.selectableRow);
  if (selected) parts.push(styles.selectedRow);
  return parts.join(" ");
}

function isSplitSideSelected(
  filePath: string,
  line: ParsedDiffLine | null,
  selectedRange: DiffSelectedRange | null | undefined,
  isLeft: boolean,
): boolean {
  if (!line || !selectedRange) return false;
  if (isLeft) {
    return line.kind === "del" && isLineSelected(filePath, line, selectedRange);
  }
  return line.kind !== "del" && isLineSelected(filePath, line, selectedRange);
}

const SplitCell = memo(function SplitCell(props: {
  filePath: string;
  line: ParsedDiffLine | null;
  wordSegments?: readonly WordDiffSegment[] | null;
  searchRanges?: readonly LineSearchRange[];
  activeMatchIndex?: number;
  isLeft: boolean;
  selectable: boolean;
  selected: boolean;
  keyPrefix: string;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const {
    filePath,
    line,
    wordSegments,
    searchRanges,
    activeMatchIndex,
    isLeft,
    selectable,
    selected,
    keyPrefix,
    onLineClick,
  } = props;

  if (!line) {
    return <div className={splitCellClass(null, false, false)} aria-hidden="true" />;
  }

  const lineNo = isLeft ? line.oldLine : line.newLine;
  const isDel = line.kind === "del";
  const targetNo = isDel ? line.oldLine : line.newLine;
  const clickable = selectable && targetNo !== null && Boolean(onLineClick);

  const handleClick = (e: MouseEvent<HTMLButtonElement>) => {
    if (!clickable || targetNo === null || !onLineClick) return;
    onLineClick({
      filePath,
      line: targetNo,
      oldLine: line.oldLine,
      newLine: line.newLine,
      text: line.text,
      shiftKey: e.shiftKey,
    });
  };

  const { prefix, content } = splitDiffLinePrefix(line);
  const markCls =
    line.kind === "add" ? styles.wordAdd : line.kind === "del" ? styles.wordDel : undefined;
  const markerCls =
    line.kind === "add"
      ? styles.markerAdd
      : line.kind === "del"
        ? styles.markerDel
        : styles.markerCtx;
  const highlighted = highlightDiffLine(filePath, content, wordSegments, markCls, keyPrefix);
  const rendered =
    searchRanges && searchRanges.length > 0
      ? applySearchHighlight(
          highlighted,
          searchRanges,
          searchStyles.searchHit,
          searchStyles.searchHitActive,
          keyPrefix,
          activeMatchIndex,
        )
      : highlighted;

  return (
    <div
      className={splitCellClass(line, selected, clickable)}
      data-diff-kind={line.kind}
      data-diff-row-key={keyPrefix}
      data-selected={selected ? "true" : undefined}
    >
      {clickable ? (
        <button
          type="button"
          className={styles.gutterBtn}
          aria-label={isDel ? `选择已删除第 ${targetNo} 行` : `选择第 ${targetNo} 行`}
          onClick={handleClick}
        >
          <span className={styles.lineNo}>{lineNo ?? ""}</span>
        </button>
      ) : (
        <span className={styles.gutter} aria-hidden="true">
          <span className={styles.lineNo}>{lineNo ?? ""}</span>
        </span>
      )}
      <span className={styles.code}>
        {prefix ? <span className={markerCls}>{prefix}</span> : null}
        {rendered || (prefix ? "" : " ")}
      </span>
    </div>
  );
});

export const DiffSideBySide = memo(function DiffSideBySide(props: {
  filePath: string;
  rows: readonly ExpandedSideBySideRow[];
  rowHeight?: number;
  resolveScroller?: () => HTMLElement | null;
  searchRangeMap?: ReadonlyMap<string, LineSearchRange[]>;
  activeRowKey?: string | null;
  activeMirrorRowKey?: string | null;
  activeMatchIndex?: number;
  loadingGapId?: string | null;
  selectable: boolean;
  selectedRange?: DiffSelectedRange | null;
  onExpandGap?: (gap: DiffGapDescriptor, direction: ExpandDirection) => void;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const {
    filePath,
    rows,
    rowHeight = 19,
    resolveScroller,
    searchRangeMap,
    activeRowKey,
    activeMirrorRowKey,
    activeMatchIndex,
    loadingGapId,
    selectable,
    selectedRange,
    onExpandGap,
    onLineClick,
  } = props;
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const leftPaneRef = useRef<HTMLDivElement | null>(null);
  const rightPaneRef = useRef<HTMLDivElement | null>(null);
  const rightTopSpacerRef = useRef<HTMLDivElement | null>(null);
  const rightBottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const syncingRef = useRef<"left" | "right" | null>(null);
  const syncRafRef = useRef<number | null>(null);

  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: rows.length,
      rowHeight,
      threshold: SPLIT_VIRTUAL_THRESHOLD,
      overscan: SPLIT_OVERSCAN,
      resolveScroller: () => resolveScroller?.() ?? null,
      anchorRef: wrapRef,
      resetKey: filePath,
    });

  useLayoutEffect(() => {
    if (rightTopSpacerRef.current) {
      rightTopSpacerRef.current.style.height = `${virtualized && topPx > 0 ? topPx : 0}px`;
    }
    if (rightBottomSpacerRef.current) {
      rightBottomSpacerRef.current.style.height = `${virtualized && bottomPx > 0 ? bottomPx : 0}px`;
    }
  }, [virtualized, topPx, bottomPx]);

  useEffect(
    () => () => {
      if (syncRafRef.current !== null) {
        window.cancelAnimationFrame(syncRafRef.current);
        syncRafRef.current = null;
      }
    },
    [],
  );

  const handlePaneScroll = useCallback((source: "left" | "right") => {
    if (syncingRef.current && syncingRef.current !== source) {
      syncingRef.current = null;
      return;
    }
    const from = source === "left" ? leftPaneRef.current : rightPaneRef.current;
    const to = source === "left" ? rightPaneRef.current : leftPaneRef.current;
    if (!from || !to) return;
    const maxScroll = Math.max(0, to.scrollWidth - to.clientWidth);
    const next = Math.min(from.scrollLeft, maxScroll);
    if (to.scrollLeft !== next) {
      syncingRef.current = source;
      to.scrollLeft = next;
      if (syncRafRef.current !== null) window.cancelAnimationFrame(syncRafRef.current);
      syncRafRef.current = window.requestAnimationFrame(() => {
        syncRafRef.current = null;
        syncingRef.current = null;
      });
    }
  }, []);

  const visibleRows = virtualized ? (end >= start ? rows.slice(start, end + 1) : []) : rows;
  const activeIdxFor = (key: string) =>
    activeRowKey === key || activeMirrorRowKey === key ? activeMatchIndex : -1;

  return (
    <div ref={wrapRef} className={styles.splitColumns}>
      <div
        ref={leftPaneRef}
        className={`${styles.splitScrollPane} ${styles.splitScrollPaneLeft}`}
        onScroll={() => handlePaneScroll("left")}
      >
        <div className={styles.splitScrollInner}>
          {virtualized && topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
          {visibleRows.map((row) => {
            if (row.kind === "gap") {
              return (
                <div
                  key={`${row.key}:l`}
                  className={`${styles.splitSpanCell} ${styles.gapSplitCell}`}
                >
                  <DiffGapRow
                    gap={row.gap}
                    sticky
                    loading={loadingGapId === row.gap.id}
                    onExpand={onExpandGap}
                  />
                </div>
              );
            }
            if (row.kind === "span") {
              const spanCls =
                row.line.kind === "hunk"
                  ? `${styles.splitSpanCell} ${styles.hunk}`
                  : `${styles.splitSpanCell} ${styles.meta}`;
              return (
                <div key={`${row.key}:l`} className={spanCls} data-diff-kind={row.line.kind}>
                  <span className={styles.code}>{row.line.text || " "}</span>
                </div>
              );
            }
            const leftKey = `${row.key}:l`;
            return (
              <SplitCell
                key={leftKey}
                filePath={filePath}
                line={row.left}
                wordSegments={row.wordDiff?.oldSegments}
                searchRanges={searchRangeMap?.get(leftKey)}
                activeMatchIndex={activeIdxFor(leftKey)}
                isLeft
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.left, selectedRange, true)}
                keyPrefix={leftKey}
                onLineClick={onLineClick}
              />
            );
          })}
          {virtualized && bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
        </div>
      </div>

      <div
        ref={rightPaneRef}
        className={styles.splitScrollPane}
        onScroll={() => handlePaneScroll("right")}
      >
        <div className={styles.splitScrollInner}>
          {virtualized && topPx > 0 ? <div ref={rightTopSpacerRef} aria-hidden="true" /> : null}
          {visibleRows.map((row) => {
            if (row.kind === "gap") {
              return (
                <div
                  key={`${row.key}:r`}
                  className={`${styles.splitSpanCell} ${styles.gapSpacer}`}
                  aria-hidden="true"
                >
                  <span className={styles.code}> </span>
                </div>
              );
            }
            if (row.kind === "span") {
              const spanCls =
                row.line.kind === "hunk"
                  ? `${styles.splitSpanCell} ${styles.hunk}`
                  : `${styles.splitSpanCell} ${styles.meta}`;
              return (
                <div key={`${row.key}:r`} className={spanCls} aria-hidden="true">
                  <span className={styles.code}> </span>
                </div>
              );
            }
            const rightKey = `${row.key}:r`;
            return (
              <SplitCell
                key={rightKey}
                filePath={filePath}
                line={row.right}
                wordSegments={row.wordDiff?.newSegments}
                searchRanges={searchRangeMap?.get(rightKey)}
                activeMatchIndex={activeIdxFor(rightKey)}
                isLeft={false}
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.right, selectedRange, false)}
                keyPrefix={rightKey}
                onLineClick={onLineClick}
              />
            );
          })}
          {virtualized && bottomPx > 0 ? (
            <div ref={rightBottomSpacerRef} aria-hidden="true" />
          ) : null}
        </div>
      </div>
    </div>
  );
});
