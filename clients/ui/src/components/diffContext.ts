// 纯函数：把补丁拼成整个文件，以及 Diff 内搜索匹配/高亮叠加引擎。

import { cloneElement, createElement, isValidElement, type ReactNode } from "react";
import type { DiffFileBlock, ParsedDiffLine } from "./diffParser";
import { splitDiffLinePrefix, type SideBySideRow, type WordDiffSegment } from "./diffWord";

/** 文件某一版本的一段连续行；total 是整个文件的行数。 */
export interface SourcePage {
  start: number;
  total: number;
  /** 整个文件的字节数。 */
  size: number;
  lines: string[];
}

export type ReadSource = (start: number) => Promise<SourcePage>;
/** 已读到的补行正文，按新文件行号取。 */
export type SourceText = ReadonlyMap<number, string>;

export interface DiffDisplayItem {
  line: ParsedDiffLine;
  origIndex?: number;
}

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

interface HunkSpan {
  lineIdx: number;
  bodyEnd: number;
  oldStart: number;
  newStart: number;
  /** 本段正文实际走到的下一行，截断的补丁以实际为准。 */
  oldEnd: number;
  newEnd: number;
  complete: boolean;
}

const STD_HUNK_RE = /^@@\s+-(\d+)(?:,(\d+))?\s+\+(\d+)(?:,(\d+))?\s+@@/;

/** 解析标准补丁段；含二进制、合并补丁或行号倒退时返回 null，表示不能拼成整个文件。 */
function parseHunks(block: DiffFileBlock): HunkSpan[] | null {
  const hunks: HunkSpan[] = [];
  const { lines } = block;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i]!;
    const cur = hunks.at(-1);
    if (line.kind === "hunk") {
      const m = STD_HUNK_RE.exec(line.text);
      if (!m) return null;
      const oldCount = m[2] === undefined ? 1 : Number(m[2]);
      const newCount = m[4] === undefined ? 1 : Number(m[4]);
      // 行数为 0 时 Git 给的是前一行的行号，加 1 才是首个未变行。
      const oldStart = Number(m[1]) + (oldCount === 0 ? 1 : 0);
      const newStart = Number(m[3]) + (newCount === 0 ? 1 : 0);
      if (oldCount + newCount === 0 || cur?.complete === false) return null;
      if (oldStart < (cur?.oldEnd ?? 1) || newStart < (cur?.newEnd ?? 1)) return null;
      if (oldStart - (cur?.oldEnd ?? 1) !== newStart - (cur?.newEnd ?? 1)) return null;
      let oldEnd = oldStart;
      let newEnd = newStart;
      let bodyEnd = i + 1;
      for (; bodyEnd < lines.length && lines[bodyEnd]!.kind !== "hunk"; bodyEnd += 1) {
        const { kind } = lines[bodyEnd]!;
        if (kind === "ctx" || kind === "del") oldEnd += 1;
        if (kind === "ctx" || kind === "add") newEnd += 1;
      }
      hunks.push({
        lineIdx: i,
        bodyEnd,
        oldStart,
        newStart,
        oldEnd,
        newEnd,
        complete: oldEnd - oldStart === oldCount && newEnd - newStart === newCount,
      });
    } else if (
      !cur &&
      line.kind === "meta" &&
      /^(Binary files |GIT binary patch)/.test(line.text)
    ) {
      return null;
    }
  }
  return hunks.length > 0 ? hunks : null;
}

const CONTEXT_LINES = 3;

/** 补丁本身是否可能没带全文件；整文件补丁不必再读一次。 */
export function needsSource(block: DiffFileBlock, truncated = false): boolean {
  const hunks = parseHunks(block);
  if (!hunks) return false;
  const last = hunks.at(-1)!;
  // 整个文件被删除时没有新版本可读。
  if (last.newEnd <= 1) return false;
  if (truncated || hunks.length > 1 || hunks[0]!.newStart > 1 || !last.complete) return true;
  let trailing = 0;
  while (block.lines[last.bodyEnd - 1 - trailing]?.kind === "ctx") trailing += 1;
  return trailing === CONTEXT_LINES;
}

/** 把补丁拼成整个文件：缺的行按行号占位，正文读到后再填，行数和位置从一开始就不变。 */
export function fillWholeFile(block: DiffFileBlock, total: number | null): DiffDisplayItem[] {
  const hunks = parseHunks(block);
  if (!hunks) return block.lines.map((line, origIndex) => ({ line, origIndex }));
  const out: DiffDisplayItem[] = [];
  const fill = (oldNo: number | null, newNo: number, count: number) => {
    for (let i = 0; i < count; i += 1) {
      const newLine = newNo + i;
      out.push({
        line: {
          kind: oldNo === null ? "add" : "ctx",
          oldLine: oldNo === null ? null : oldNo + i,
          newLine,
          text: oldNo === null ? "+" : " ",
          targetLine: newLine,
          fill: true,
        },
      });
    }
  };
  let oldNo = 1;
  let newNo = 1;
  for (let i = 0; i < hunks[0]!.lineIdx; i += 1) out.push({ line: block.lines[i]!, origIndex: i });
  for (const hunk of hunks) {
    fill(oldNo, newNo, hunk.newStart - newNo);
    for (let i = hunk.lineIdx + 1; i < hunk.bodyEnd; i += 1) {
      out.push({ line: block.lines[i]!, origIndex: i });
    }
    oldNo = hunk.oldEnd;
    newNo = hunk.newEnd;
  }
  const last = hunks.at(-1)!;
  const allNew = last.oldEnd === 1;
  // 补丁在中途被截断时，后面还有没显示的改动，不能当作未变行补上。
  if (total !== null && (last.complete || allNew))
    fill(allNew ? null : oldNo, newNo, total - newNo + 1);
  return out;
}

/** 读到的正文与补丁里的行对不上，说明文件在此期间又变了。 */
export function sourceMatches(block: DiffFileBlock, page: SourcePage): boolean {
  return block.lines.every((line) => {
    if (line.newLine === null || (line.kind !== "ctx" && line.kind !== "add")) return true;
    const text = page.lines[line.newLine - page.start];
    return text === undefined || text.length > 10_000 || text === line.text.slice(1);
  });
}

/** 取一行的展示文本；占位行返回读到的正文，还没读到为空。 */
export function displayText(line: ParsedDiffLine, source?: SourceText): string {
  return line.fill ? line.text + (source?.get(line.newLine ?? 0) ?? "") : line.text;
}

/** 由补全后的展示序列构建左右对照行模型（复用预计算的词级差异）。 */
export function buildFilledSideBySideRows(
  items: readonly DiffDisplayItem[],
  wordDiffByIndex: ReadonlyMap<number, WordDiffSegment[]>,
  blockKey: string,
): SideBySideRow[] {
  const rows: SideBySideRow[] = [];
  let i = 0;

  while (i < items.length) {
    const item = items[i]!;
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
        if (cur.line.kind !== "del") break;
        i += 1;
      }
      const delEnd = i;
      const addStart = i;
      while (i < items.length) {
        const cur = items[i]!;
        if (cur.line.kind !== "add") break;
        i += 1;
      }
      const delCount = delEnd - delStart;
      const addCount = i - addStart;
      const pairCount = Math.max(delCount, addCount);

      for (let k = 0; k < pairCount; k += 1) {
        const leftItem = k < delCount ? items[delStart + k] : undefined;
        const rightItem = k < addCount ? items[addStart + k] : undefined;
        const left = leftItem?.line ?? null;
        const right = rightItem?.line ?? null;
        const leftIdx = leftItem?.origIndex ?? null;
        const rightIdx = rightItem?.origIndex ?? null;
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

const contentOf = (line: ParsedDiffLine, source?: SourceText): string =>
  splitDiffLinePrefix(line, displayText(line, source)).content;

/** 扫描 unified 模式可见代码行，返回最多 `maxMatches` 处命中位置。 */
export function collectUnifiedSearchMatches(
  entries: ReadonlyArray<{ rowKey: string; line: ParsedDiffLine; flatIndex?: number }>,
  query: string,
  maxMatches = MAX_DIFF_SEARCH_MATCHES,
  source?: SourceText,
): DiffSearchMatch[] {
  const lowerQuery = query.toLowerCase();
  if (!lowerQuery || maxMatches <= 0) return [];
  const matches: DiffSearchMatch[] = [];
  for (const entry of entries) {
    if (matches.length >= maxMatches) break;
    const { kind } = entry.line;
    if (kind !== "add" && kind !== "del" && kind !== "ctx") continue;
    const content = contentOf(entry.line, source);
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
  blocksRows: ReadonlyArray<readonly SideBySideRow[]>,
  query: string,
  maxMatches = MAX_DIFF_SEARCH_MATCHES,
  source?: SourceText,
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
        const content = contentOf(row.right, source);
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
        const content = contentOf(row.left, source);
        for (const hit of findLineOccurrences(content, lowerQuery, maxMatches - matches.length)) {
          matches.push({ index: matches.length, rowKey: `${row.key}:l`, ...hit });
        }
      }
      if (row.right && matches.length < maxMatches) {
        const content = contentOf(row.right, source);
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
