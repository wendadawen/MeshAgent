// 文件预览纯辅助函数：CSV/TSV 解析、整文件跨行状态语法高亮与语义增强。

import type { ReactNode } from "react";
import { isSyntaxLanguageReady, syntaxLowlight } from "../../components/syntax";
import {
  enhanceSyntaxNodes,
  splitSyntaxNodesByLine,
  type SyntaxElement,
  type SyntaxNode,
  type SyntaxText,
} from "../../components/syntaxEnhance";

export const MAX_HIGHLIGHT_CHARS = 200_000;
export const MAX_LINE_HIGHLIGHT_LEN = 2000;

export function fileExt(path: string): string {
  const base = path.split(/[/\\]/).pop()?.toLowerCase() ?? "";
  if (base === "makefile" || base === "dockerfile") return base;
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(dot + 1) : "";
}

export function fileName(path: string): string {
  return path.split(/[/\\]/).pop() || "download";
}

export function parseDelimitedWithMeta(
  text: string,
  sep: string,
): { rows: string[][]; truncated: boolean } {
  const rows: string[][] = [];
  let row: string[] = [];
  let cell = "";
  let inQuotes = false;
  let truncated = false;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (inQuotes) {
      if (ch === '"' && text[i + 1] === '"') {
        cell += '"';
        i += 1;
      } else if (ch === '"') {
        inQuotes = false;
      } else {
        cell += ch;
      }
      continue;
    }
    // 仅在字段开头进入引号态，避免 `Monitor 27"` 这类非引号中段双引号吞并后续列与行。
    if (ch === '"' && cell.length === 0) {
      inQuotes = true;
    } else if (ch === sep) {
      row.push(cell);
      cell = "";
    } else if (ch === "\n" || ch === "\r") {
      if (ch === "\r" && text[i + 1] === "\n") i += 1;
      row.push(cell);
      if (row.some((c) => c.length > 0)) rows.push(row);
      row = [];
      cell = "";
      if (rows.length >= 200) {
        if (i + 1 < text.length && text.slice(i + 1).trim().length > 0) truncated = true;
        break;
      }
    } else {
      cell += ch;
    }
  }
  if (!truncated && (cell.length > 0 || row.length > 0)) {
    row.push(cell);
    rows.push(row);
  }
  return { rows, truncated };
}

export function parseDelimited(text: string, sep: string): string[][] {
  return parseDelimitedWithMeta(text, sep).rows;
}

export function renderSyntaxNodes(
  nodes: readonly SyntaxNode[] | undefined,
  prefix: string,
): ReactNode[] {
  if (!nodes || nodes.length === 0) return [];
  return nodes.map((node, i) => {
    if (node.type === "text" && "value" in node) {
      return (node as SyntaxText).value;
    }
    if (node.type === "element" && "children" in node) {
      const el = node as SyntaxElement;
      const cls = el.properties?.className?.join(" ");
      return (
        <span key={`${prefix}-${i}`} className={cls}>
          {renderSyntaxNodes(el.children, `${prefix}-${i}`)}
        </span>
      );
    }
    return null;
  });
}

/** 整文件一次高亮并按换行拆分（保留多行注释/字符串状态与跨行彩虹括号），超大文件返回 null 退回按行高亮。 */
export function highlightDocumentLines(
  lines: readonly string[],
  lang: string | null,
  sourceLength: number,
): SyntaxNode[][] | null {
  if (
    !lang ||
    !isSyntaxLanguageReady(lang) ||
    lines.length === 0 ||
    sourceLength > MAX_HIGHLIGHT_CHARS ||
    lines.some((line) => line.length > MAX_LINE_HIGHLIGHT_LEN)
  ) {
    return null;
  }
  try {
    const tree = syntaxLowlight.highlight(lang, lines.join("\n"));
    const enhanced = enhanceSyntaxNodes(tree.children as SyntaxNode[], lang);
    const split = splitSyntaxNodesByLine(enhanced);
    return split.length === lines.length ? split : null;
  } catch {
    return null;
  }
}

export function highlightLine(line: string, lang: string | null): ReactNode {
  if (!lang || !isSyntaxLanguageReady(lang) || !line || line.length > MAX_LINE_HIGHLIGHT_LEN) {
    return line || " ";
  }
  try {
    const tree = syntaxLowlight.highlight(lang, line);
    const enhanced = enhanceSyntaxNodes(tree.children as SyntaxNode[], lang);
    return renderSyntaxNodes(enhanced, "h");
  } catch {
    return line || " ";
  }
}

export const SAFE_RASTER_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/gif",
  "image/webp",
  "image/avif",
  "image/bmp",
  "image/x-icon",
  "image/vnd.microsoft.icon",
]);
const CANONICAL_BASE64_RE = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

export const normalizeMime = (mime: string | null | undefined) =>
  mime?.split(";", 1)[0]?.trim().toLowerCase() ?? "";

export const compactValidBase64 = (raw: string | null | undefined): string | null => {
  if (!raw) return null;
  const compact = raw.replace(/\s+/g, "");
  return compact.length > 0 && CANONICAL_BASE64_RE.test(compact) ? compact : null;
};

/** 返回包含关键词（不区分大小写）的 1-based 行号列表。 */
export function findMatchingLineNumbers(lines: readonly string[], query: string): number[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const raw = query.toLowerCase();
  const hits: number[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    if ((lines[i] ?? "").toLowerCase().includes(raw)) hits.push(i + 1);
  }
  return hits;
}

interface MatchRange {
  start: number;
  end: number;
}

/** 计算单行文本中所有不重叠的搜索命中区间（与 `findMatchingLineNumbers` 口径严格一致）。 */
export function findSearchRanges(text: string, query: string): MatchRange[] {
  if (!text || !query.trim()) return [];
  const needle = query.toLowerCase();
  const hay = text.toLowerCase();
  const ranges: MatchRange[] = [];
  let from = 0;
  while (from <= hay.length - needle.length) {
    const idx = hay.indexOf(needle, from);
    if (idx < 0) break;
    ranges.push({ start: idx, end: idx + needle.length });
    from = idx + needle.length;
  }
  return ranges;
}

function emitPlainMarked(
  value: string,
  startOffset: number,
  ranges: readonly MatchRange[],
  cursor: { rangeIdx: number; keyIdx: number },
  markClassName: string | undefined,
  hitState: "active" | "match",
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
      <mark
        key={`${keyPrefix}-m-${cursor.keyIdx++}`}
        className={markClassName}
        data-code-search-hit={hitState}
      >
        {slice}
      </mark>,
    );
    local = overlapEnd - startOffset;
    if (r.end <= endOffset) cursor.rangeIdx += 1;
    else break;
  }
  if (local < value.length) {
    out.push(value.slice(local));
  }
}

function renderSyntaxNodesMarked(
  nodes: readonly SyntaxNode[],
  ranges: readonly MatchRange[],
  cursor: { pos: number; rangeIdx: number; keyIdx: number },
  markClassName: string | undefined,
  hitState: "active" | "match",
  keyPrefix: string,
): ReactNode[] {
  const out: ReactNode[] = [];
  for (const node of nodes) {
    if (node.type === "text" && "value" in node) {
      const value = (node as SyntaxText).value;
      if (!value) continue;
      emitPlainMarked(value, cursor.pos, ranges, cursor, markClassName, hitState, keyPrefix, out);
      cursor.pos += value.length;
      continue;
    }
    if (node.type === "element" && "children" in node) {
      const el = node as SyntaxElement;
      const cls = el.properties?.className?.join(" ");
      out.push(
        <span key={`${keyPrefix}-s-${cursor.keyIdx++}`} className={cls}>
          {el.children
            ? renderSyntaxNodesMarked(
                el.children,
                ranges,
                cursor,
                markClassName,
                hitState,
                keyPrefix,
              )
            : null}
        </span>,
      );
    }
  }
  return out;
}

/** 在保留语法高亮树的前提下叠加词级 `<mark>` 搜索高亮（无语法节点时直接切分纯文本）。 */
export function renderLineWithSearchMarks(
  line: string,
  lang: string | null,
  docLine: readonly SyntaxNode[] | undefined,
  allowHighlight: boolean,
  query: string,
  markClassName: string | undefined,
  hitState: "active" | "match",
  keyPrefix: string,
): ReactNode {
  const ranges = findSearchRanges(line, query);
  if (ranges.length === 0) return line || " ";
  let nodes: readonly SyntaxNode[] | null = docLine ?? null;
  if (!nodes && allowHighlight && lang && line.length <= MAX_LINE_HIGHLIGHT_LEN) {
    try {
      const tree = syntaxLowlight.highlight(lang, line);
      nodes = enhanceSyntaxNodes(tree.children as SyntaxNode[], lang);
    } catch {
      nodes = null;
    }
  }
  if (!nodes) {
    const out: ReactNode[] = [];
    emitPlainMarked(
      line,
      0,
      ranges,
      { rangeIdx: 0, keyIdx: 0 },
      markClassName,
      hitState,
      keyPrefix,
      out,
    );
    return out;
  }
  return renderSyntaxNodesMarked(
    nodes,
    ranges,
    { pos: 0, rangeIdx: 0, keyIdx: 0 },
    markClassName,
    hitState,
    keyPrefix,
  );
}
