// 纯展示结构化 Diff 视图：语法高亮、行内词级差异、旧/新双栏行号、自动换行、横滑贴左与宽屏左右对照。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
} from "react";
import { useFontScale } from "./asyncHooks";
import {
  DiffFileHeader,
  DiffFileSection,
  DiffRow,
  isLineSelected,
  type DiffLineClickInfo,
  type DiffSelectedRange,
} from "./DiffFileSection";
import {
  hasStructuredHeaders,
  parseUnifiedDiff,
  type DiffFileBlock,
  type ParsedDiffLine,
} from "./diffParser";
import { DiffSideBySide } from "./DiffSideBySide";
import { buildBlockDiffModel, type WordDiffSegment } from "./diffWord";
import { useVirtualWindow } from "./useVirtualWindow";
import syntaxStyles from "./syntax.module.css";
import styles from "./DiffLines.module.css";

export type { DiffLineClickInfo } from "./DiffFileSection";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
const WRAP_BATCH_SIZE = 400;
const PANE_ROW_H = 19;
const CARD_ROW_H = 17;
const HEADER_ROW_H = 32;
/** 纯展示层通过 DOM 冒泡通知上层对话滚动容器，避免引入 views/state 反向依赖。 */
const RELEASE_STICK_EVENT = "mesh:release-stick";
const ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";

function dispatchScrollHint(
  type: typeof RELEASE_STICK_EVENT | typeof ANCHOR_COLLAPSE_EVENT,
  trigger: EventTarget | null,
  container?: HTMLElement | null,
) {
  if (trigger instanceof HTMLElement) {
    trigger.dispatchEvent(
      new CustomEvent(type, {
        bubbles: true,
        detail: { trigger, container: container ?? null },
      }),
    );
  }
}

type FlatDiffRow =
  | { kind: "header"; key: string; block: DiffFileBlock }
  | {
      kind: "line";
      key: string;
      filePath: string;
      line: ParsedDiffLine;
      wordSegments?: readonly WordDiffSegment[];
    };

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
  /** 可选预解析块（供 ToolCard 复用，避免重复执行 parseUnifiedDiff）。 */
  parsedBlocks?: DiffFileBlock[];
  variant?: "card" | "pane";
  /** 当 raw diff 不含文件头时作为默认路径传入（用于选行引用与批注归属）。 */
  filePath?: string;
  collapsibleFiles?: boolean;
  selectable?: boolean;
  selectedRange?: DiffSelectedRange | null;
  wordWrap?: boolean;
  layout?: "unified" | "split";
  onToggleWrap?: () => void;
  onToggleLayout?: () => void;
  canSplit?: boolean;
  onLineClick?: (info: DiffLineClickInfo) => void;
  onOpenFile?: (path: string) => void;
}) {
  const {
    diff,
    parsedBlocks,
    variant = "card",
    filePath = "",
    collapsibleFiles = true,
    selectable = false,
    selectedRange = null,
    wordWrap = false,
    layout = "unified",
    onToggleWrap,
    onToggleLayout,
    canSplit = true,
    onLineClick,
    onOpenFile,
  } = props;

  const blocks = useMemo(
    () => parsedBlocks ?? parseUnifiedDiff(diff, filePath),
    [parsedBlocks, diff, filePath],
  );
  const blockModels = useMemo(
    () => blocks.map((block) => buildBlockDiffModel(block.lines, block.key)),
    [blocks],
  );

  const hasBlocks = blocks.length > 0;
  const showFileHeaders = collapsibleFiles && hasStructuredHeaders(blocks);
  const isSplit = variant === "pane" && layout === "split";
  const [collapsedMap, setCollapsedMap] = useState<Record<string, boolean>>({});
  const [wrapLimit, setWrapLimit] = useState(WRAP_BATCH_SIZE);
  const collapsedRef = useRef(collapsedMap);
  collapsedRef.current = collapsedMap;

  useEffect(() => {
    setCollapsedMap({});
    setWrapLimit(WRAP_BATCH_SIZE);
  }, [blocks]);

  const toggleFile = useCallback(
    (key: string) => {
      const wasCollapsed = Boolean(collapsedRef.current[key]);
      const root = rootRef.current;
      const block = blocks.find((b) => b.key === key);
      const section =
        root && block
          ? (Array.from(root.querySelectorAll<HTMLElement>("[data-diff-file]")).find(
              (el) => el.dataset.diffFile === block.path,
            ) ?? root)
          : root;
      const trigger =
        (document.activeElement instanceof HTMLElement && root?.contains(document.activeElement)
          ? document.activeElement
          : section?.querySelector<HTMLElement>("button")) ??
        section ??
        root;
      if (trigger) {
        dispatchScrollHint(
          wasCollapsed ? RELEASE_STICK_EVENT : ANCHOR_COLLAPSE_EVENT,
          trigger,
          section,
        );
      }
      setCollapsedMap((prev) => ({ ...prev, [key]: !prev[key] }));
    },
    [blocks],
  );

  const allCollapsed = useMemo(
    () => blocks.length > 0 && blocks.every((b) => Boolean(collapsedMap[b.key])),
    [blocks, collapsedMap],
  );

  const toggleAll = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      dispatchScrollHint(
        allCollapsed ? RELEASE_STICK_EVENT : ANCHOR_COLLAPSE_EVENT,
        e.currentTarget,
        rootRef.current,
      );
      if (allCollapsed) {
        setCollapsedMap({});
        return;
      }
      const next: Record<string, boolean> = {};
      for (const b of blocks) next[b.key] = true;
      setCollapsedMap(next);
    },
    [allCollapsed, blocks],
  );

  // 按未折叠总行数决定是否启用统一虚拟化布局；自动换行或左右分栏不使用固定行高虚拟定位。
  const totalUncollapsedRows = useMemo(
    () => blocks.reduce((acc, b) => acc + (showFileHeaders ? 1 : 0) + b.lines.length, 0),
    [blocks, showFileHeaders],
  );
  const useUnifiedLayout = !wordWrap && !isSplit && totalUncollapsedRows > VIRTUAL_THRESHOLD;

  const flatRows = useMemo<FlatDiffRow[]>(() => {
    if (!useUnifiedLayout) return [];
    const out: FlatDiffRow[] = [];
    for (let bi = 0; bi < blocks.length; bi += 1) {
      const block = blocks[bi]!;
      const model = blockModels[bi];
      if (showFileHeaders) {
        out.push({ kind: "header", key: `h:${block.key}`, block });
      }
      if (!collapsedMap[block.key]) {
        for (let i = 0; i < block.lines.length; i += 1) {
          out.push({
            kind: "line",
            key: `l:${block.key}:${i}`,
            filePath: block.path,
            line: block.lines[i]!,
            wordSegments: model?.wordDiffByIndex.get(i),
          });
        }
      }
    }
    return out;
  }, [useUnifiedLayout, blocks, blockModels, showFileHeaders, collapsedMap]);

  const fontScale = useFontScale();
  const rowHeight = Math.round((variant === "pane" ? PANE_ROW_H : CARD_ROW_H) * fontScale);
  const headerHeight = Math.round(HEADER_ROW_H * fontScale);
  const offsets = useMemo<number[] | undefined>(() => {
    if (!useUnifiedLayout || flatRows.length === 0) return undefined;
    const table = new Array<number>(flatRows.length + 1);
    let acc = 0;
    table[0] = 0;
    for (let i = 0; i < flatRows.length; i += 1) {
      acc += flatRows[i]!.kind === "header" ? headerHeight : rowHeight;
      table[i + 1] = acc;
    }
    return table;
  }, [useUnifiedLayout, flatRows, headerHeight, rowHeight]);

  const rootRef = useRef<HTMLPreElement | null>(null);
  useLayoutEffect(() => {
    if (!hasBlocks) return;
    rootRef.current?.style.setProperty("--diff-row-h", `${rowHeight}px`);
    rootRef.current?.style.setProperty("--diff-header-h", `${headerHeight}px`);
  }, [rowHeight, headerHeight, hasBlocks]);

  const { start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } = useVirtualWindow({
    count: flatRows.length,
    rowHeight,
    offsets,
    threshold: VIRTUAL_THRESHOLD,
    overscan: OVERSCAN_LINES,
    resolveScroller: () =>
      rootRef.current ? findScrollContainer(rootRef.current, variant === "pane") : null,
    anchorRef: rootRef,
    resetKey: diff,
  });

  const cls = [styles.root, syntaxStyles.syntax, variant === "pane" ? styles.pane : ""]
    .filter(Boolean)
    .join(" ");

  if (!hasBlocks) return null;

  const showFileToggle = showFileHeaders && blocks.length >= 2;
  const showWrapToggle = Boolean(onToggleWrap);
  const showSplitToggle = variant === "pane" && Boolean(onToggleLayout) && canSplit;

  const toolbar =
    showFileToggle || showWrapToggle || showSplitToggle ? (
      <div className={styles.toolbar}>
        <span className={styles.toolbarMeta}>
          {showFileToggle ? `共 ${blocks.length} 个文件` : ""}
        </span>
        <div className={styles.toolbarActions}>
          {showWrapToggle ? (
            <button
              type="button"
              className={
                wordWrap ? `${styles.toolbarBtn} ${styles.toolbarBtnActive}` : styles.toolbarBtn
              }
              aria-pressed={wordWrap}
              onClick={onToggleWrap}
            >
              自动换行
            </button>
          ) : null}
          {showSplitToggle ? (
            <button
              type="button"
              className={
                isSplit ? `${styles.toolbarBtn} ${styles.toolbarBtnActive}` : styles.toolbarBtn
              }
              aria-pressed={isSplit}
              onClick={onToggleLayout}
            >
              {isSplit ? "单栏视图" : "左右对照"}
            </button>
          ) : null}
          {showFileToggle ? (
            <button type="button" className={styles.toolbarBtn} onClick={toggleAll}>
              {allCollapsed ? "全部展开" : "全部折叠"}
            </button>
          ) : null}
        </div>
      </div>
    ) : null;

  if (useUnifiedLayout) {
    const rows = [];
    for (let i = start; i <= end; i += 1) {
      const item = flatRows[i];
      if (!item) continue;
      if (item.kind === "header") {
        rows.push(
          <div key={item.key} className={styles.virtualHeaderWrap} data-diff-file={item.block.path}>
            <DiffFileHeader
              block={item.block}
              collapsed={Boolean(collapsedMap[item.block.key])}
              onToggle={toggleFile}
              onOpenFile={onOpenFile}
            />
          </div>,
        );
      } else {
        rows.push(
          <DiffRow
            key={item.key}
            filePath={item.filePath}
            line={item.line}
            wordSegments={item.wordSegments}
            selectable={selectable}
            selected={isLineSelected(item.filePath, item.line, selectedRange)}
            keyPrefix={item.key}
            onLineClick={onLineClick}
          />,
        );
      }
    }
    return (
      <pre ref={rootRef} className={cls}>
        {toolbar}
        <section
          className={styles.fileSection}
          data-diff-file={blocks.length === 1 && !showFileHeaders ? blocks[0]!.path : undefined}
        >
          <div className={styles.fileBody}>
            {topPx > 0 ? <div ref={topSpacerRef} aria-hidden="true" /> : null}
            {rows}
            {bottomPx > 0 ? <div ref={bottomSpacerRef} aria-hidden="true" /> : null}
          </div>
        </section>
      </pre>
    );
  }

  let remainingWrap = wordWrap ? wrapLimit : Number.POSITIVE_INFINITY;
  let totalRemainingLines = 0;

  return (
    <pre ref={rootRef} className={cls}>
      {toolbar}
      {blocks.map((block, bi) => {
        const collapsed = Boolean(collapsedMap[block.key]);
        const model = blockModels[bi]!;
        if (isSplit) {
          const allRows = model.sideBySideRows;
          const visibleRows =
            !collapsed && wordWrap && allRows.length > remainingWrap
              ? allRows.slice(0, Math.max(0, remainingWrap))
              : allRows;
          if (!collapsed && wordWrap) {
            totalRemainingLines += Math.max(0, allRows.length - visibleRows.length);
            remainingWrap = Math.max(0, remainingWrap - visibleRows.length);
          }
          return (
            <section key={block.key} className={styles.fileSection} data-diff-file={block.path}>
              {showFileHeaders ? (
                <DiffFileHeader
                  block={block}
                  collapsed={collapsed}
                  onToggle={toggleFile}
                  onOpenFile={onOpenFile}
                />
              ) : null}
              {!collapsed ? (
                <DiffSideBySide
                  filePath={block.path}
                  rows={visibleRows}
                  wordWrap={wordWrap}
                  selectable={selectable}
                  selectedRange={selectedRange}
                  onLineClick={onLineClick}
                />
              ) : null}
            </section>
          );
        }

        const blockLimit =
          !collapsed && wordWrap && block.lines.length > remainingWrap
            ? Math.max(0, remainingWrap)
            : block.lines.length;
        if (!collapsed && wordWrap) {
          totalRemainingLines += Math.max(0, block.lines.length - blockLimit);
          remainingWrap = Math.max(0, remainingWrap - blockLimit);
        }

        return (
          <DiffFileSection
            key={block.key}
            block={block}
            wordDiffByIndex={model.wordDiffByIndex}
            wordWrap={wordWrap}
            maxLines={wordWrap ? blockLimit : undefined}
            collapsed={collapsed}
            showHeader={showFileHeaders}
            selectable={selectable}
            selectedRange={selectedRange}
            onToggle={toggleFile}
            onLineClick={onLineClick}
            onOpenFile={onOpenFile}
          />
        );
      })}
      {wordWrap && totalRemainingLines > 0 ? (
        <button
          type="button"
          className={styles.loadMoreBtn}
          onClick={() => setWrapLimit((prev) => prev + WRAP_BATCH_SIZE)}
        >
          继续加载后续 {Math.min(WRAP_BATCH_SIZE, totalRemainingLines)} 行（剩余{" "}
          {totalRemainingLines} 行）
        </button>
      ) : null}
    </pre>
  );
});
