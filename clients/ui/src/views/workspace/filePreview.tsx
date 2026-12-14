// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { isNativeImeEvent } from "../../components/keys";
import { MenuItem, Popover } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { loadCanvasData } from "../../state/canvas";
import { toast, useMesh } from "../../state/store";
import { capabilities, currentHubEpoch, isHubEpoch } from "../../state/connection";
import { downloadWorkspaceFile } from "../../state/downloads";
import { formatBytes } from "../../state/format";
import {
  handleMarkdownLink,
  isAbsoluteFilePath,
  resolveRelativeWorkspacePath,
} from "../../state/linkRouter";
import type { FileContent } from "../../state/types";
import { copyText, insertToComposer, openLightbox, writeClipboard } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileDiffView } from "./FileDiffView";
import { FileSearchBar, findMatchingLineNumbers } from "./FileSearchBar";
import {
  base64ToBytes,
  decodeWorkspaceImageRef,
  EXT_LANG,
  fileExt,
  fileName,
  parseDelimited,
} from "./filePreviewHelpers";
import { formatFileMention } from "./filesTreeHelpers";
import { VirtualCodeLines } from "./VirtualCodeLines";
import styles from "./FilesTab.module.css";

const PdfPreview = lazy(() => import("./PdfPreview"));
const CanvasPreview = lazy(() => import("./canvas/CanvasPreview"));
const IMAGE_CACHE_MAX = 48;

function rememberImage(cache: Map<string, string | null>, key: string, url: string | null) {
  if (!cache.has(key) && cache.size >= IMAGE_CACHE_MAX) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(key, url);
}

export function FilePreviewPane(props: {
  sessionId: string;
  file: FileContent;
  highlightLine?: number;
  highlightEndLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  canStepBack?: boolean;
  onBack: () => void;
  onRefresh: () => void;
}) {
  const { file, sessionId, highlightLine: targetLine, highlightEndLine, gitStatus } = props;
  const ext = fileExt(file.path);
  const isHtml = (ext === "html" || ext === "htm") && !file.binary;
  const isMarkdown = (ext === "md" || ext === "markdown" || ext === "mdx") && !file.binary;
  const isSvgType = ext === "svg" || file.mime_type === "image/svg+xml";
  const hasSvgInline =
    isSvgType && !file.data_base64 && !file.binary && !file.truncated && Boolean(file.content);
  const isSvg = isSvgType && (Boolean(file.data_base64) || hasSvgInline);
  const isTable = (ext === "csv" || ext === "tsv") && !file.binary;
  const isJson = ext === "json" && !file.binary;
  const isCanvas = file.path.toLowerCase().endsWith(".canvas.tsx") && !file.binary;
  const hubId = useMesh((s) => s.hubId);
  const isPdf = file.mime_type === "application/pdf" && Boolean(file.data_base64);
  const inlinePdf = isPdf && capabilities().platform === "android";
  const isImage = Boolean(
    file.mime_type && file.mime_type.startsWith("image/") && file.data_base64 && file.binary,
  );
  const hasRichPreview = isHtml || isMarkdown || isSvg || isTable || isCanvas;
  const canDiff = Boolean(gitStatus && !file.binary && !isAbsoluteFilePath(file.path));

  const [viewMode, setViewMode] = useState<"preview" | "source" | "diff">(
    hasRichPreview && !targetLine ? "preview" : "source",
  );
  const [diffTick, setDiffTick] = useState(0);
  const [prettyJson, setPrettyJson] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [pdfUrl, setPdfUrl] = useState<string | null>(null);
  const [svgBlobUrl, setSvgBlobUrl] = useState<string | null>(null);
  const [htmlBlobUrl, setHtmlBlobUrl] = useState<string | null>(null);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const mountedRef = useRef(true);
  const scopeRef = useRef({ hubId, sessionId, path: file.path });
  if (
    scopeRef.current.hubId !== hubId ||
    scopeRef.current.sessionId !== sessionId ||
    scopeRef.current.path !== file.path
  ) {
    scopeRef.current = { hubId, sessionId, path: file.path };
  }
  const imageCacheRef = useRef<Map<string, string | null>>(new Map());
  const closeMore = useCallback(() => setMoreOpen(false), []);
  useDismiss(moreRef, moreOpen, closeMore);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    imageCacheRef.current.clear();
  }, [hubId, sessionId]);

  const onBackRef = useRef(props.onBack);
  onBackRef.current = props.onBack;
  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchQuery("");
  }, []);

  useEffect(() => {
    return registerBackHandler(() => {
      if (searchOpen) {
        closeSearch();
        return true;
      }
      if (fullscreen) {
        setFullscreen(false);
        return true;
      }
      onBackRef.current();
      return true;
    });
  }, [fullscreen, searchOpen, closeSearch]);

  useEffect(() => {
    if (!fullscreen) return;
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !e.shiftKey && !e.altKey) {
        if (file.binary || document.querySelector('[role="dialog"]')) return;
        e.preventDefault();
        e.stopPropagation();
        setViewMode("source");
        setSearchOpen(true);
        return;
      }
      if (e.key === "Escape" && !e.defaultPrevented && !isNativeImeEvent(e)) {
        e.preventDefault();
        e.stopPropagation();
        if (searchOpen) closeSearch();
        else setFullscreen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [fullscreen, searchOpen, file.binary, closeSearch]);

  useEffect(() => {
    if (!isPdf || inlinePdf || !file.data_base64) {
      setPdfUrl(null);
      return;
    }
    let url = "";
    try {
      const blob = new Blob([base64ToBytes(file.data_base64)], { type: "application/pdf" });
      url = URL.createObjectURL(blob);
    } catch {
      setPdfUrl(null);
      return;
    }
    setPdfUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [isPdf, inlinePdf, file.data_base64]);

  // 前瞻兼容后端 SVG 去重：无 data_base64 且文本未截断时，直接用 content 构造 Blob URL 预览。
  useEffect(() => {
    if (!hasSvgInline) {
      setSvgBlobUrl(null);
      return;
    }
    const blob = new Blob([file.content], { type: "image/svg+xml" });
    const url = URL.createObjectURL(blob);
    setSvgBlobUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [hasSvgInline, file.content]);

  // 独立 HTML 改用 Blob URL 挂载，避免 WKWebView 下 srcDoc 点击页内锚点跳转 about:srcdoc 导致整帧白屏。
  useEffect(() => {
    if (!isHtml || file.binary || file.truncated || viewMode !== "preview") {
      setHtmlBlobUrl(null);
      return;
    }
    const blob = new Blob([file.content], { type: "text/html;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    setHtmlBlobUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [isHtml, file.binary, file.truncated, viewMode, file.path, file.content]);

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
    setActiveHitIdx(0);
  }, [searchQuery]);

  const tableRows = useMemo(
    () =>
      isTable && viewMode === "preview"
        ? parseDelimited(file.content, ext === "tsv" ? "\t" : ",")
        : [],
    [isTable, viewMode, file.content, ext],
  );

  const imgSrc =
    file.mime_type && file.data_base64
      ? `data:${file.mime_type};base64,${file.data_base64}`
      : isSvgType && file.data_base64
        ? `data:image/svg+xml;base64,${file.data_base64}`
        : svgBlobUrl;
  const svgInlineHref = hasSvgInline
    ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(file.content)}`
    : null;

  const resolveMdImage = useCallback(
    async (src: string): Promise<string | null> => {
      const decoded = decodeWorkspaceImageRef(src);
      if (!decoded) return null;
      const targetPath = isAbsoluteFilePath(decoded)
        ? decoded
        : resolveRelativeWorkspacePath(decoded, file.path);
      if (!targetPath) return null;
      const cacheKey = `${hubId ?? ""}\0${sessionId}\0${targetPath}`;
      const cache = imageCacheRef.current;
      if (cache.has(cacheKey)) return cache.get(cacheKey) ?? null;
      const epoch = currentHubEpoch();
      const scope = scopeRef.current;
      const alive = () =>
        mountedRef.current &&
        isHubEpoch(epoch) &&
        scopeRef.current === scope &&
        useMesh.getState().hubId === scope.hubId;
      try {
        const res = await readWorkspaceFile(sessionId, targetPath);
        if (!alive()) return null;
        const url =
          res.mime_type && res.data_base64 && res.mime_type.startsWith("image/")
            ? `data:${res.mime_type};base64,${res.data_base64}`
            : res.mime_type === "image/svg+xml" && !res.truncated && res.content
              ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(res.content)}`
              : null;
        rememberImage(cache, cacheKey, url);
        return url;
      } catch {
        if (alive()) rememberImage(cache, cacheKey, null);
        return null;
      }
    },
    [hubId, sessionId, file.path],
  );

  const handleDownload = () => {
    void downloadWorkspaceFile(sessionId, file.path, fileName(file.path));
  };

  const endLine = targetLine ? Math.max(targetLine, highlightEndLine ?? targetLine) : 0;
  const openMdLink = useCallback(
    (url: string) => handleMarkdownLink(sessionId, url, file.path),
    [sessionId, file.path],
  );

  const canvasPath = file.path;
  const readCanvasData = useCallback(
    () => loadCanvasData(sessionId, canvasPath),
    [sessionId, canvasPath],
  );

  return (
    <div
      className={fullscreen ? `${styles.root} ${styles.fullscreen}` : styles.root}
      data-fullscreen-overlay={fullscreen || undefined}
    >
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
        {gitStatus && !isAbsoluteFilePath(file.path) ? (
          <span className={styles.gitChip} data-git={gitStatus}>
            {gitStatus}
          </span>
        ) : null}
        {file.truncated ? <span className={styles.truncChip}>已截断</span> : null}
        {canDiff ? (
          <Button
            size="xs"
            variant={viewMode === "diff" ? "primary" : "ghost"}
            onClick={() => {
              if (viewMode === "diff") {
                setViewMode(hasRichPreview && !targetLine ? "preview" : "source");
              } else {
                closeSearch();
                setViewMode("diff");
              }
            }}
          >
            {viewMode === "diff" ? (hasRichPreview ? "预览" : "源码") : "Diff"}
          </Button>
        ) : null}
        {hasRichPreview ? (
          <Button
            size="xs"
            onClick={() => {
              const next = viewMode === "preview" ? "source" : "preview";
              setViewMode(next);
              if (next === "preview") closeSearch();
            }}
          >
            {viewMode === "preview" ? "源码" : "预览"}
          </Button>
        ) : null}
        {isJson && viewMode !== "diff" ? (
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
                if (viewMode !== "source") setViewMode("source");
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
        <EditorOpenMenu sessionId={sessionId} path={file.path} />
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
                  imageCacheRef.current.clear();
                  setDiffTick((t) => t + 1);
                  props.onRefresh();
                }}
              />
              <MenuItem
                icon="inter"
                label="插入路径到输入框"
                onClick={() => {
                  closeMore();
                  insertToComposer(
                    sessionId,
                    formatFileMention(file.path, targetLine, highlightEndLine),
                  );
                  toast("已插入路径到输入框", "check");
                }}
              />
              <MenuItem
                icon="download"
                label="下载原文件"
                onClick={() => {
                  closeMore();
                  handleDownload();
                }}
              />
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

      {canDiff && viewMode === "diff" ? (
        <FileDiffView
          sessionId={sessionId}
          path={props.gitPath ?? file.path}
          preferStaged={Boolean(props.gitStaged)}
          refreshTick={diffTick}
        />
      ) : inlinePdf && file.data_base64 ? (
        <Suspense fallback={<div className={styles.empty}>正在加载 PDF…</div>}>
          <PdfPreview base64={file.data_base64} onDownload={handleDownload} />
        </Suspense>
      ) : isPdf && pdfUrl ? (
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
      ) : isCanvas && viewMode === "preview" ? (
        file.truncated ? (
          <div className={styles.empty}>画布源文件超过完整预览上限，请查看源码</div>
        ) : (
          <Suspense fallback={<div className={styles.empty}>正在加载画布…</div>}>
            <CanvasPreview
              source={file.content}
              identity={JSON.stringify([hubId, sessionId, file.path])}
              loadData={readCanvasData}
              onOpenLink={openMdLink}
              onSource={() => setViewMode("source")}
            />
          </Suspense>
        )
      ) : isHtml && viewMode === "preview" ? (
        file.truncated ? (
          <div className={styles.empty}>HTML 已截断，无法安全预览完整页面，请下载原文件</div>
        ) : htmlBlobUrl ? (
          <iframe
            title={file.path}
            src={htmlBlobUrl}
            sandbox="allow-scripts"
            className={styles.docFrame}
          />
        ) : (
          <div className={styles.empty}>正在加载 HTML…</div>
        )
      ) : isMarkdown && viewMode === "preview" ? (
        <div className={styles.mdWrap}>
          <Markdown
            text={file.content}
            onOpenLink={openMdLink}
            onResolveImage={resolveMdImage}
            onCopy={writeClipboard}
          />
        </div>
      ) : isSvg && viewMode === "preview" ? (
        imgSrc ? (
          <div className={styles.imageStage}>
            <button
              type="button"
              className={styles.imageBtn}
              onClick={() => openLightbox(svgInlineHref ?? imgSrc)}
            >
              <img src={imgSrc} alt={file.path} className={styles.imagePreview} />
            </button>
            <span className={styles.imageMeta}>SVG · {formatBytes(file.size)}</span>
          </div>
        ) : (
          <div className={styles.empty}>正在加载 SVG…</div>
        )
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
        <VirtualCodeLines
          filePath={file.path}
          lines={lines}
          sourceLength={displayedSource.length}
          lang={lang}
          targetLine={targetLine}
          endLine={endLine}
          matchedLineSet={matchedLineSet}
          activeSearchLine={activeSearchLine}
          searchJumpKey={safeHitIdx}
        />
      )}
    </div>
  );
}
