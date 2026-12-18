// 纯展示结构化 Diff 视图：旧/新双栏行号、按文件折叠与统计、可选行引用回调；单文件超 200 行自动虚拟滚动。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  DiffFileSection,
  DiffRow,
  type DiffLineClickInfo,
  type DiffSelectedRange,
} from "./DiffFileSection";
import { hasStructuredHeaders, parseUnifiedDiff } from "./diffParser";
import { useVirtualWindow } from "./useVirtualWindow";
import styles from "./DiffLines.module.css";

export type { DiffLineClickInfo, DiffSelectedRange } from "./DiffFileSection";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
const PANE_ROW_H = 19;
const CARD_ROW_H = 17;

function findScrollContainer(el: HTMLElement, selfScroll: boolean): HTMLElement {
  if (selfScroll) return el;
  let cur = el.parentElement;
  while (cur) {
    const oy = window.getComputedStyle(cur).overflowY;
    if (oy === "auto" || oy === "scroll") return cur;
    cur = cur.parentElement;
  }
  return el;
}

export const DiffLines = memo(function DiffLines(props: {
  diff: string;
  variant?: "card" | "pane";
  /** 当 raw diff 不含文件头时作为默认路径传入（用于选行引用与批注归属）。 */
  filePath?: string;
  collapsibleFiles?: boolean;
  defaultCollapsed?: boolean;
  selectable?: boolean;
  selectedRange?: DiffSelectedRange | null;
  onLineClick?: (info: DiffLineClickInfo) => void;
  onOpenFile?: (path: string) => void;
}) {
  const {
    diff,
    variant = "card",
    filePath = "",
    collapsibleFiles = true,
    defaultCollapsed = false,
    selectable = false,
    selectedRange = null,
    onLineClick,
    onOpenFile,
  } = props;

  const blocks = useMemo(() => parseUnifiedDiff(diff, filePath), [diff, filePath]);
  const showFileHeaders = collapsibleFiles && hasStructuredHeaders(blocks);
  const [collapsedMap, setCollapsedMap] = useState<Record<string, boolean>>({});

  useEffect(() => {
    if (!defaultCollapsed) {
      setCollapsedMap({});
      return;
    }
    const next: Record<string, boolean> = {};
    for (const b of blocks) next[b.key] = true;
    setCollapsedMap(next);
  }, [diff, defaultCollapsed, blocks]);

  const toggleFile = useCallback((key: string) => {
    setCollapsedMap((prev) => ({ ...prev, [key]: !prev[key] }));
  }, []);

  const allCollapsed = useMemo(
    () => blocks.length > 0 && blocks.every((b) => Boolean(collapsedMap[b.key])),
    [blocks, collapsedMap],
  );

  const toggleAll = useCallback(() => {
    if (allCollapsed) {
      setCollapsedMap({});
      return;
    }
    const next: Record<string, boolean> = {};
    for (const b of blocks) next[b.key] = true;
    setCollapsedMap(next);
  }, [allCollapsed, blocks]);

  // 单文件超长 patch 保持虚拟滚动，避免 256 KB（5000+ 行）首屏卡顿。
  const singleBlock = blocks.length === 1 ? blocks[0]! : null;
  const virtualCandidateLines = singleBlock ? singleBlock.lines : [];
  const rowHeight = variant === "pane" ? PANE_ROW_H : CARD_ROW_H;
  const rootRef = useRef<HTMLPreElement | null>(null);
  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: singleBlock && !collapsedMap[singleBlock.key] ? virtualCandidateLines.length : 0,
      rowHeight,
      threshold: VIRTUAL_THRESHOLD,
      overscan: OVERSCAN_LINES,
      resolveScroller: () =>
        rootRef.current ? findScrollContainer(rootRef.current, variant === "pane") : null,
      anchorRef: rootRef,
      resetKey: diff,
    });

  const cls = variant === "pane" ? `${styles.root} ${styles.pane}` : styles.root;

  if (blocks.length === 0) return null;

  if (singleBlock && virtualized && !collapsedMap[singleBlock.key]) {
    const rows = [];
    const s = Math.min(selectedRange?.startLine ?? -1, selectedRange?.endLine ?? -1);
    const e = Math.max(selectedRange?.startLine ?? -1, selectedRange?.endLine ?? -1);
    const rangeMatchesFile = selectedRange?.filePath === singleBlock.path;
    for (let i = start; i <= end; i += 1) {
      const line = singleBlock.lines[i];
      if (!line) continue;
      const selected =
        rangeMatchesFile &&
        line.targetLine !== null &&
        line.targetLine >= s &&
        line.targetLine <= e;
      rows.push(
        <DiffRow
          key={i}
          filePath={singleBlock.path}
          line={line}
          selectable={selectable}
          selected={selected}
          onLineClick={onLineClick}
        />,
      );
    }
    return (
      <pre ref={rootRef} className={cls}>
        {showFileHeaders ? (
          <div className={styles.fileHeader}>
            <button
              type="button"
              className={styles.fileToggle}
              aria-expanded={true}
              onClick={() => toggleFile(singleBlock.key)}
            >
              <span className={styles.fileName} title={singleBlock.path}>
                {singleBlock.path}
              </span>
            </button>
            <span className={styles.fileStats}>
              {singleBlock.added > 0 ? (
                <span className={styles.statAdd}>+{singleBlock.added}</span>
              ) : null}
              {singleBlock.removed > 0 ? (
                <span className={styles.statDel}>-{singleBlock.removed}</span>
              ) : null}
            </span>
            {onOpenFile && singleBlock.path && !singleBlock.path.startsWith("patch-") ? (
              <button
                type="button"
                className={styles.fileActionBtn}
                onClick={() => onOpenFile(singleBlock.path)}
              >
                打开文件
              </button>
            ) : null}
          </div>
        ) : null}
        <div className={styles.fileBody}>
          {topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
          {rows}
          {bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
        </div>
      </pre>
    );
  }

  return (
    <pre ref={rootRef} className={cls}>
      {showFileHeaders && blocks.length >= 2 ? (
        <div className={styles.toolbar}>
          <span className={styles.toolbarMeta}>共 {blocks.length} 个文件</span>
          <button type="button" className={styles.toolbarBtn} onClick={toggleAll}>
            {allCollapsed ? "全部展开" : "全部折叠"}
          </button>
        </div>
      ) : null}
      {blocks.map((block) => (
        <DiffFileSection
          key={block.key}
          block={block}
          collapsed={Boolean(collapsedMap[block.key])}
          showHeader={showFileHeaders}
          selectable={selectable}
          selectedRange={selectedRange}
          onToggle={toggleFile}
          onLineClick={onLineClick}
          onOpenFile={onOpenFile}
        />
      ))}
    </pre>
  );
});
