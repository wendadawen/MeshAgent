// 纯展示宽屏左右分栏（Side-by-Side）Diff 视图：独立单栏行号、语法高亮、词级差异与自动换行。

import { memo, type MouseEvent } from "react";
import { highlightDiffLine } from "./diffHighlight";
import { splitDiffLinePrefix, type SideBySideRow, type WordDiffSegment } from "./diffWord";
import type { ParsedDiffLine } from "./diffParser";
import type { DiffLineClickInfo, DiffSelectedRange } from "./DiffFileSection";
import { isLineSelected } from "./DiffFileSection";
import styles from "./DiffLines.module.css";

function splitCellClass(
  line: ParsedDiffLine | null,
  selected: boolean,
  clickable: boolean,
  isLeft: boolean,
): string {
  const parts = [styles.splitCell];
  if (isLeft) parts.push(styles.splitCellLeft);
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
  isLeft: boolean;
  selectable: boolean;
  selected: boolean;
  keyPrefix: string;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const { filePath, line, wordSegments, isLeft, selectable, selected, keyPrefix, onLineClick } =
    props;

  if (!line) {
    return <div className={splitCellClass(null, false, false, isLeft)} aria-hidden="true" />;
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
  const rendered = highlightDiffLine(filePath, content, wordSegments, markCls, keyPrefix);

  return (
    <div
      className={splitCellClass(line, selected, clickable, isLeft)}
      data-diff-kind={line.kind}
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
  rows: readonly SideBySideRow[];
  wordWrap: boolean;
  selectable: boolean;
  selectedRange?: DiffSelectedRange | null;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const { filePath, rows, wordWrap, selectable, selectedRange, onLineClick } = props;
  const bodyCls = wordWrap ? `${styles.splitBody} ${styles.wrap}` : styles.splitBody;

  return (
    <div className={bodyCls}>
      {rows.map((row) => {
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
              isLeft
              selectable={selectable}
              selected={isSplitSideSelected(filePath, row.left, selectedRange, true)}
              keyPrefix={`${row.key}:l`}
              onLineClick={onLineClick}
            />
            <SplitCell
              filePath={filePath}
              line={row.right}
              wordSegments={row.wordDiff?.newSegments}
              isLeft={false}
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
});
