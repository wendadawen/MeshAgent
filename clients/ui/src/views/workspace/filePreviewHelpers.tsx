// 文件预览纯辅助函数：语言映射、字节格式化、Base64 解码、CSV/TSV 解析与行级语法高亮。

import { createLowlight, common } from "lowlight";
import type { ReactNode } from "react";

const lowlight = createLowlight(common);

export const MAX_HIGHLIGHT_CHARS = 200_000;
export const MAX_HIGHLIGHT_LINES = 4_000;

export const EXT_LANG: Record<string, string> = {
  rs: "rust",
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  cts: "typescript",
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  py: "python",
  go: "go",
  java: "java",
  kt: "kotlin",
  kts: "kotlin",
  c: "c",
  h: "c",
  cc: "cpp",
  cpp: "cpp",
  hpp: "cpp",
  cs: "csharp",
  rb: "ruby",
  php: "php",
  swift: "swift",
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  css: "css",
  scss: "scss",
  less: "less",
  html: "xml",
  htm: "xml",
  xml: "xml",
  svg: "xml",
  json: "json",
  yaml: "yaml",
  yml: "yaml",
  toml: "ini",
  ini: "ini",
  sql: "sql",
  md: "markdown",
  markdown: "markdown",
  mdx: "markdown",
  dockerfile: "dockerfile",
  makefile: "makefile",
  diff: "diff",
  patch: "diff",
};

interface HastText {
  type: "text";
  value: string;
}

interface HastElement {
  type: "element";
  properties?: { className?: string[] };
  children?: HastNode[];
}

type HastNode = HastText | HastElement | { type: string };

export function fileExt(path: string): string {
  const base = path.split("/").pop()?.toLowerCase() ?? "";
  if (base === "makefile" || base === "dockerfile") return base;
  const dot = base.lastIndexOf(".");
  return dot >= 0 ? base.slice(dot + 1) : "";
}

export function fileName(path: string): string {
  return path.split("/").pop() || "download";
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
  try {
    const binary = atob(b64);
    const buf = new ArrayBuffer(binary.length);
    const bytes = new Uint8Array(buf);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    return bytes;
  } catch {
    return new Uint8Array(new ArrayBuffer(0));
  }
}

export function parseDelimited(text: string, sep: string): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let cell = "";
  let inQuotes = false;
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
    if (ch === '"') {
      inQuotes = true;
    } else if (ch === sep) {
      row.push(cell);
      cell = "";
    } else if (ch === "\n") {
      row.push(cell);
      if (row.some((c) => c.length > 0)) rows.push(row);
      row = [];
      cell = "";
      if (rows.length >= 200) break;
    } else if (ch !== "\r") {
      cell += ch;
    }
  }
  if (cell.length > 0 || row.length > 0) {
    row.push(cell);
    rows.push(row);
  }
  return rows;
}

function renderHast(nodes: HastNode[] | undefined, prefix: string): ReactNode[] {
  if (!nodes || nodes.length === 0) return [];
  return nodes.map((node, i) => {
    if (node.type === "text" && "value" in node) {
      return (node as HastText).value;
    }
    if (node.type === "element" && "children" in node) {
      const el = node as HastElement;
      const cls = el.properties?.className?.join(" ");
      return (
        <span key={`${prefix}-${i}`} className={cls}>
          {renderHast(el.children, `${prefix}-${i}`)}
        </span>
      );
    }
    return null;
  });
}

export function highlightLine(line: string, lang: string | null): ReactNode {
  if (!lang || !line || line.length > 4000) return line || " ";
  try {
    const tree = lowlight.highlight(lang, line);
    return renderHast(tree.children as HastNode[], "h");
  } catch {
    return line || " ";
  }
}
