// Diff 展示净化与首次打开自动定位到首处改动行辅助模块。

import { useLayoutEffect, useRef, type RefObject } from "react";
import { observeElementResize } from "./asyncHooks";
import type { DiffDisplayItem } from "./diffContext";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import type { BlockDiffModel, SideBySideRow, WordDiffSegment } from "./diffWord";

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
  | {
      kind: "line";
      key: string;
      filePath: string;
      line: ParsedDiffLine;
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
  blockModels: readonly (BlockDiffModel | null)[],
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
      out.push({
        kind: "line",
        key: `l:${block.key}:${i}`,
        filePath: block.path,
        line: item.line,
        wordSegments:
          item.origIndex !== undefined ? model?.wordDiffByIndex.get(item.origIndex) : undefined,
      });
    }
  }
  return out;
}

const TOP_FULL_HUNK_RE = /^@@\s+-(0|1)(?:,\d+)?\s+\+(0|1)(?:,\d+)?\s+@@/;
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
  const firstHunkIdx = items.findIndex((it) => it.line.kind === "hunk");
  const firstHunk = items[firstHunkIdx]?.line;
  const hasHunks = Boolean(firstHunk) || items.some((it) => it.line.newLine !== null);
  const dropFirstHunk = Boolean(
    hideLeadingTopHunk && firstHunk && TOP_FULL_HUNK_RE.test(firstHunk.text),
  );

  let changed = dropFirstHunk;
  if (!changed) {
    for (const it of items) {
      if (isPlumbingMetaLine(it.line, hasHunks)) {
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
    if (isPlumbingMetaLine(it.line, hasHunks)) continue;
    out.push(it);
  }
  return out;
}

/** 单文件全上下文 Diff 打开时自动定位到首处改动行（保留上方少量上下文，不干扰用户后续手动滚动）。 */
export function useDiffAutoScrollFirstChange(opts: {
  enabled: boolean;
  diffKey: string;
  /** 总行数是否已知；未知时列表还不够长，可能滚不到目标位置。 */
  settled: boolean;
  isSplit: boolean;
  useUnifiedLayout: boolean;
  searchOpen: boolean;
  flatRows: ReadonlyArray<{ kind: string; line?: ParsedDiffLine }>;
  singleItems: readonly DiffDisplayItem[] | undefined;
  singleSplitRows: readonly SideBySideRow[] | undefined;
  offsets: readonly number[] | undefined;
  rowHeight: number;
  scrollerRef: RefObject<HTMLPreElement | null>;
}) {
  const {
    enabled,
    diffKey,
    settled,
    isSplit,
    useUnifiedLayout,
    searchOpen,
    flatRows,
    singleItems,
    singleSplitRows,
    offsets,
    rowHeight,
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
        (it) => it.line.kind === "add" || it.line.kind === "del",
      );
    }
  }

  const scrolledKeyRef = useRef<string | null>(null);
  const tentativeRef = useRef<{ key: string; top: number } | null>(null);

  useLayoutEffect(() => {
    if (!enabled) return;
    if (scrolledKeyRef.current === diffKey) return;
    if (searchOpen) {
      scrolledKeyRef.current = diffKey;
      return;
    }
    const scroller = scrollerRef.current;
    if (!scroller) return;
    const tentative = tentativeRef.current;
    if (tentative?.key === diffKey && Math.abs(scroller.scrollTop - tentative.top) >= 1) {
      // 用户已经自己滚走，不再拉回。
      scrolledKeyRef.current = diffKey;
      return;
    }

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
        if (settled) scrolledKeyRef.current = diffKey;
        else tentativeRef.current = { key: diffKey, top: scroller.scrollTop };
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
    settled,
    searchOpen,
    isSplit,
    useUnifiedLayout,
    firstChangeIdx,
    offsets,
    rowHeight,
    scrollerRef,
  ]);
}
