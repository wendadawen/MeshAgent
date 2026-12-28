// 纯展示 Diff 文件折叠区块：含文件头（+added/-removed 统计、折叠/展开、跳原文件）与旧/新双栏行号、语法高亮、词级差异及选行回调。

import { memo, type MouseEvent } from "react";
import {
  applySearchHighlight,
  EXPAND_CHUNK_SIZE,
  type DiffDisplayItem,
  type DiffGapDescriptor,
  type ExpandDirection,
  type LineSearchRange,
} from "./diffContext";
import { highlightDiffLine } from "./diffHighlight";
import { splitDiffLinePrefix, type WordDiffSegment } from "./diffWord";
import { Icon } from "./Icon";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import searchStyles from "./DiffSearchBar.module.css";
import styles from "./DiffLines.module.css";

export interface DiffLineClickInfo {
  filePath: string;
  line: number;
  oldLine: number | null;
  newLine: number | null;
  text: string;
  shiftKey: boolean;
}

export interface DiffSelectedRange {
  filePath: string;
  startLine: number;
  endLine: number;
  side?: "old" | "new";
}

function rowClass(line: ParsedDiffLine, selected: boolean, selectable: boolean): string {
  const parts = [styles.row];
  if (line.kind === "add") parts.push(styles.add);
  else if (line.kind === "del") parts.push(styles.del);
  else if (line.kind === "hunk") parts.push(styles.hunk);
  else if (line.kind === "meta") parts.push(styles.meta);
  if (
    selectable &&
    ((line.kind === "del" && line.oldLine !== null) ||
      (line.kind !== "del" && line.newLine !== null))
  ) {
    parts.push(styles.selectableRow);
  }
  if (selected) parts.push(styles.selectedRow);
  return parts.join(" ");
}

export function isLineSelected(
  filePath: string,
  line: ParsedDiffLine,
  selectedRange: DiffSelectedRange | null | undefined,
): boolean {
  if (!selectedRange || selectedRange.filePath !== filePath) {
    return false;
  }
  const s = Math.min(selectedRange.startLine, selectedRange.endLine);
  const e = Math.max(selectedRange.startLine, selectedRange.endLine);
  if (selectedRange.side === "old") {
    return line.kind === "del" && line.oldLine !== null && line.oldLine >= s && line.oldLine <= e;
  }
  return line.kind !== "del" && line.newLine !== null && line.newLine >= s && line.newLine <= e;
}

export const DiffGapRow = memo(function DiffGapRow(props: {
  gap: DiffGapDescriptor;
  loading?: boolean;
  sticky?: boolean;
  onExpand?: (gap: DiffGapDescriptor, direction: ExpandDirection) => void;
}) {
  const { gap, loading = false, sticky = false, onExpand } = props;
  if (!onExpand || gap.hiddenCount <= 0) return null;
  const chunk = Math.min(EXPAND_CHUNK_SIZE, gap.hiddenCount);
  const canSplitBoth = gap.position === "between" && gap.hiddenCount > EXPAND_CHUNK_SIZE;
  const cls = sticky ? `${styles.gapInner} ${styles.gapSticky}` : styles.gapInner;

  return (
    <div className={styles.gapRow} data-diff-gap={gap.position} data-hidden-count={gap.hiddenCount}>
      <div className={cls}>
        {loading ? (
          <span className={styles.gapMeta}>正在加载上下文…</span>
        ) : gap.position === "top" ? (
          <button type="button" className={styles.gapBtn} onClick={() => onExpand(gap, "up")}>
            ↑ 展开上方 {chunk} 行
          </button>
        ) : gap.position === "bottom" ? (
          <button type="button" className={styles.gapBtn} onClick={() => onExpand(gap, "down")}>
            ↓ 展开下方 {chunk} 行
          </button>
        ) : canSplitBoth ? (
          <>
            <button type="button" className={styles.gapBtn} onClick={() => onExpand(gap, "down")}>
              ↓ 展开下方 {EXPAND_CHUNK_SIZE} 行
            </button>
            <span className={styles.gapMeta}>隐藏 {gap.hiddenCount} 行</span>
            <button type="button" className={styles.gapBtn} onClick={() => onExpand(gap, "up")}>
              ↑ 展开上方 {EXPAND_CHUNK_SIZE} 行
            </button>
          </>
        ) : (
          <button type="button" className={styles.gapBtn} onClick={() => onExpand(gap, "all")}>
            展开隐藏的 {gap.hiddenCount} 行
          </button>
        )}
      </div>
    </div>
  );
});

export const DiffRow = memo(function DiffRow(props: {
  filePath: string;
  line: ParsedDiffLine;
  wordSegments?: readonly WordDiffSegment[] | null;
  searchRanges?: readonly LineSearchRange[];
  expanded?: boolean;
  selectable: boolean;
  selected: boolean;
  keyPrefix?: string;
  rowKey?: string;
  onLineClick?: (info: DiffLineClickInfo) => void;
}) {
  const {
    filePath,
    line,
    wordSegments,
    searchRanges,
    expanded = false,
    selectable,
    selected,
    keyPrefix = "dr",
    rowKey,
    onLineClick,
  } = props;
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

  const isCodeLine = line.kind === "add" || line.kind === "del" || line.kind === "ctx";
  const { prefix, content } = isCodeLine
    ? splitDiffLinePrefix(line)
    : { prefix: "", content: line.text };
  const markCls =
    line.kind === "add" ? styles.wordAdd : line.kind === "del" ? styles.wordDel : undefined;
  const markerCls =
    line.kind === "add"
      ? styles.markerAdd
      : line.kind === "del"
        ? styles.markerDel
        : styles.markerCtx;
  const highlighted = isCodeLine
    ? highlightDiffLine(filePath, content, wordSegments, markCls, keyPrefix)
    : line.text;
  const rendered =
    isCodeLine && searchRanges && searchRanges.length > 0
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
      className={
        expanded
          ? `${rowClass(line, selected, clickable)} ${styles.expandedCtx}`
          : rowClass(line, selected, clickable)
      }
      data-diff-kind={line.kind}
      data-diff-row-key={rowKey}
      data-expanded-context={expanded ? "true" : undefined}
      data-selected={selected ? "true" : undefined}
    >
      {clickable ? (
        <button
          type="button"
          className={styles.gutterBtn}
          aria-label={isDel ? `选择已删除第 ${targetNo} 行` : `选择第 ${targetNo} 行`}
          onClick={handleClick}
        >
          <span className={styles.lineNo}>{line.oldLine ?? ""}</span>
          <span className={styles.lineNo}>{line.newLine ?? ""}</span>
        </button>
      ) : (
        <span className={styles.gutter} aria-hidden="true">
          <span className={styles.lineNo}>{line.oldLine ?? ""}</span>
          <span className={styles.lineNo}>{line.newLine ?? ""}</span>
        </span>
      )}
      <span className={styles.code}>
        {prefix ? <span className={markerCls}>{prefix}</span> : null}
        {rendered || (prefix ? "" : " ")}
      </span>
    </div>
  );
});

export const DiffFileHeader = memo(function DiffFileHeader(props: {
  block: DiffFileBlock;
  collapsed: boolean;
  onToggle: (key: string) => void;
  onOpenFile?: (path: string) => void;
}) {
  const { block, collapsed, onToggle, onOpenFile } = props;
  const slashIdx = block.path.lastIndexOf("/");
  const leaf = slashIdx >= 0 ? block.path.slice(slashIdx + 1) : block.path;
  const dir = slashIdx >= 0 ? block.path.slice(0, slashIdx) : "";
  return (
    <div className={styles.fileHeader}>
      <button
        type="button"
        className={styles.fileToggle}
        aria-expanded={!collapsed}
        aria-label={block.path}
        onClick={() => onToggle(block.key)}
      >
        <Icon name={collapsed ? "chevR" : "chevD"} size={12} />
        <span className={styles.filePathWrap} title={block.path}>
          {dir ? <span className={styles.fileDir}>{dir}/</span> : null}
          <span className={styles.fileName}>{leaf}</span>
        </span>
      </button>
      <span className={styles.fileStats}>
        {block.added > 0 ? <span className={styles.statAdd}>+{block.added}</span> : null}
        {block.removed > 0 ? <span className={styles.statDel}>-{block.removed}</span> : null}
      </span>
      {onOpenFile && block.path && !block.synthetic ? (
        <button
          type="button"
          className={styles.fileActionBtn}
          title="在文件面板打开完整源码"
          onClick={() => onOpenFile(block.path)}
        >
          打开文件
        </button>
      ) : null}
    </div>
  );
});

export const DiffFileSection = memo(function DiffFileSection(props: {
  block: DiffFileBlock;
  items?: readonly DiffDisplayItem[];
  wordDiffByIndex?: ReadonlyMap<number, WordDiffSegment[]>;
  searchRangeMap?: ReadonlyMap<string, LineSearchRange[]>;
  loadingGapId?: string | null;
  wordWrap?: boolean;
  maxLines?: number;
  collapsed: boolean;
  showHeader: boolean;
  selectable: boolean;
  selectedRange?: DiffSelectedRange | null;
  onToggle: (key: string) => void;
  onExpandGap?: (gap: DiffGapDescriptor, direction: ExpandDirection) => void;
  onLineClick?: (info: DiffLineClickInfo) => void;
  onOpenFile?: (path: string) => void;
}) {
  const {
    block,
    items,
    wordDiffByIndex,
    searchRangeMap,
    loadingGapId,
    wordWrap = false,
    maxLines,
    collapsed,
    showHeader,
    selectable,
    selectedRange,
    onToggle,
    onExpandGap,
    onLineClick,
    onOpenFile,
  } = props;

  const sourceItems: readonly DiffDisplayItem[] =
    items ?? block.lines.map((line, origIndex) => ({ kind: "line" as const, line, origIndex }));
  const visibleItems =
    maxLines !== undefined && maxLines < sourceItems.length
      ? sourceItems.slice(0, maxLines)
      : sourceItems;
  const bodyCls = wordWrap ? `${styles.fileBody} ${styles.wrap}` : styles.fileBody;

  return (
    <section className={styles.fileSection} data-diff-file={block.path}>
      {showHeader ? (
        <DiffFileHeader
          block={block}
          collapsed={collapsed}
          onToggle={onToggle}
          onOpenFile={onOpenFile}
        />
      ) : null}
      {!collapsed ? (
        <div className={bodyCls}>
          {visibleItems.map((item, idx) => {
            if (item.kind === "gap") {
              return (
                <DiffGapRow
                  key={item.gap.id}
                  gap={item.gap}
                  sticky={!wordWrap}
                  loading={loadingGapId === item.gap.id}
                  onExpand={onExpandGap}
                />
              );
            }
            const rowKey = `${block.key}:${idx}`;
            return (
              <DiffRow
                key={rowKey}
                rowKey={rowKey}
                filePath={block.path}
                line={item.line}
                wordSegments={
                  item.origIndex !== undefined ? wordDiffByIndex?.get(item.origIndex) : undefined
                }
                searchRanges={searchRangeMap?.get(rowKey)}
                expanded={item.expanded}
                selectable={selectable}
                selected={isLineSelected(block.path, item.line, selectedRange)}
                keyPrefix={rowKey}
                onLineClick={onLineClick}
              />
            );
          })}
        </div>
      ) : null}
    </section>
  );
});
