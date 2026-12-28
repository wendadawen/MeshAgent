// 纯展示宽屏左右分栏（Side-by-Side）Diff 视图：
// - 不换行模式：整文件仅左右两列各自拥有统一横向滚动区并双向同步横滚，彻底消除行内滚动条与文本裁切；
// - 自动换行模式：逐行 Grid 等高对齐，天然零横向滚动条。

import { memo, useCallback, useRef, type MouseEvent } from "react";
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
import searchStyles from "./DiffSearchBar.module.css";
import styles from "./DiffLines.module.css";

function splitCellClass(
  line: ParsedDiffLine | null,
  selected: boolean,
  clickable: boolean,
  isLeft: boolean,
  inGrid: boolean,
): string {
  const parts = [styles.splitCell];
  if (inGrid && isLeft) parts.push(styles.splitCellLeft);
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
  isLeft: boolean;
  inGrid: boolean;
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
    isLeft,
    inGrid,
    selectable,
    selected,
    keyPrefix,
    onLineClick,
  } = props;

  if (!line) {
    return (
      <div className={splitCellClass(null, false, false, isLeft, inGrid)} aria-hidden="true" />
    );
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
        )
      : highlighted;

  return (
    <div
      className={splitCellClass(line, selected, clickable, isLeft, inGrid)}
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
  searchRangeMap?: ReadonlyMap<string, LineSearchRange[]>;
  loadingGapId?: string | null;
  wordWrap: boolean;
  selectable: boolean;
  selectedRange?: DiffSelectedRange | null;
  onExpandGap?: (gap: DiffGapDescriptor, direction: ExpandDirection) => void;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const {
    filePath,
    rows,
    searchRangeMap,
    loadingGapId,
    wordWrap,
    selectable,
    selectedRange,
    onExpandGap,
    onLineClick,
  } = props;
  const leftPaneRef = useRef<HTMLDivElement | null>(null);
  const rightPaneRef = useRef<HTMLDivElement | null>(null);
  const syncingRef = useRef<"left" | "right" | null>(null);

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
    }
  }, []);

  if (wordWrap) {
    return (
      <div className={`${styles.splitBody} ${styles.wrap}`}>
        {rows.map((row) => {
          if (row.kind === "gap") {
            return (
              <div key={row.key} className={styles.splitSpanRow}>
                <DiffGapRow
                  gap={row.gap}
                  loading={loadingGapId === row.gap.id}
                  onExpand={onExpandGap}
                />
              </div>
            );
          }
          if (row.kind === "span") {
            const spanCls =
              row.line.kind === "hunk"
                ? `${styles.splitSpanRow} ${styles.hunk}`
                : `${styles.splitSpanRow} ${styles.meta}`;
            return (
              <div key={row.key} className={spanCls} data-diff-kind={row.line.kind}>
                <span className={styles.code}>{row.line.text || " "}</span>
              </div>
            );
          }

          return (
            <div key={row.key} className={styles.splitRow}>
              <SplitCell
                filePath={filePath}
                line={row.left}
                wordSegments={row.wordDiff?.oldSegments}
                searchRanges={searchRangeMap?.get(`${row.key}:l`)}
                isLeft
                inGrid
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.left, selectedRange, true)}
                keyPrefix={`${row.key}:l`}
                onLineClick={onLineClick}
              />
              <SplitCell
                filePath={filePath}
                line={row.right}
                wordSegments={row.wordDiff?.newSegments}
                searchRanges={searchRangeMap?.get(`${row.key}:r`)}
                isLeft={false}
                inGrid
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.right, selectedRange, false)}
                keyPrefix={`${row.key}:r`}
                onLineClick={onLineClick}
              />
            </div>
          );
        })}
      </div>
    );
  }

  return (
    <div className={styles.splitColumns}>
      <div
        ref={leftPaneRef}
        className={`${styles.splitScrollPane} ${styles.splitScrollPaneLeft}`}
        onScroll={() => handlePaneScroll("left")}
      >
        <div className={styles.splitScrollInner}>
          {rows.map((row) => {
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
            return (
              <SplitCell
                key={`${row.key}:l`}
                filePath={filePath}
                line={row.left}
                wordSegments={row.wordDiff?.oldSegments}
                searchRanges={searchRangeMap?.get(`${row.key}:l`)}
                isLeft
                inGrid={false}
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.left, selectedRange, true)}
                keyPrefix={`${row.key}:l`}
                onLineClick={onLineClick}
              />
            );
          })}
        </div>
      </div>

      <div
        ref={rightPaneRef}
        className={styles.splitScrollPane}
        onScroll={() => handlePaneScroll("right")}
      >
        <div className={styles.splitScrollInner}>
          {rows.map((row) => {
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
            return (
              <SplitCell
                key={`${row.key}:r`}
                filePath={filePath}
                line={row.right}
                wordSegments={row.wordDiff?.newSegments}
                searchRanges={searchRangeMap?.get(`${row.key}:r`)}
                isLeft={false}
                inGrid={false}
                selectable={selectable}
                selected={isSplitSideSelected(filePath, row.right, selectedRange, false)}
                keyPrefix={`${row.key}:r`}
                onLineClick={onLineClick}
              />
            );
          })}
        </div>
      </div>
    </div>
  );
});
