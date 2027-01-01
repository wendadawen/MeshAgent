// 纯函数 Diff 上下文按需展开（±20 行）与 Diff 内搜索匹配/高亮叠加引擎。

import { cloneElement, createElement, isValidElement, type ReactNode } from "react";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import { splitDiffLinePrefix, type SideBySideRow, type WordDiffSegment } from "./diffWord";

export const EXPAND_CHUNK_SIZE = 20;

export type ExpandDirection = "up" | "down" | "all";

export interface DiffGapDescriptor {
  id: string;
  position: "top" | "between" | "bottom";
  oldStart: number;
  newStart: number;
  hiddenCount: number;
}

export interface GapExpansion {
  fromTop: number;
  fromBottom: number;
}

export type GapExpansionMap = Readonly<Record<string, GapExpansion>>;

export type DiffDisplayItem =
  | { kind: "line"; line: ParsedDiffLine; origIndex?: number; expanded?: boolean }
  | { kind: "gap"; gap: DiffGapDescriptor };

export type ExpandedSideBySideRow =
  SideBySideRow | { kind: "gap"; key: string; gap: DiffGapDescriptor };

export interface DiffSearchMatch {
  index: number;
  /** 行唯一键：unified 为行 key，split 为 `${row.key}:l` 或 `${row.key}:r`。 */
  rowKey: string;
  /** split 模式下 ctx 同步高亮对侧的键（双侧高亮但仅计数一次）。 */
  mirrorRowKey?: string;
  flatIndex?: number;
  start: number;
  end: number;
}

export interface LineSearchRange {
  start: number;
  end: number;
  active: boolean;
  /** 可选全局命中序号（配合稳定 matchesByRow，仅在行内按 activeHitIndex 动态判定活跃高亮）。 */
  matchIndex?: number;
}

interface StandardHunkSpan {
  hunkLineIdx: number;
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
  /** Hunk 起始处对应的首个未变行 1-based 锚点（count===0 时 Git start 指向前一行，故 +1 消除 off-by-1）。 */
  oldAnchor: number;
  newAnchor: number;
  oldEndExcl: number;
  newEndExcl: number;
  bodyEndIdx: number;
}

const STD_HUNK_RE = /^@@\s+-(\d+)(?:,(\d+))?\s+\+(\d+)(?:,(\d+))?\s+@@/;

/** 将文件源码文本按行拆分（剥离末尾单个换行符，使数组长度与 Git 行号严格一致）。 */
export function splitSourceLines(content: string): string[] {
  if (!content) return [];
  const normalized = content.replace(/\r\n/g, "\n");
  const trimmed = normalized.endsWith("\n") ? normalized.slice(0, -1) : normalized;
  return trimmed.split("\n");
}

function parseStandardHunk(
  text: string,
): Omit<StandardHunkSpan, "hunkLineIdx" | "bodyEndIdx"> | null {
  const m = STD_HUNK_RE.exec(text);
  if (!m) return null;
  const oldStart = Number.parseInt(m[1] ?? "0", 10);
  const oldCount = m[2] !== undefined ? Number.parseInt(m[2], 10) : 1;
  const newStart = Number.parseInt(m[3] ?? "0", 10);
  const newCount = m[4] !== undefined ? Number.parseInt(m[4], 10) : 1;
  const oldAnchor = oldCount === 0 ? oldStart + 1 : oldStart;
  const newAnchor = newCount === 0 ? newStart + 1 : newStart;
  return {
    oldStart,
    oldCount,
    newStart,
    newCount,
    oldAnchor,
    newAnchor,
    oldEndExcl: oldAnchor + oldCount,
    newEndExcl: newAnchor + newCount,
  };
}

function emitExpandedSlice(
  out: DiffDisplayItem[],
  sourceLines: readonly string[],
  oldStart: number,
  newStart: number,
  count: number,
) {
  for (let i = 0; i < count; i += 1) {
    const newNo = newStart + i;
    const oldNo = oldStart + i;
    if (newNo < 1 || newNo > sourceLines.length) break;
    out.push({
      kind: "line",
      expanded: true,
      line: {
        kind: "ctx",
        oldLine: oldNo,
        newLine: newNo,
        text: ` ${sourceLines[newNo - 1] ?? ""}`,
        targetLine: newNo,
      },
    });
  }
}

function passthroughItems(lines: readonly ParsedDiffLine[]): DiffDisplayItem[] {
  return lines.map((line, origIndex) => ({ kind: "line", line, origIndex }));
}

/** 计算单个 Diff 文件块注入上下文分隔行与已展开上下文行后的完整展示序列。 */
export function expandBlockDisplayItems(
  block: DiffFileBlock,
  sourceLines: readonly string[] | null,
  expansions: GapExpansionMap,
  allowExpand: boolean,
): DiffDisplayItem[] {
  if (!allowExpand || block.lines.length === 0) return passthroughItems(block.lines);
  const hunks: StandardHunkSpan[] = [];
  for (let i = 0; i < block.lines.length; i += 1) {
    const line = block.lines[i]!;
    if (
      line.kind === "meta" &&
      (line.text.startsWith("Binary files ") || line.text.startsWith("GIT binary patch"))
    ) {
      return passthroughItems(block.lines);
    }
    if (line.kind === "hunk") {
      const parsed = parseStandardHunk(line.text);
      if (!parsed) return passthroughItems(block.lines);
      hunks.push({ ...parsed, hunkLineIdx: i, bodyEndIdx: block.lines.length });
    }
  }
  if (hunks.length === 0 || hunks.every((h) => h.newStart === 0 && h.newCount === 0)) {
    return passthroughItems(block.lines);
  }
  for (let i = 0; i < hunks.length - 1; i += 1) {
    hunks[i]!.bodyEndIdx = hunks[i + 1]!.hunkLineIdx;
  }

  const out: DiffDisplayItem[] = [];
  const firstHunk = hunks[0]!;
  for (let i = 0; i < firstHunk.hunkLineIdx; i += 1) {
    out.push({ kind: "line", line: block.lines[i]!, origIndex: i });
  }

  // 首 hunk 上方隐藏区间（oldAnchor > 1 && newAnchor > 1）
  let skipFirstHunkHeader = false;
  if (firstHunk.oldAnchor > 1 && firstHunk.newAnchor > 1) {
    const totalGap = Math.min(firstHunk.oldAnchor - 1, firstHunk.newAnchor - 1);
    const gapId = `${block.key}:gap:top`;
    const shown = sourceLines ? Math.min(expansions[gapId]?.fromBottom ?? 0, totalGap) : 0;
    const remaining = totalGap - shown;
    if (remaining > 0) {
      out.push({
        kind: "gap",
        gap: {
          id: gapId,
          position: "top",
          oldStart: firstHunk.oldAnchor - totalGap,
          newStart: firstHunk.newAnchor - totalGap,
          hiddenCount: remaining,
        },
      });
    }
    if (shown > 0 && sourceLines) {
      emitExpandedSlice(
        out,
        sourceLines,
        firstHunk.oldAnchor - shown,
        firstHunk.newAnchor - shown,
        shown,
      );
      skipFirstHunkHeader = true;
    }
  }

  for (let hi = 0; hi < hunks.length; hi += 1) {
    const cur = hunks[hi]!;
    let skipHunkHeader = hi === 0 && skipFirstHunkHeader;

    if (hi > 0) {
      const prev = hunks[hi - 1]!;
      const totalGap = Math.min(cur.oldAnchor - prev.oldEndExcl, cur.newAnchor - prev.newEndExcl);
      if (totalGap > 0) {
        const gapId = `${block.key}:gap:between:${hi}`;
        const exp = expansions[gapId];
        const fromTop = sourceLines ? Math.min(exp?.fromTop ?? 0, totalGap) : 0;
        const fromBottom = sourceLines ? Math.min(exp?.fromBottom ?? 0, totalGap - fromTop) : 0;
        const remaining = totalGap - fromTop - fromBottom;
        if (fromTop > 0 && sourceLines) {
          emitExpandedSlice(out, sourceLines, prev.oldEndExcl, prev.newEndExcl, fromTop);
        }
        if (remaining > 0) {
          out.push({
            kind: "gap",
            gap: {
              id: gapId,
              position: "between",
              oldStart: prev.oldEndExcl + fromTop,
              newStart: prev.newEndExcl + fromTop,
              hiddenCount: remaining,
            },
          });
        }
        if (fromBottom > 0 && sourceLines) {
          emitExpandedSlice(
            out,
            sourceLines,
            cur.oldAnchor - fromBottom,
            cur.newAnchor - fromBottom,
            fromBottom,
          );
        }
        if (remaining === 0 || fromBottom > 0) skipHunkHeader = true;
      }
    }

    const startIdx = skipHunkHeader ? cur.hunkLineIdx + 1 : cur.hunkLineIdx;
    for (let i = startIdx; i < cur.bodyEndIdx; i += 1) {
      out.push({ kind: "line", line: block.lines[i]!, origIndex: i });
    }
  }

  // 末 hunk 下方隐藏区间（仅当源码总行数已知且存在后续行时展示）
  const lastHunk = hunks[hunks.length - 1]!;
  if (sourceLines && lastHunk.newEndExcl <= sourceLines.length) {
    const totalGap = sourceLines.length - lastHunk.newEndExcl + 1;
    const gapId = `${block.key}:gap:bottom`;
    const shown = Math.min(expansions[gapId]?.fromTop ?? 0, totalGap);
    const remaining = totalGap - shown;
    if (shown > 0)
      emitExpandedSlice(out, sourceLines, lastHunk.oldEndExcl, lastHunk.newEndExcl, shown);
    if (remaining > 0) {
      out.push({
        kind: "gap",
        gap: {
          id: gapId,
          position: "bottom",
          oldStart: lastHunk.oldEndExcl + shown,
          newStart: lastHunk.newEndExcl + shown,
          hiddenCount: remaining,
        },
      });
    }
  }

  return out;
}

/** 根据用户点击的展开方向更新区间展开状态（若剩余 ≤ 20 行则一次全部展开）。 */
export function applyGapExpansion(
  prev: GapExpansionMap,
  gap: DiffGapDescriptor,
  direction: ExpandDirection,
): GapExpansionMap {
  const cur = prev[gap.id] ?? { fromTop: 0, fromBottom: 0 };
  const step =
    direction === "all" || gap.hiddenCount <= EXPAND_CHUNK_SIZE
      ? gap.hiddenCount
      : EXPAND_CHUNK_SIZE;
  const expandUp = direction === "up" || (direction === "all" && gap.position === "top");
  return {
    ...prev,
    [gap.id]: expandUp
      ? { fromTop: cur.fromTop, fromBottom: cur.fromBottom + step }
      : { fromTop: cur.fromTop + step, fromBottom: cur.fromBottom },
  };
}

/** 由包含上下文分隔行与已展开行的展示序列构建 Side-by-Side 行模型（复用预计算的词级差异）。 */
export function buildExpandedSideBySideRows(
  items: readonly DiffDisplayItem[],
  wordDiffByIndex: ReadonlyMap<number, WordDiffSegment[]>,
  blockKey: string,
): ExpandedSideBySideRow[] {
  const rows: ExpandedSideBySideRow[] = [];
  let i = 0;

  while (i < items.length) {
    const item = items[i]!;
    if (item.kind === "gap") {
      rows.push({ kind: "gap", key: item.gap.id, gap: item.gap });
      i += 1;
      continue;
    }
    const { line } = item;
    if (line.kind === "hunk" || line.kind === "meta") {
      rows.push({ kind: "span", key: `${blockKey}:s:${i}`, line });
      i += 1;
      continue;
    }
    if (line.kind === "ctx") {
      rows.push({
        kind: "pair",
        key: `${blockKey}:c:${i}`,
        left: line,
        right: line,
        leftIdx: item.origIndex ?? null,
        rightIdx: item.origIndex ?? null,
        wordDiff: null,
      });
      i += 1;
      continue;
    }
    if (line.kind === "del") {
      const delStart = i;
      while (i < items.length) {
        const cur = items[i]!;
        if (cur.kind !== "line" || cur.line.kind !== "del") break;
        i += 1;
      }
      const delEnd = i;
      const addStart = i;
      while (i < items.length) {
        const cur = items[i]!;
        if (cur.kind !== "line" || cur.line.kind !== "add") break;
        i += 1;
      }
      const delCount = delEnd - delStart;
      const addCount = i - addStart;
      const pairCount = Math.max(delCount, addCount);

      for (let k = 0; k < pairCount; k += 1) {
        const leftItem = k < delCount ? items[delStart + k] : undefined;
        const rightItem = k < addCount ? items[addStart + k] : undefined;
        const left = leftItem?.kind === "line" ? leftItem.line : null;
        const right = rightItem?.kind === "line" ? rightItem.line : null;
        const leftIdx = leftItem?.kind === "line" ? (leftItem.origIndex ?? null) : null;
        const rightIdx = rightItem?.kind === "line" ? (rightItem.origIndex ?? null) : null;
        const oldSegments = leftIdx !== null ? wordDiffByIndex.get(leftIdx) : undefined;
        const newSegments = rightIdx !== null ? wordDiffByIndex.get(rightIdx) : undefined;
        rows.push({
          kind: "pair",
          key: `${blockKey}:p:${delStart}:${k}`,
          left,
          right,
          leftIdx,
          rightIdx,
          wordDiff: oldSegments && newSegments ? { oldSegments, newSegments } : null,
        });
      }
      continue;
    }
    rows.push({
      kind: "pair",
      key: `${blockKey}:a:${i}`,
      left: null,
      right: line,
      leftIdx: null,
      rightIdx: item.origIndex ?? null,
      wordDiff: null,
    });
    i += 1;
  }
  return rows;
}

/** Diff 内单次搜索最大统计命中数，与 markdownHighlight.ts 对齐以防超长重复行冻结主线程。 */
export const MAX_DIFF_SEARCH_MATCHES = 5_000;

function findLineOccurrences(
  content: string,
  lowerQuery: string,
  maxHits: number,
): Array<{ start: number; end: number }> {
  if (!content || !lowerQuery || maxHits <= 0) return [];
  const lower = content.toLowerCase();
  const len = lowerQuery.length;
  const hits: Array<{ start: number; end: number }> = [];
  let from = 0;
  while (from <= lower.length - len && hits.length < maxHits) {
    const idx = lower.indexOf(lowerQuery, from);
    if (idx === -1) break;
    hits.push({ start: idx, end: idx + len });
    from = idx + len;
  }
  return hits;
}

/** 扫描 unified 模式可见代码行，返回最多 `maxMatches` 处命中位置。 */
export function collectUnifiedSearchMatches(
  entries: ReadonlyArray<{ rowKey: string; line: ParsedDiffLine; flatIndex?: number }>,
  query: string,
  maxMatches = MAX_DIFF_SEARCH_MATCHES,
): DiffSearchMatch[] {
  const lowerQuery = query.toLowerCase();
  if (!lowerQuery || maxMatches <= 0) return [];
  const matches: DiffSearchMatch[] = [];
  for (const entry of entries) {
    if (matches.length >= maxMatches) break;
    const { kind } = entry.line;
    if (kind !== "add" && kind !== "del" && kind !== "ctx") continue;
    const { content } = splitDiffLinePrefix(entry.line);
    for (const hit of findLineOccurrences(content, lowerQuery, maxMatches - matches.length)) {
      matches.push({
        index: matches.length,
        rowKey: entry.rowKey,
        flatIndex: entry.flatIndex,
        ...hit,
      });
    }
  }
  return matches;
}

/** 扫描 split 模式可见配对行（ctx 仅计数一次并同步双侧高亮），返回最多 `maxMatches` 处命中。 */
export function collectSplitSearchMatches(
  blocksRows: ReadonlyArray<readonly ExpandedSideBySideRow[]>,
  query: string,
  maxMatches = MAX_DIFF_SEARCH_MATCHES,
): DiffSearchMatch[] {
  const lowerQuery = query.toLowerCase();
  if (!lowerQuery || maxMatches <= 0) return [];
  const matches: DiffSearchMatch[] = [];
  for (const rows of blocksRows) {
    if (matches.length >= maxMatches) break;
    for (const row of rows) {
      if (matches.length >= maxMatches) break;
      if (row.kind !== "pair") continue;
      if (row.left && row.right && row.left.kind === "ctx" && row.right.kind === "ctx") {
        const { content } = splitDiffLinePrefix(row.right);
        for (const hit of findLineOccurrences(content, lowerQuery, maxMatches - matches.length)) {
          matches.push({
            index: matches.length,
            rowKey: `${row.key}:r`,
            mirrorRowKey: `${row.key}:l`,
            ...hit,
          });
        }
        continue;
      }
      if (row.left) {
        const { content } = splitDiffLinePrefix(row.left);
        for (const hit of findLineOccurrences(content, lowerQuery, maxMatches - matches.length)) {
          matches.push({ index: matches.length, rowKey: `${row.key}:l`, ...hit });
        }
      }
      if (row.right && matches.length < maxMatches) {
        const { content } = splitDiffLinePrefix(row.right);
        for (const hit of findLineOccurrences(content, lowerQuery, maxMatches - matches.length)) {
          matches.push({ index: matches.length, rowKey: `${row.key}:r`, ...hit });
        }
      }
    }
  }
  return matches;
}

/** 按行键聚合搜索高亮区间；当 activeIndex === -1 时产出与当前聚焦项无关的稳定映射，步进搜索不击穿 memo。 */
export function buildSearchRangeMap(
  matches: readonly DiffSearchMatch[],
  activeIndex: number,
): Map<string, LineSearchRange[]> {
  const map = new Map<string, LineSearchRange[]>();
  const push = (key: string, range: LineSearchRange) => {
    const list = map.get(key);
    if (list) list.push(range);
    else map.set(key, [range]);
  };
  for (const m of matches) {
    const range: LineSearchRange = {
      start: m.start,
      end: m.end,
      active: m.index === activeIndex,
      matchIndex: m.index,
    };
    push(m.rowKey, range);
    if (m.mirrorRowKey) push(m.mirrorRowKey, range);
  }
  return map;
}

function sliceTextWithSearchRanges(
  text: string,
  startOffset: number,
  ranges: readonly LineSearchRange[],
  cursor: { rangeIdx: number; keyIdx: number },
  hitClass: string | undefined,
  activeHitClass: string | undefined,
  keyPrefix: string,
  activeMatchIndex?: number,
): ReactNode {
  const endOffset = startOffset + text.length;
  const out: ReactNode[] = [];
  let local = 0;

  while (cursor.rangeIdx < ranges.length) {
    const r = ranges[cursor.rangeIdx]!;
    if (r.end <= startOffset + local) {
      cursor.rangeIdx += 1;
      continue;
    }
    if (r.start >= endOffset) break;
    const overlapStart = Math.max(startOffset + local, r.start);
    const overlapEnd = Math.min(endOffset, r.end);
    if (overlapStart > startOffset + local) out.push(text.slice(local, overlapStart - startOffset));
    const slice = text.slice(overlapStart - startOffset, overlapEnd - startOffset);
    const isActive = activeMatchIndex !== undefined ? r.matchIndex === activeMatchIndex : r.active;
    out.push(
      createElement(
        "mark",
        {
          key: `${keyPrefix}-sh-${cursor.keyIdx++}`,
          className: isActive ? activeHitClass : hitClass,
          "data-diff-search-hit": isActive ? "active" : "match",
        },
        slice,
      ),
    );
    local = overlapEnd - startOffset;
    if (r.end <= endOffset) cursor.rangeIdx += 1;
    else break;
  }

  if (local === 0) return text;
  if (local < text.length) out.push(text.slice(local));
  return out;
}

/** 在已语法高亮/词级差异渲染后的 ReactNode 树上无损叠加搜索命中 `<mark>`。 */
export function applySearchHighlight(
  node: ReactNode,
  ranges: readonly LineSearchRange[] | undefined,
  hitClass: string | undefined,
  activeHitClass: string | undefined,
  keyPrefix: string,
  activeMatchIndex?: number,
): ReactNode {
  if (
    !ranges ||
    ranges.length === 0 ||
    node === null ||
    node === undefined ||
    typeof node === "boolean"
  ) {
    return node;
  }
  const cursor = { pos: 0, rangeIdx: 0, keyIdx: 0 };
  const walk = (cur: ReactNode): ReactNode => {
    if (typeof cur === "string" || typeof cur === "number") {
      const str = typeof cur === "string" ? cur : String(cur);
      const startOffset = cursor.pos;
      cursor.pos += str.length;
      if (cursor.rangeIdx >= ranges.length) return cur;
      return sliceTextWithSearchRanges(
        str,
        startOffset,
        ranges,
        cursor,
        hitClass,
        activeHitClass,
        keyPrefix,
        activeMatchIndex,
      );
    }
    if (Array.isArray(cur)) return cur.map((child) => walk(child));
    if (isValidElement<{ children?: ReactNode }>(cur)) {
      return cur.props.children === undefined
        ? cur
        : cloneElement(cur, undefined, walk(cur.props.children));
    }
    return cur;
  };
  return walk(node);
}
