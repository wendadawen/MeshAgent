// 纯展示结构化 Diff 视图：语法高亮、行内词级差异、旧/新双栏行号、横滑贴左、左右对照虚拟滚动、Diff 内搜索与整文件展示。

import { MAX_SEARCH_LOAD_BYTES } from "../lib/utils";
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
  buildFilledSideBySideRows,
  displayText,
  fillWholeFile,
  type DiffDisplayItem,
  type ReadSource,
} from "./diffContext";
import {
  ANCHOR_COLLAPSE_EVENT,
  buildFlatDiffRows,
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
  DiffRow,
  isLineSelected,
  type DiffLineClickInfo,
  type DiffSelectedRange,
} from "./DiffFileSection";
import { hasStructuredHeaders, parseUnifiedDiff, type DiffFileBlock } from "./diffParser";
import { useDiffPaneSearch } from "./DiffSearchBar";
import { DiffSideBySide } from "./DiffSideBySide";
import { buildBlockDiffModel, type BlockDiffModel, type SideBySideRow } from "./diffWord";
import { InlineSearchBar } from "./InlineSearchBar";
import { detectCodeLanguage, useSyntaxLanguages } from "./syntax";
import { useDiffSource } from "./useDiffSource";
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
  /** 读取差异右侧那个版本的文件；给了就展示整个文件，补丁没带的行滚到哪读到哪。 */
  readSource?: ReadSource;
  /** 补丁超过上限被截断。 */
  truncated?: boolean;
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
    readSource,
    truncated = false,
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

  const paneHostRef = useRef<HTMLDivElement | null>(null);
  const rootRef = useRef<HTMLPreElement | null>(null);

  useEffect(() => setCollapsedMap({}), [blocks]);

  const {
    filling,
    total,
    size,
    text: source,
    showLines,
  } = useDiffSource(isPane && blocks.length === 1 ? blocks[0]! : null, readSource, truncated);

  const hideLeadingTopHunk = isPane && blocks.length === 1;
  const blockItems = useMemo<DiffDisplayItem[][]>(
    () =>
      blocks.map((block, bi) => {
        if (collapsedMap[block.key]) return [];
        const items = filling
          ? fillWholeFile(block, total)
          : block.lines.map((line, origIndex) => ({ line, origIndex }));
        return cleanDiffDisplayItems(items, hideLeadingTopHunk && bi === 0);
      }),
    [blocks, collapsedMap, filling, total, hideLeadingTopHunk],
  );

  const sideBySideBlocks = useMemo<SideBySideRow[][]>(() => {
    if (!isSplit) return [];
    return blocks.map((block, bi) => {
      const model = blockModels[bi];
      if (!model) return [];
      const items = blockItems[bi]!;
      return filling || items.length !== block.lines.length
        ? buildFilledSideBySideRows(items, model.wordDiffByIndex, block.key)
        : model.sideBySideRows;
    });
  }, [isSplit, blocks, blockItems, blockModels, filling]);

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
    source,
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

  // 露出来的行优先读；正在查找时把其余的也陆续读完，命中数才准，特别大的文件只查已读部分。
  const searching = search.searchOpen && search.query !== "";
  const searchAll = searching && (size ?? 0) <= MAX_SEARCH_LOAD_BYTES;
  const unread = useMemo(
    () =>
      searching &&
      filling &&
      (total === null ||
        Boolean(blockItems[0]?.some((it) => it.line.fill && !source.has(it.line.newLine!)))),
    [searching, filling, total, blockItems, source],
  );
  useEffect(() => {
    if (!filling) return;
    if (searchAll || (!isSplit && !useUnifiedLayout)) {
      showLines(blockItems[0]!.map((it) => it.line));
    } else if (!isSplit) {
      const rows = flatRows.slice(start, end + 1);
      showLines(rows.map((row) => (row.kind === "line" ? row.line : null)));
    }
  });

  useDiffAutoScrollFirstChange({
    enabled: isPane && blocks.length === 1,
    diffKey: `${diff}\0${isSplit ? "s" : "u"}\0${filling ? "f" : "n"}`,
    settled: !filling || total !== null,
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
            text={displayText(item.line, source)}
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
                    source={source}
                    onShowLines={showLines}
                    selectable={selectable}
                    selectedRange={selectedRange}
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
              source={source}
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
          truncated={search.truncated || unread}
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
