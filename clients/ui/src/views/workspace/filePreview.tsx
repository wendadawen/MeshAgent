// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import { createLowlight, common } from "lowlight";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import {
  handleMarkdownLink,
  isAbsoluteFilePath,
  resolveRelativeWorkspacePath,
} from "../../state/linkRouter";
import type { FileContent } from "../../state/types";
import { copyText, openLightbox, writeClipboard } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { FileSearchBar, findMatchingLineNumbers } from "./FileSearchBar";
import styles from "./FilesTab.module.css";

const lowlight = createLowlight(common);
const MAX_HIGHLIGHT_CHARS = 200_000;
const MAX_HIGHLIGHT_LINES = 4_000;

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

function fileName(path: string): string {
  return path.split("/").pop() || "download";
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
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
  sessionId: string;
  file: FileContent;
  highlightLine?: number;
  highlightEndLine?: number;
  canStepBack?: boolean;
  onBack: () => void;
  onRefresh: () => void;
  onQuote: (ref: string) => void;
}) {
  const { file, sessionId, highlightLine: targetLine, highlightEndLine } = props;
  const ext = fileExt(file.path);
  const isHtml = (ext === "html" || ext === "htm") && !file.binary;
  const isMarkdown = (ext === "md" || ext === "markdown" || ext === "mdx") && !file.binary;
  const isSvg = ext === "svg" && Boolean(file.data_base64);
  const isTable = (ext === "csv" || ext === "tsv") && !file.binary;
  const isJson = ext === "json" && !file.binary;
  const isPdf = file.mime_type === "application/pdf" && Boolean(file.data_base64);
  const isImage = Boolean(
    file.mime_type && file.mime_type.startsWith("image/") && file.data_base64 && file.binary,
  );
  const hasRichPreview = isHtml || isMarkdown || isSvg || isTable;

  const [viewMode, setViewMode] = useState<"preview" | "source">(
    hasRichPreview && !targetLine ? "preview" : "source",
  );
  const [prettyJson, setPrettyJson] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [pdfUrl, setPdfUrl] = useState<string | null>(null);
  const hitLineRef = useRef<HTMLDivElement | null>(null);
  const searchHitRef = useRef<HTMLDivElement | null>(null);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const prevPathRef = useRef(file.path);
  const imageCacheRef = useRef<Map<string, string | null>>(new Map());
  const closeMore = useCallback(() => setMoreOpen(false), []);
  useDismiss(moreRef, moreOpen, closeMore);

  useEffect(() => {
    if (!fullscreen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !searchOpen) setFullscreen(false);
    };
    window.addEventListener("keydown", onKey);
    const offBack = registerBackHandler(() => {
      setFullscreen(false);
      return true;
    });
    return () => {
      window.removeEventListener("keydown", onKey);
      offBack();
    };
  }, [fullscreen, searchOpen]);

  useEffect(() => {
    if (!isPdf || !file.data_base64) {
      setPdfUrl(null);
      return;
    }
    const blob = new Blob([base64ToBytes(file.data_base64)], { type: "application/pdf" });
    const url = URL.createObjectURL(blob);
    setPdfUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [isPdf, file.data_base64]);

  useEffect(() => {
    if (viewMode === "source" && targetLine && hitLineRef.current) {
      hitLineRef.current.scrollIntoView?.({ block: "center" });
    }
  }, [viewMode, targetLine, file.path]);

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
  const matchedLineNos = useMemo(
    () => (searchOpen && !file.binary ? findMatchingLineNumbers(lines, searchQuery) : []),
    [searchOpen, file.binary, lines, searchQuery],
  );
  const matchedLineSet = useMemo(() => new Set(matchedLineNos), [matchedLineNos]);
  const safeHitIdx = matchedLineNos.length > 0 ? activeHitIdx % matchedLineNos.length : 0;
  const activeSearchLine = matchedLineNos[safeHitIdx] ?? null;

  useEffect(() => {
    if (prevPathRef.current === file.path) return;
    prevPathRef.current = file.path;
    setSearchOpen(false);
    setSearchQuery("");
    setActiveHitIdx(0);
  }, [file.path]);

  useEffect(() => {
    setActiveHitIdx(0);
  }, [searchQuery]);

  useEffect(() => {
    if (viewMode === "source" && activeSearchLine && searchHitRef.current) {
      searchHitRef.current.scrollIntoView?.({ block: "center" });
    }
  }, [viewMode, activeSearchLine, safeHitIdx]);
  const highlightedLines = useMemo(() => {
    if (file.binary || viewMode !== "source") return [] as ReactNode[];
    const allowHighlight =
      Boolean(lang) &&
      displayedSource.length <= MAX_HIGHLIGHT_CHARS &&
      lines.length <= MAX_HIGHLIGHT_LINES;
    return lines.map((line) => (allowHighlight ? highlightLine(line, lang) : line || " "));
  }, [file.binary, viewMode, lang, displayedSource.length, lines]);

  const tableRows = useMemo(
    () =>
      isTable && viewMode === "preview"
        ? parseDelimited(file.content, ext === "tsv" ? "\t" : ",")
        : [],
    [isTable, viewMode, file.content, ext],
  );

  const imgSrc =
    file.mime_type && file.data_base64 ? `data:${file.mime_type};base64,${file.data_base64}` : null;

  const resolveMdImage = useCallback(
    async (src: string): Promise<string | null> => {
      const stripped = src
        .trim()
        .replace(/^file:\/\/localhost/i, "")
        .replace(/^file:\/\//i, "")
        .replace(/\\/g, "/");
      const targetPath = isAbsoluteFilePath(stripped)
        ? stripped
        : resolveRelativeWorkspacePath(src, file.path);
      if (!targetPath) return null;
      const cache = imageCacheRef.current;
      if (cache.has(targetPath)) return cache.get(targetPath) ?? null;
      try {
        const res = await readWorkspaceFile(sessionId, targetPath);
        const url =
          res.mime_type && res.data_base64 && res.mime_type.startsWith("image/")
            ? `data:${res.mime_type};base64,${res.data_base64}`
            : null;
        cache.set(targetPath, url);
        return url;
      } catch {
        cache.set(targetPath, null);
        return null;
      }
    },
    [sessionId, file.path],
  );

  const canDownload = !file.binary || Boolean(file.data_base64);
  const handleDownload = () => {
    if (!canDownload) return;
    const blob =
      file.binary && file.data_base64
        ? new Blob([base64ToBytes(file.data_base64)], {
            type: file.mime_type ?? "application/octet-stream",
          })
        : new Blob([displayedSource], { type: file.mime_type ?? "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = fileName(file.path);
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  };

  const endLine = targetLine ? Math.max(targetLine, highlightEndLine ?? targetLine) : 0;
  const openMdLink = useCallback(
    (url: string) => handleMarkdownLink(sessionId, url, file.path),
    [sessionId, file.path],
  );

  return (
    <div className={fullscreen ? `${styles.root} ${styles.fullscreen}` : styles.root}>
      <div className={styles.previewHead}>
        <IconButton
          title={fullscreen ? "退出全屏" : props.canStepBack ? "返回上一文件" : "返回文件树"}
          onClick={() => {
            if (fullscreen) {
              setFullscreen(false);
            } else {
              props.onBack();
            }
          }}
        >
          <Icon name={fullscreen ? "x" : "back"} size={14} />
        </IconButton>
        {isAbsoluteFilePath(file.path) ? <span className={styles.extChip}>外部</span> : null}
        <span className={styles.previewPath} title={file.path}>
          {isAbsoluteFilePath(file.path) ? fileName(file.path) : file.path}
        </span>
        {file.truncated ? <span className={styles.truncChip}>已截断</span> : null}
        {hasRichPreview ? (
          <Button
            size="xs"
            onClick={() => setViewMode((m) => (m === "preview" ? "source" : "preview"))}
          >
            {viewMode === "preview" ? "源码" : "预览"}
          </Button>
        ) : null}
        {isJson ? (
          <Button size="xs" onClick={() => setPrettyJson((v) => !v)}>
            {prettyJson ? "原文" : "格式化"}
          </Button>
        ) : null}
        {!file.binary ? (
          <IconButton
            title="文件内搜索"
            active={searchOpen}
            onClick={() => {
              if (searchOpen) {
                setSearchOpen(false);
              } else {
                if (viewMode === "preview") setViewMode("source");
                setSearchOpen(true);
              }
            }}
          >
            <Icon name="search" size={13} />
          </IconButton>
        ) : null}
        {fullscreen ? null : (
          <IconButton title="全屏阅读" onClick={() => setFullscreen(true)}>
            <Icon name="maximize" size={13} />
          </IconButton>
        )}
        <Button size="xs" onClick={() => props.onQuote(file.path)}>
          引用
        </Button>
        <div className={styles.moreAnchor} ref={moreRef}>
          <IconButton title="更多操作" active={moreOpen} onClick={() => setMoreOpen((v) => !v)}>
            <Icon name="more" size={14} />
          </IconButton>
          {moreOpen ? (
            <Popover placement="below-end">
              <MenuItem
                icon="refresh"
                label="刷新"
                onClick={() => {
                  closeMore();
                  props.onRefresh();
                }}
              />
              {canDownload ? (
                <MenuItem
                  icon="download"
                  label="下载文件"
                  onClick={() => {
                    closeMore();
                    handleDownload();
                  }}
                />
              ) : null}
              {!file.binary ? (
                <MenuItem
                  icon="copy"
                  label="复制全文"
                  onClick={() => {
                    closeMore();
                    copyText(displayedSource, "已复制文件内容");
                  }}
                />
              ) : null}
            </Popover>
          ) : null}
        </div>
      </div>

      {searchOpen && !file.binary ? (
        <FileSearchBar
          query={searchQuery}
          onQueryChange={setSearchQuery}
          total={matchedLineNos.length}
          activeIndex={safeHitIdx}
          onPrev={() =>
            setActiveHitIdx((i) => (i - 1 + matchedLineNos.length) % matchedLineNos.length)
          }
          onNext={() => setActiveHitIdx((i) => (i + 1) % matchedLineNos.length)}
          onClose={() => {
            setSearchOpen(false);
            setSearchQuery("");
          }}
        />
      ) : null}

      {isPdf && pdfUrl ? (
        <iframe title={file.path} src={pdfUrl} className={styles.docFrame} />
      ) : isImage && imgSrc ? (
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
            ? `文件超过 20 MB 预览上限（${formatBytes(file.size)}）`
            : `二进制文件 · ${formatBytes(file.size)}`}
        </div>
      ) : isHtml && viewMode === "preview" ? (
        <iframe
          title={file.path}
          srcDoc={file.content}
          sandbox="allow-scripts allow-downloads"
          className={styles.docFrame}
        />
      ) : isMarkdown && viewMode === "preview" ? (
        <div className={styles.mdWrap}>
          <Markdown
            text={file.content}
            onOpenLink={openMdLink}
            onResolveImage={resolveMdImage}
            onCopy={writeClipboard}
          />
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
          {highlightedLines.map((rendered, i) => {
            const no = i + 1;
            const isSearchActive = activeSearchLine === no;
            const isSearchMatch = matchedLineSet.has(no);
            const isTargetHit = Boolean(targetLine && no >= targetLine && no <= endLine);
            const lineCls =
              isSearchActive || isTargetHit
                ? `${styles.codeLine} ${styles.codeLineHit}`
                : isSearchMatch
                  ? `${styles.codeLine} ${styles.codeLineMatch}`
                  : styles.codeLine;
            return (
              <div
                key={no}
                ref={(el) => {
                  if (no === targetLine) hitLineRef.current = el;
                  if (isSearchActive) searchHitRef.current = el;
                }}
                className={lineCls}
              >
                <button
                  type="button"
                  className={styles.lineNo}
                  title={`${file.path}:L${no}`}
                  onClick={() => props.onQuote(`${file.path}:L${no}`)}
                >
                  {no}
                </button>
                <span className={styles.lineText}>{rendered}</span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
