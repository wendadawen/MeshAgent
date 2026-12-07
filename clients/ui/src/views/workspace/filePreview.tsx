// 文件预览渲染器：Markdown 预览、lowlight 语法高亮源码（零 dangerouslySetInnerHTML）、JSON 格式化、图片/SVG 预览与 CSV/TSV 表格。

import { createLowlight, common } from "lowlight";
import { useMemo, useState, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { openExternalUrl } from "../../state/connection";
import type { FileContent } from "../../state/types";
import { copyText, openLightbox, writeClipboard } from "../../state/ui";
import styles from "./FilesTab.module.css";

const lowlight = createLowlight(common);

const EXT_LANG: Record<string, string> = {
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

function fileExt(path: string): string {
  const base = path.split("/").pop()?.toLowerCase() ?? "";
  if (base === "makefile" || base === "dockerfile") return base;
  const dot = base.lastIndexOf(".");
  return dot >= 0 ? base.slice(dot + 1) : "";
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function parseDelimited(text: string, sep: string): string[][] {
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

function highlightLine(line: string, lang: string | null): ReactNode {
  if (!lang || !line || line.length > 4000) return line || " ";
  try {
    const tree = lowlight.highlight(lang, line);
    return renderHast(tree.children as HastNode[], "h");
  } catch {
    return line || " ";
  }
}

export function FilePreviewPane(props: {
  file: FileContent;
  onBack: () => void;
  onQuote: (ref: string) => void;
}) {
  const { file } = props;
  const ext = fileExt(file.path);
  const isMarkdown = ext === "md" || ext === "markdown" || ext === "mdx";
  const isSvg = ext === "svg" && Boolean(file.data_base64);
  const isTable = ext === "csv" || ext === "tsv";
  const isJson = ext === "json";
  const isImage = Boolean(file.mime_type && file.data_base64 && file.binary);
  const hasRichPreview = isMarkdown || isSvg || isTable;

  const [viewMode, setViewMode] = useState<"preview" | "source">(
    hasRichPreview ? "preview" : "source",
  );
  const [prettyJson, setPrettyJson] = useState(false);

  const displayedSource = useMemo(() => {
    if (!isJson || !prettyJson || file.binary) return file.content;
    try {
      return JSON.stringify(JSON.parse(file.content), null, 2);
    } catch {
      return file.content;
    }
  }, [file.content, file.binary, isJson, prettyJson]);

  const lang = EXT_LANG[ext] ?? null;
  const lines = useMemo(
    () => (file.binary ? [] : displayedSource.split("\n")),
    [file.binary, displayedSource],
  );
  const tableRows = useMemo(
    () =>
      isTable && viewMode === "preview"
        ? parseDelimited(file.content, ext === "tsv" ? "\t" : ",")
        : [],
    [isTable, viewMode, file.content, ext],
  );

  const imgSrc =
    file.mime_type && file.data_base64 ? `data:${file.mime_type};base64,${file.data_base64}` : null;

  return (
    <div className={styles.root}>
      <div className={styles.previewHead}>
        <IconButton title="返回文件树" onClick={props.onBack}>
          <Icon name="back" size={14} />
        </IconButton>
        <span className={styles.previewPath} title={file.path}>
          {file.path}
        </span>
        {file.truncated ? <span className={styles.truncChip}>前 256 KB</span> : null}
        {hasRichPreview ? (
          <Button
            size="xs"
            onClick={() => setViewMode((m) => (m === "preview" ? "source" : "preview"))}
          >
            {viewMode === "preview" ? "源码" : "预览"}
          </Button>
        ) : null}
        {isJson && !file.binary ? (
          <Button size="xs" onClick={() => setPrettyJson((v) => !v)}>
            {prettyJson ? "原文" : "格式化"}
          </Button>
        ) : null}
        {!file.binary ? (
          <IconButton title="复制全文" onClick={() => copyText(displayedSource, "已复制文件内容")}>
            <Icon name="copy" size={13} />
          </IconButton>
        ) : null}
        <Button size="xs" onClick={() => props.onQuote(file.path)}>
          引用
        </Button>
      </div>

      {isImage && imgSrc ? (
        <div className={styles.imageStage}>
          <button type="button" className={styles.imageBtn} onClick={() => openLightbox(imgSrc)}>
            <img src={imgSrc} alt={file.path} className={styles.imagePreview} />
          </button>
          <span className={styles.imageMeta}>
            {file.mime_type} · {formatBytes(file.size)}
          </span>
        </div>
      ) : file.binary ? (
        <div className={styles.empty}>
          {file.mime_type && file.truncated
            ? `图片超过 4 MB（${formatBytes(file.size)}）`
            : `二进制文件 · ${formatBytes(file.size)}`}
        </div>
      ) : isMarkdown && viewMode === "preview" ? (
        <div className={styles.mdWrap}>
          <Markdown text={file.content} onOpenLink={openExternalUrl} onCopy={writeClipboard} />
        </div>
      ) : isSvg && imgSrc && viewMode === "preview" ? (
        <div className={styles.imageStage}>
          <button type="button" className={styles.imageBtn} onClick={() => openLightbox(imgSrc)}>
            <img src={imgSrc} alt={file.path} className={styles.imagePreview} />
          </button>
          <span className={styles.imageMeta}>SVG · {formatBytes(file.size)}</span>
        </div>
      ) : isTable && viewMode === "preview" && tableRows.length > 0 ? (
        <div className={styles.tableWrap}>
          <table className={styles.csvTable}>
            <thead>
              <tr>
                {(tableRows[0] ?? []).map((h, i) => (
                  <th key={i}>{h}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {tableRows.slice(1).map((r, ri) => (
                <tr key={ri}>
                  {r.map((cell, ci) => (
                    <td key={ci}>{cell}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <div className={styles.codeWrap}>
          {lines.map((line, i) => {
            const no = i + 1;
            return (
              <div key={no} className={styles.codeLine}>
                <button
                  type="button"
                  className={styles.lineNo}
                  title={`${file.path}:L${no}`}
                  onClick={() => props.onQuote(`${file.path}:L${no}`)}
                >
                  {no}
                </button>
                <span className={styles.lineText}>{highlightLine(line, lang)}</span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
