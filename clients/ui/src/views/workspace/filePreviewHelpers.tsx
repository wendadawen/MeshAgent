// 文件预览纯辅助函数：CSV/TSV 解析、整文件跨行状态语法高亮与语义增强。

import type { ReactNode } from "react";
import { syntaxLowlight } from "../../components/syntax";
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
  if (!lang || !line || line.length > MAX_LINE_HIGHLIGHT_LEN) return line || " ";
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
