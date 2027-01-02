// 纯展示结构化 Diff 视图：语法高亮、行内词级差异、旧/新双栏行号、横滑贴左、左右对照虚拟滚动、Diff 内搜索与上下文展开。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
  type ReactNode,
} from "react";
import { useFontScale } from "./asyncHooks";
import {
  applyGapExpansion,
  buildExpandedSideBySideRows,
  expandBlockDisplayItems,
  type DiffDisplayItem,
  type DiffGapDescriptor,
  type ExpandDirection,
  type ExpandedSideBySideRow,
  type GapExpansionMap,
} from "./diffContext";
import {
  ANCHOR_COLLAPSE_EVENT,
  buildFlatDiffRows,
  buildFullGapExpansions,
  cleanDiffDisplayItems,
  dispatchScrollHint,
  findDiffScrollContainer,
  RELEASE_STICK_EVENT,
  useDiffAutoScrollFirstChange,
  type FlatDiffRow,
} from "./diffDisplay";
import {
  DiffFileHeader,
  DiffFileSection,
  DiffGapRow,
  DiffRow,
  isLineSelected,
  type DiffLineClickInfo,
  type DiffSelectedRange,
} from "./DiffFileSection";
import { hasStructuredHeaders, parseUnifiedDiff, type DiffFileBlock } from "./diffParser";
import { useDiffPaneSearch } from "./DiffSearchBar";
import { DiffSideBySide } from "./DiffSideBySide";
import { buildBlockDiffModel, type BlockDiffModel } from "./diffWord";
import { InlineSearchBar } from "./InlineSearchBar";
import { detectCodeLanguage, useSyntaxLanguages } from "./syntax";
import { useVirtualWindow } from "./useVirtualWindow";
import syntaxStyles from "./syntax.module.css";
import searchStyles from "./SearchControls.module.css";
import styles from "./DiffLines.module.css";

export type { DiffLineClickInfo } from "./DiffFileSection";

const VIRTUAL_THRESHOLD = 200;
const OVERSCAN_LINES = 40;
const PANE_ROW_H = 19;
const CARD_ROW_H = 17;
const HEADER_ROW_H = 32;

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
  layout?: "unified" | "split";
  /** 可选完整源码行（用于 Diff Hunk 按需或全量展开上下文）。 */
  sourceLines?: readonly string[] | null;
  /** 已知源码行时是否默认一次性展开全部上下文为完整文件视图。 */
  autoExpandAll?: boolean;
  /** 可选懒加载源码行回调（超大文件回退标准上下文时首次点击展开才触发）。 */
  loadSourceLines?: () => Promise<string[] | null>;
  /** 可选受控 Diff 内搜索条开关（仅 variant="pane" 生效）。 */
  searchOpen?: boolean;
  onSearchOpenChange?: (open: boolean) => void;
  searchFocusTick?: number;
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
    layout = "unified",
    sourceLines = null,
    autoExpandAll = false,
    loadSourceLines,
    searchOpen: controlledSearchOpen,
    onSearchOpenChange,
    searchFocusTick = 0,
    onLineClick,
    onOpenFile,
  } = props;

  const isPane = variant === "pane";
  const blocks = useMemo(
    () => parsedBlocks ?? parseUnifiedDiff(diff, filePath),
    [parsedBlocks, diff, filePath],
  );
  const blockLangs = useMemo(() => {
    const seen = new Set<string>();
    for (const b of blocks) {
      const lang = detectCodeLanguage(b.path || filePath);
      if (lang) seen.add(lang);
    }
    return seen.size > 0 ? [...seen] : [];
  }, [blocks, filePath]);
  useSyntaxLanguages(blockLangs);

  const hasBlocks = blocks.length > 0;
  const showFileHeaders = collapsibleFiles && hasStructuredHeaders(blocks);
  const isSplit = isPane && layout === "split";
  const [collapsedMap, setCollapsedMap] = useState<Record<string, boolean>>({});
  const collapsedRef = useRef(collapsedMap);
  collapsedRef.current = collapsedMap;

  // 惰性按块缓存词级差异与分栏模型：跳过折叠块，且 unified 模式不分配 sideBySideRows。
  const modelCacheRef = useRef(
    new WeakMap<DiffFileBlock, { unified?: BlockDiffModel; split?: BlockDiffModel }>(),
  );
  const blockModels = useMemo<(BlockDiffModel | null)[]>(() => {
    const cache = modelCacheRef.current;
    return blocks.map((block) => {
      if (collapsedMap[block.key]) return null;
      let slot = cache.get(block);
      if (!slot) {
        slot = {};
        cache.set(block, slot);
      }
      if (isSplit) {
        return (slot.split ??= buildBlockDiffModel(block.lines, block.key, true));
      }
      return (slot.unified ??= slot.split ?? buildBlockDiffModel(block.lines, block.key, false));
    });
  }, [blocks, collapsedMap, isSplit]);

  // 上下文按需展开状态（按 blocks 切换重置，首次点击才懒加载源码）
  const [expansions, setExpansions] = useState<GapExpansionMap>({});
  const [loadedSource, setLoadedSource] = useState<string[] | null>(null);
  const [loadingGapId, setLoadingGapId] = useState<string | null>(null);
  const sourceGenRef = useRef(0);
  const sourcePromiseRef = useRef<Promise<string[] | null> | null>(null);
  const paneHostRef = useRef<HTMLDivElement | null>(null);
  const rootRef = useRef<HTMLPreElement | null>(null);

  useEffect(() => {
    setCollapsedMap({});
    sourceGenRef.current += 1;
    sourcePromiseRef.current = null;
    setExpansions({});
    setLoadedSource(null);
    setLoadingGapId(null);
  }, [blocks]);

  const effectiveSourceLines = sourceLines ?? loadedSource;
  const allowContextExpand =
    isPane && blocks.length === 1 && (effectiveSourceLines !== null || Boolean(loadSourceLines));
  const fullExpansions = useMemo(
    () =>
      autoExpandAll && allowContextExpand && effectiveSourceLines && blocks[0]
        ? buildFullGapExpansions(blocks[0], effectiveSourceLines)
        : null,
    [autoExpandAll, allowContextExpand, effectiveSourceLines, blocks],
  );
  const effectiveExpansions = fullExpansions ?? expansions;

  useEffect(() => {
    if (
      !autoExpandAll ||
      !allowContextExpand ||
      effectiveSourceLines !== null ||
      !loadSourceLines
    ) {
      return;
    }
    const block = blocks[0];
    if (!block) return;
    if (!expandBlockDisplayItems(block, null, {}, true).some((it) => it.kind === "gap")) return;
    const gen = sourceGenRef.current;
    const pending =
      sourcePromiseRef.current ??
      (sourcePromiseRef.current = Promise.resolve()
        .then(() => loadSourceLines())
        .catch(() => null));
    void pending.then((lines) => {
      if (sourceGenRef.current !== gen) return;
      if (!Array.isArray(lines)) {
        sourcePromiseRef.current = null;
        return;
      }
      setLoadedSource(lines);
    });
  }, [autoExpandAll, allowContextExpand, effectiveSourceLines, loadSourceLines, blocks]);

  const handleExpandGap = useCallback(
    (gap: DiffGapDescriptor, direction: ExpandDirection) => {
      if (effectiveSourceLines !== null) {
        setExpansions((prev) => applyGapExpansion(prev, gap, direction));
        return;
      }
      if (!loadSourceLines) return;
      const gen = sourceGenRef.current;
      setLoadingGapId(gap.id);
      const pending =
        sourcePromiseRef.current ??
        (sourcePromiseRef.current = Promise.resolve()
          .then(() => loadSourceLines())
          .catch(() => null));
      void pending.then((lines) => {
        if (sourceGenRef.current !== gen) return;
        setLoadingGapId((cur) => (cur === gap.id ? null : cur));
        if (!Array.isArray(lines)) {
          // 临时读取失败时仅清空在途缓存，保持展开按钮可点击重试而非永久禁用。
          sourcePromiseRef.current = null;
          return;
        }
        setLoadedSource(lines);
        setExpansions((prev) => applyGapExpansion(prev, gap, direction));
      });
    },
    [effectiveSourceLines, loadSourceLines],
  );

  const hideLeadingTopHunk = isPane && blocks.length === 1;
  const blockItems = useMemo<DiffDisplayItem[][]>(
    () =>
      blocks.map((block, bi) => {
        if (collapsedMap[block.key]) return [];
        const expanded = expandBlockDisplayItems(
          block,
          effectiveSourceLines,
          effectiveExpansions,
          allowContextExpand && bi === 0,
        );
        return cleanDiffDisplayItems(expanded, hideLeadingTopHunk && bi === 0);
      }),
    [
      blocks,
      collapsedMap,
      effectiveSourceLines,
      effectiveExpansions,
      allowContextExpand,
      hideLeadingTopHunk,
    ],
  );

  const sideBySideBlocks = useMemo<ExpandedSideBySideRow[][]>(() => {
    if (!isSplit) return [];
    return blocks.map((block, bi) => {
      const model = blockModels[bi];
      if (!model) return [];
      const items = blockItems[bi]!;
      const changed =
        items.length !== block.lines.length || items.some((it) => it.kind === "gap" || it.expanded);
      return changed
        ? buildExpandedSideBySideRows(items, model.wordDiffByIndex, block.key)
        : model.sideBySideRows;
    });
  }, [isSplit, blocks, blockItems, blockModels]);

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

  const totalUncollapsedRows = useMemo(
    () =>
      blocks.reduce((acc, block, bi) => {
        const len = collapsedMap[block.key] ? block.lines.length : (blockItems[bi]?.length ?? 0);
        return acc + (showFileHeaders ? 1 : 0) + len;
      }, 0),
    [blocks, blockItems, collapsedMap, showFileHeaders],
  );
  const useUnifiedLayout = !isSplit && totalUncollapsedRows > VIRTUAL_THRESHOLD;

  const flatRows = useMemo<FlatDiffRow[]>(
    () =>
      useUnifiedLayout
        ? buildFlatDiffRows(blocks, blockModels, blockItems, showFileHeaders, collapsedMap)
        : [],
    [useUnifiedLayout, blocks, blockModels, blockItems, showFileHeaders, collapsedMap],
  );

  const fontScale = useFontScale();
  const rowHeight = Math.round((isPane ? PANE_ROW_H : CARD_ROW_H) * fontScale);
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

  useLayoutEffect(() => {
    if (!hasBlocks) return;
    rootRef.current?.style.setProperty("--diff-row-h", `${rowHeight}px`);
    rootRef.current?.style.setProperty("--diff-header-h", `${headerHeight}px`);
  }, [rowHeight, headerHeight, hasBlocks]);

  const resolveDiffScroller = useCallback(
    () => (rootRef.current ? findDiffScrollContainer(rootRef.current, isPane) : null),
    [isPane],
  );

  const { start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } = useVirtualWindow({
    count: flatRows.length,
    rowHeight,
    offsets,
    threshold: VIRTUAL_THRESHOLD,
    overscan: OVERSCAN_LINES,
    resolveScroller: resolveDiffScroller,
    anchorRef: rootRef,
    resetKey: diff,
  });

  const search = useDiffPaneSearch({
    enabled: isPane,
    hasBlocks,
    isSplit,
    useUnifiedLayout,
    blocks,
    blockItems,
    sideBySideBlocks,
    flatRows,
    collapsedMap,
    offsets,
    rowHeight,
    headerHeight,
    showFileHeaders,
    controlledOpen: controlledSearchOpen,
    onOpenChange: onSearchOpenChange,
    externalFocusTick: searchFocusTick,
    paneHostRef,
    scrollerRef: rootRef,
  });

  useDiffAutoScrollFirstChange({
    enabled: isPane && blocks.length === 1,
    diffKey: `${diff}\0${isSplit ? "s" : "u"}\0${fullExpansions ? "f" : "n"}`,
    isSplit,
    useUnifiedLayout,
    searchOpen: search.searchOpen,
    flatRows,
    singleItems: blockItems[0],
    singleSplitRows: sideBySideBlocks[0],
    offsets,
    rowHeight,
    scrollerRef: rootRef,
  });

  const isFlatPane = isPane && !showFileHeaders && blocks.length === 1;
  const cls = [
    styles.root,
    syntaxStyles.syntax,
    isPane ? styles.pane : styles.card,
    isFlatPane ? styles.paneFlat : "",
  ]
    .filter(Boolean)
    .join(" ");

  if (!hasBlocks) return null;

  const showFileToggle = showFileHeaders && blocks.length >= 2;
  const toolbar = showFileToggle ? (
    <div className={styles.toolbar}>
      <span className={styles.toolbarMeta}>共 {blocks.length} 个文件</span>
      <div className={styles.toolbarActions}>
        <button type="button" className={styles.toolbarBtn} onClick={toggleAll}>
          {allCollapsed ? "全部展开" : "全部折叠"}
        </button>
      </div>
    </div>
  ) : null;

  let content: ReactNode;
  if (useUnifiedLayout) {
    const rows: ReactNode[] = [];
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
      } else if (item.kind === "gap") {
        rows.push(
          <DiffGapRow
            key={item.key}
            gap={item.gap}
            sticky
            loading={loadingGapId === item.gap.id}
            onExpand={handleExpandGap}
          />,
        );
      } else {
        rows.push(
          <DiffRow
            key={item.key}
            rowKey={item.key}
            filePath={item.filePath}
            line={item.line}
            wordSegments={item.wordSegments}
            searchRanges={search.matchesByRow?.get(item.key)}
            activeMatchIndex={search.activeRowKey === item.key ? search.activeMatchIndex : -1}
            expanded={item.expanded}
            selectable={selectable}
            selected={isLineSelected(item.filePath, item.line, selectedRange)}
            keyPrefix={item.key}
            onLineClick={onLineClick}
          />,
        );
      }
    }
    content = (
      <pre ref={rootRef} className={cls} data-view-scroll={isPane ? "" : undefined}>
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
  } else {
    content = (
      <pre ref={rootRef} className={cls} data-view-scroll={isPane ? "" : undefined}>
        {toolbar}
        {blocks.map((block, bi) => {
          const collapsed = Boolean(collapsedMap[block.key]);
          const model = blockModels[bi];
          const items = blockItems[bi]!;
          if (isSplit) {
            const allRows = sideBySideBlocks[bi] ?? [];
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
                    rows={allRows}
                    rowHeight={rowHeight}
                    resolveScroller={resolveDiffScroller}
                    searchRangeMap={search.matchesByRow}
                    activeRowKey={search.activeRowKey}
                    activeMirrorRowKey={search.activeMirrorRowKey}
                    activeMatchIndex={search.activeMatchIndex}
                    loadingGapId={loadingGapId}
                    selectable={selectable}
                    selectedRange={selectedRange}
                    onExpandGap={allowContextExpand && bi === 0 ? handleExpandGap : undefined}
                    onLineClick={onLineClick}
                  />
                ) : null}
              </section>
            );
          }

          return (
            <DiffFileSection
              key={block.key}
              block={block}
              items={items}
              wordDiffByIndex={model?.wordDiffByIndex}
              searchRangeMap={search.matchesByRow}
              activeRowKey={search.activeRowKey}
              activeMatchIndex={search.activeMatchIndex}
              loadingGapId={loadingGapId}
              collapsed={collapsed}
              showHeader={showFileHeaders}
              selectable={selectable}
              selectedRange={selectedRange}
              onToggle={toggleFile}
              onExpandGap={allowContextExpand && bi === 0 ? handleExpandGap : undefined}
              onLineClick={onLineClick}
              onOpenFile={onOpenFile}
            />
          );
        })}
      </pre>
    );
  }

  if (!isPane) return content;

  return (
    <div ref={paneHostRef} className={searchStyles.paneHost} tabIndex={-1}>
      {search.searchOpen ? (
        <InlineSearchBar
          floating
          arrowNav
          preserveSpaces
          clearable
          query={search.query}
          total={search.total}
          truncated={search.truncated}
          activeIndex={search.activeIndex}
          focusTick={search.focusTick}
          placeholder="查找 Diff…"
          inputAriaLabel="在 Diff 内查找"
          barAriaLabel="Diff 内搜索"
          prevTitle="上一处（Shift+Enter / ↑）"
          nextTitle="下一处（Enter / ↓）"
          closeTitle="关闭搜索（Esc）"
          prevAriaLabel="上一处匹配"
          nextAriaLabel="下一处匹配"
          closeAriaLabel="关闭搜索"
          clearAriaLabel="清空搜索"
          onChange={search.setQuery}
          onPrev={() => search.stepSearch(-1)}
          onNext={() => search.stepSearch(1)}
          onClose={search.closeSearch}
        />
      ) : null}
      {content}
    </div>
  );
});
