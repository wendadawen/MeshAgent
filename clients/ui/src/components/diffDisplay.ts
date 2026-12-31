// Diff 展示净化、自动全文件展开与首次打开自动定位到首处改动行辅助模块。

import { useEffect, useLayoutEffect, useRef, type RefObject } from "react";
import { observeElementResize } from "./asyncHooks";
import type {
  DiffDisplayItem,
  DiffGapDescriptor,
  ExpandedSideBySideRow,
  GapExpansionMap,
} from "./diffContext";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import type { BlockDiffModel, WordDiffSegment } from "./diffWord";

/** 纯展示层通过 DOM 冒泡通知上层对话滚动容器，避免引入 views/state 反向依赖。 */
export const RELEASE_STICK_EVENT = "mesh:release-stick";
export const ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";

export function dispatchScrollHint(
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

export type FlatDiffRow =
  | { kind: "header"; key: string; block: DiffFileBlock }
  | { kind: "gap"; key: string; gap: DiffGapDescriptor }
  | {
      kind: "line";
      key: string;
      filePath: string;
      line: ParsedDiffLine;
      expanded?: boolean;
      wordSegments?: readonly WordDiffSegment[];
    };

export function findDiffScrollContainer(el: HTMLElement, selfScroll: boolean): HTMLElement {
  if (selfScroll) return el;
  let cur = el.parentElement;
  while (cur) {
    const oy = window.getComputedStyle(cur).overflowY;
    if (oy === "auto" || oy === "scroll") return cur;
    cur = cur.parentElement;
  }
  return el;
}

export function buildFlatDiffRows(
  blocks: readonly DiffFileBlock[],
  blockModels: readonly BlockDiffModel[],
  blockItems: readonly (readonly DiffDisplayItem[])[],
  showFileHeaders: boolean,
  collapsedMap: Readonly<Record<string, boolean>>,
): FlatDiffRow[] {
  const out: FlatDiffRow[] = [];
  for (let bi = 0; bi < blocks.length; bi += 1) {
    const block = blocks[bi]!;
    const model = blockModels[bi];
    const items = blockItems[bi]!;
    if (showFileHeaders) out.push({ kind: "header", key: `h:${block.key}`, block });
    if (collapsedMap[block.key]) continue;
    for (let i = 0; i < items.length; i += 1) {
      const item = items[i]!;
      if (item.kind === "gap") {
        out.push({ kind: "gap", key: item.gap.id, gap: item.gap });
      } else {
        out.push({
          kind: "line",
          key: `l:${block.key}:${i}`,
          filePath: block.path,
          line: item.line,
          expanded: item.expanded,
          wordSegments:
            item.origIndex !== undefined ? model?.wordDiffByIndex.get(item.origIndex) : undefined,
        });
      }
    }
  }
  return out;
}

const TOP_FULL_HUNK_RE = /^@@\s+-(0|1)(?:,\d+)?\s+\+(0|1)(?:,\d+)?\s+@@/;
const STD_HUNK_RE = /^@@\s+-(\d+)(?:,(\d+))?\s+\+(\d+)(?:,(\d+))?\s+@@/;

/** 识别应从阅读界面隐藏的 Git 内部管道元信息行（如 `index 7038add..e667bbb 100644`、`new file mode` 等）。 */
export function isPlumbingMetaLine(line: ParsedDiffLine, hasHunks: boolean): boolean {
  if (line.kind !== "meta") return false;
  const t = line.text;
  if (
    t.startsWith("index ") ||
    t.startsWith("new file ") ||
    t.startsWith("deleted file ") ||
    t.startsWith("similarity index ") ||
    t.startsWith("dissimilarity index ")
  ) {
    return true;
  }
  // 存在正文改动块时隐藏权限位元数据；纯 chmod 提交（无 hunk）仍保留以便用户看清变更内容。
  if (hasHunks && (t.startsWith("old mode ") || t.startsWith("new mode "))) {
    return true;
  }
  return false;
}

/** 过滤 Git 内部哈希/模式元信息，并在单文件完整视图中移除冗余的首行 `@@ -1,... +1,... @@` 标记。 */
export function cleanDiffDisplayItems(
  items: readonly DiffDisplayItem[],
  hideLeadingTopHunk: boolean,
): DiffDisplayItem[] {
  let hasHunks = false;
  let sawGapBeforeFirstHunk = false;
  let firstHunkIdx = -1;
  for (let i = 0; i < items.length; i += 1) {
    const it = items[i]!;
    if (it.kind === "gap") {
      if (firstHunkIdx === -1) sawGapBeforeFirstHunk = true;
      continue;
    }
    if (it.line.kind === "hunk") {
      hasHunks = true;
      if (firstHunkIdx === -1) firstHunkIdx = i;
    }
  }
  const firstHunkItem = firstHunkIdx >= 0 ? items[firstHunkIdx] : undefined;
  const dropFirstHunk =
    hideLeadingTopHunk &&
    !sawGapBeforeFirstHunk &&
    firstHunkItem?.kind === "line" &&
    TOP_FULL_HUNK_RE.test(firstHunkItem.line.text);

  let changed = dropFirstHunk;
  if (!changed) {
    for (const it of items) {
      if (it.kind === "line" && isPlumbingMetaLine(it.line, hasHunks)) {
        changed = true;
        break;
      }
    }
  }
  if (!changed) return items as DiffDisplayItem[];

  const out: DiffDisplayItem[] = [];
  for (let i = 0; i < items.length; i += 1) {
    if (dropFirstHunk && i === firstHunkIdx) continue;
    const it = items[i]!;
    if (it.kind === "line" && isPlumbingMetaLine(it.line, hasHunks)) continue;
    out.push(it);
  }
  return out;
}

/** 校验完整源码行与 Diff 块中的上下文/新增行是否一致，避免磁盘已改写时自动拼入错位上下文。 */
function sourceMatchesBlock(block: DiffFileBlock, sourceLines: readonly string[]): boolean {
  let checked = 0;
  for (const line of block.lines) {
    if ((line.kind === "ctx" || line.kind === "add") && line.newLine !== null) {
      const idx = line.newLine - 1;
      if (idx < 0 || idx >= sourceLines.length) return false;
      const expected = line.text.length > 0 ? line.text.slice(1) : "";
      if (sourceLines[idx] !== expected) return false;
      checked += 1;
      if (checked >= 12) break;
    }
  }
  return checked > 0;
}

/** 构造一次性全量展开映射，将单个 `-U3` Diff 块与已知源码行无缝拼接为完整可滚动文件。 */
export function buildFullGapExpansions(
  block: DiffFileBlock,
  sourceLines: readonly string[],
): GapExpansionMap | null {
  if (sourceLines.length === 0 || !sourceMatchesBlock(block, sourceLines)) return null;
  const hunks: Array<{
    oldAnchor: number;
    newAnchor: number;
    oldEndExcl: number;
    newEndExcl: number;
  }> = [];
  for (const line of block.lines) {
    if (
      line.kind === "meta" &&
      (line.text.startsWith("Binary files ") || line.text.startsWith("GIT binary patch"))
    ) {
      return null;
    }
    if (line.kind === "hunk") {
      const m = STD_HUNK_RE.exec(line.text);
      if (!m) return null;
      const oldStart = Number.parseInt(m[1] ?? "0", 10);
      const oldCount = m[2] !== undefined ? Number.parseInt(m[2], 10) : 1;
      const newStart = Number.parseInt(m[3] ?? "0", 10);
      const newCount = m[4] !== undefined ? Number.parseInt(m[4], 10) : 1;
      const oldAnchor = oldCount === 0 ? oldStart + 1 : oldStart;
      const newAnchor = newCount === 0 ? newStart + 1 : newStart;
      hunks.push({
        oldAnchor,
        newAnchor,
        oldEndExcl: oldAnchor + oldCount,
        newEndExcl: newAnchor + newCount,
      });
    }
  }
  if (hunks.length === 0) return null;

  const map: Record<string, { fromTop: number; fromBottom: number }> = {};
  const first = hunks[0]!;
  if (first.oldAnchor > 1 && first.newAnchor > 1) {
    const gap = Math.min(first.oldAnchor - 1, first.newAnchor - 1);
    map[`${block.key}:gap:top`] = { fromTop: 0, fromBottom: gap };
  }
  for (let i = 1; i < hunks.length; i += 1) {
    const prev = hunks[i - 1]!;
    const cur = hunks[i]!;
    const gap = Math.min(cur.oldAnchor - prev.oldEndExcl, cur.newAnchor - prev.newEndExcl);
    if (gap > 0) map[`${block.key}:gap:between:${i}`] = { fromTop: gap, fromBottom: 0 };
  }
  const last = hunks[hunks.length - 1]!;
  if (last.newEndExcl <= sourceLines.length) {
    map[`${block.key}:gap:bottom`] = {
      fromTop: sourceLines.length - last.newEndExcl + 1,
      fromBottom: 0,
    };
  }
  return map;
}

/** 单文件全上下文 Diff 打开时自动定位到首处改动行（保留上方少量上下文，不干扰用户后续手动滚动）。 */
export function useDiffAutoScrollFirstChange(opts: {
  enabled: boolean;
  diffKey: string;
  isSplit: boolean;
  useUnifiedLayout: boolean;
  searchOpen: boolean;
  flatRows: ReadonlyArray<{ kind: string; line?: ParsedDiffLine }>;
  singleItems: readonly DiffDisplayItem[] | undefined;
  singleSplitRows: readonly ExpandedSideBySideRow[] | undefined;
  offsets: readonly number[] | undefined;
  rowHeight: number;
  splitLimit: number;
  splitBatchSize: number;
  setSplitLimit: (next: number) => void;
  scrollerRef: RefObject<HTMLPreElement | null>;
}) {
  const {
    enabled,
    diffKey,
    isSplit,
    useUnifiedLayout,
    searchOpen,
    flatRows,
    singleItems,
    singleSplitRows,
    offsets,
    rowHeight,
    splitLimit,
    splitBatchSize,
    setSplitLimit,
    scrollerRef,
  } = opts;

  let firstChangeIdx = -1;
  if (enabled) {
    if (isSplit && singleSplitRows) {
      firstChangeIdx = singleSplitRows.findIndex(
        (r) => r.kind === "pair" && (r.left?.kind === "del" || r.right?.kind === "add"),
      );
    } else if (useUnifiedLayout) {
      firstChangeIdx = flatRows.findIndex(
        (r) => r.kind === "line" && (r.line?.kind === "add" || r.line?.kind === "del"),
      );
    } else if (singleItems) {
      firstChangeIdx = singleItems.findIndex(
        (it) => it.kind === "line" && (it.line.kind === "add" || it.line.kind === "del"),
      );
    }
  }

  const scrolledKeyRef = useRef<string | null>(null);

  useEffect(() => {
    if (!enabled || !isSplit || firstChangeIdx < 0) return;
    if (scrolledKeyRef.current === diffKey) return;
    const needed = firstChangeIdx + 24;
    if (needed > splitLimit) {
      setSplitLimit(Math.ceil((firstChangeIdx + 60) / splitBatchSize) * splitBatchSize);
    }
  }, [enabled, isSplit, firstChangeIdx, diffKey, splitLimit, splitBatchSize, setSplitLimit]);

  useLayoutEffect(() => {
    if (!enabled) return;
    if (scrolledKeyRef.current === diffKey) return;
    if (searchOpen) {
      scrolledKeyRef.current = diffKey;
      return;
    }
    if (isSplit && firstChangeIdx >= 0 && firstChangeIdx + 24 > splitLimit) return;
    const scroller = scrollerRef.current;
    if (!scroller) return;

    const applyScroll = () => {
      if (firstChangeIdx <= 3) {
        scroller.scrollTop = 0;
        scroller.dispatchEvent(new Event("scroll"));
        scrolledKeyRef.current = diffKey;
        return true;
      }
      const rowTop =
        useUnifiedLayout && offsets
          ? (offsets[firstChangeIdx] ?? firstChangeIdx * rowHeight)
          : firstChangeIdx * rowHeight;
      const viewH = scroller.clientHeight;
      const pad = viewH > 0 ? Math.min(Math.round(viewH * 0.25), rowHeight * 5) : rowHeight * 4;
      const targetTop = Math.max(0, rowTop - pad);
      scroller.scrollTop = targetTop;
      scroller.dispatchEvent(new Event("scroll"));
      if (viewH > 0) {
        scrolledKeyRef.current = diffKey;
        return true;
      }
      return false;
    };

    if (applyScroll()) return;
    return observeElementResize(scroller, () => {
      if (scrolledKeyRef.current === diffKey) return;
      if (scroller.clientHeight > 0) applyScroll();
    });
  }, [
    enabled,
    diffKey,
    searchOpen,
    isSplit,
    useUnifiedLayout,
    firstChangeIdx,
    offsets,
    rowHeight,
    splitLimit,
    scrollerRef,
  ]);
}
