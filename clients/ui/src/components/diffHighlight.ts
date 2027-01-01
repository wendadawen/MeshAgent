// 纯函数 Diff 行级语法高亮与词级差异无损叠加：复用 syntax.ts / syntaxEnhance.ts，保留全部 hljs-*/syn-* 类名。

import { createElement, type ReactNode } from "react";
import type { WordDiffSegment } from "./diffWord";
import {
  canLazyLoadLanguage,
  detectCodeLanguage,
  ensureSyntaxLanguage,
  isSyntaxLanguageReady,
  syntaxLowlight,
} from "./syntax";
import {
  enhanceSyntaxNodes,
  type SyntaxElement,
  type SyntaxNode,
  type SyntaxText,
} from "./syntaxEnhance";

const MAX_HIGHLIGHT_LINE_LEN = 1500;
const MAX_CACHE_ENTRIES = 4000;

interface OffsetRange {
  start: number;
  end: number;
}

const syntaxCache = new Map<string, readonly SyntaxNode[] | null>();

/** 获取带 LRU 缓存的语法高亮 HAST 节点列表；超长或失败返回 null。 */
export function getCachedSyntaxNodes(lang: string, text: string): readonly SyntaxNode[] | null {
  if (!lang || !text || text.length > MAX_HIGHLIGHT_LINE_LEN) return null;
  if (!isSyntaxLanguageReady(lang)) {
    if (canLazyLoadLanguage(lang)) void ensureSyntaxLanguage(lang);
    return null;
  }
  const key = `${lang}\0${text}`;
  if (syntaxCache.has(key)) {
    const hit = syntaxCache.get(key) ?? null;
    syntaxCache.delete(key);
    syntaxCache.set(key, hit);
    return hit;
  }
  let result: readonly SyntaxNode[] | null = null;
  try {
    const tree = syntaxLowlight.highlight(lang, text);
    result = enhanceSyntaxNodes(tree.children as SyntaxNode[], lang);
  } catch {
    result = null;
  }
  if (syntaxCache.size >= MAX_CACHE_ENTRIES) {
    const oldest = syntaxCache.keys().next().value;
    if (oldest !== undefined) syntaxCache.delete(oldest);
  }
  syntaxCache.set(key, result);
  return result;
}

function collectChangedRanges(
  text: string,
  wordSegments: readonly WordDiffSegment[] | null | undefined,
): OffsetRange[] {
  if (!wordSegments || wordSegments.length === 0) return [];
  let total = 0;
  const ranges: OffsetRange[] = [];
  for (const seg of wordSegments) {
    const len = seg.text.length;
    if (len === 0) continue;
    if (seg.changed) {
      const prev = ranges[ranges.length - 1];
      if (prev && prev.end === total) prev.end = total + len;
      else ranges.push({ start: total, end: total + len });
    }
    total += len;
  }
  return total === text.length ? ranges : [];
}

function emitPlainWithMarks(
  value: string,
  startOffset: number,
  ranges: readonly OffsetRange[],
  cursor: { rangeIdx: number; keyIdx: number },
  markClassName: string | undefined,
  keyPrefix: string,
  out: ReactNode[],
) {
  const endOffset = startOffset + value.length;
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
    if (overlapStart > startOffset + local) {
      out.push(value.slice(local, overlapStart - startOffset));
    }
    const slice = value.slice(overlapStart - startOffset, overlapEnd - startOffset);
    out.push(
      createElement(
        "mark",
        {
          key: `${keyPrefix}-m-${cursor.keyIdx}`,
          className: markClassName,
        },
        slice,
      ),
    );
    cursor.keyIdx += 1;
    local = overlapEnd - startOffset;
    if (r.end <= endOffset) cursor.rangeIdx += 1;
    else break;
  }
  if (local < value.length) {
    out.push(value.slice(local));
  }
}

function renderNodesWithMarks(
  nodes: readonly SyntaxNode[],
  ranges: readonly OffsetRange[],
  cursor: { pos: number; rangeIdx: number; keyIdx: number },
  markClassName: string | undefined,
  keyPrefix: string,
): ReactNode[] {
  const out: ReactNode[] = [];
  for (const node of nodes) {
    if (node.type === "text" && "value" in node) {
      const value = (node as SyntaxText).value;
      if (!value) continue;
      if (ranges.length === 0) {
        out.push(value);
      } else {
        emitPlainWithMarks(value, cursor.pos, ranges, cursor, markClassName, keyPrefix, out);
      }
      cursor.pos += value.length;
      continue;
    }
    if (node.type === "element" && "children" in node) {
      const el = node as SyntaxElement;
      const children = el.children
        ? renderNodesWithMarks(el.children, ranges, cursor, markClassName, keyPrefix)
        : null;
      const cls = el.properties?.className?.join(" ");
      out.push(
        createElement(
          "span",
          { key: `${keyPrefix}-s-${cursor.keyIdx++}`, className: cls || undefined },
          children,
        ),
      );
    }
  }
  return out;
}

/** 渲染单行纯代码（不含 diff 行首 `+`/`-`/` `）：同步叠加语法高亮与词级 `<mark>` 背景。 */
export function highlightDiffLine(
  filePath: string,
  text: string,
  wordSegments?: readonly WordDiffSegment[] | null,
  markClassName?: string,
  keyPrefix = "dh",
): ReactNode {
  if (!text) return "";
  const ranges = collectChangedRanges(text, wordSegments);
  const lang =
    filePath && text.length <= MAX_HIGHLIGHT_LINE_LEN ? detectCodeLanguage(filePath) : null;
  const syntaxNodes = lang ? getCachedSyntaxNodes(lang, text) : null;

  if (!syntaxNodes) {
    if (ranges.length === 0) return text;
    const out: ReactNode[] = [];
    emitPlainWithMarks(text, 0, ranges, { rangeIdx: 0, keyIdx: 0 }, markClassName, keyPrefix, out);
    return out;
  }

  return renderNodesWithMarks(
    syntaxNodes,
    ranges,
    { pos: 0, rangeIdx: 0, keyIdx: 0 },
    markClassName,
    keyPrefix,
  );
}
