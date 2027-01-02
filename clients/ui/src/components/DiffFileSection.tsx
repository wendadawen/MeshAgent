// 纯展示 Diff 文件折叠区块：含文件头（+added/-removed 统计、折叠/展开、跳原文件）与旧/新双栏行号、语法高亮、词级差异及选行回调。

import { memo, type MouseEvent } from "react";
import {
  applySearchHighlight,
  displayText,
  type DiffDisplayItem,
  type LineSearchRange,
  type SourceText,
} from "./diffContext";
import { highlightDiffLine } from "./diffHighlight";
import { splitDiffLinePrefix, type WordDiffSegment } from "./diffWord";
import { Icon } from "./Icon";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import searchStyles from "./SearchControls.module.css";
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

export const DiffRow = memo(function DiffRow(props: {
  filePath: string;
  line: ParsedDiffLine;
  wordSegments?: readonly WordDiffSegment[] | null;
  searchRanges?: readonly LineSearchRange[];
  activeMatchIndex?: number;
  /** 占位行读到的正文。 */
  text?: string;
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
    activeMatchIndex,
    text = line.text,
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
      text,
      shiftKey: e.shiftKey,
    });
  };

  const isCodeLine = line.kind === "add" || line.kind === "del" || line.kind === "ctx";
  const { prefix, content } = isCodeLine
    ? splitDiffLinePrefix(line, text)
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
          activeMatchIndex,
        )
      : highlighted;

  return (
    <div
      className={rowClass(line, selected, clickable)}
      data-diff-kind={line.kind}
      data-diff-row-key={rowKey}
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
  activeRowKey?: string | null;
  activeMatchIndex?: number;
  source?: SourceText;
  collapsed: boolean;
  showHeader: boolean;
  selectable: boolean;
  selectedRange?: DiffSelectedRange | null;
  onToggle: (key: string) => void;
  onLineClick?: (info: DiffLineClickInfo) => void;
  onOpenFile?: (path: string) => void;
}) {
  const {
    block,
    items,
    wordDiffByIndex,
    searchRangeMap,
    activeRowKey,
    activeMatchIndex,
    source,
    collapsed,
    showHeader,
    selectable,
    selectedRange,
    onToggle,
    onLineClick,
    onOpenFile,
  } = props;

  const sourceItems: readonly DiffDisplayItem[] =
    items ?? block.lines.map((line, origIndex) => ({ line, origIndex }));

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
        <div className={styles.fileBody}>
          {sourceItems.map((item, idx) => {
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
                activeMatchIndex={activeRowKey === rowKey ? activeMatchIndex : -1}
                text={displayText(item.line, source)}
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
