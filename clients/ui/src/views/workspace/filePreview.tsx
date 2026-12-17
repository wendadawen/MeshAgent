// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { isNativeImeEvent } from "../../components/keys";
import { MenuItem, Popover, registerEscapeHandler } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { loadCanvasData } from "../../state/canvas";
import { toast, useMesh } from "../../state/store";
import { capabilities } from "../../state/connection";
import { downloadWorkspaceFile } from "../../state/downloads";
import { formatBytes } from "../../state/format";
import { handleMarkdownLink, isAbsoluteFilePath } from "../../state/linkRouter";
import type { FileContent } from "../../state/types";
import { copyText, insertToComposer, openLightbox, writeClipboard } from "../../state/ui";
import { useHtmlPreviewUrl, useMarkdownImages, usePreviewUrl } from "./usePreviewAssets";
import { useDismiss } from "../hooks";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileDiffView } from "./FileDiffView";
import { FileSearchBar, findMatchingLineNumbers } from "./FileSearchBar";
import { EXT_LANG, fileExt, fileName, parseDelimited } from "./filePreviewHelpers";
import { formatFileMention } from "./filesTreeHelpers";
import { VirtualCodeLines } from "./VirtualCodeLines";
import styles from "./FilesTab.module.css";

const PdfPreview = lazy(() => import("./PdfPreview"));
const CanvasPreview = lazy(() => import("./canvas/CanvasPreview"));
export function FilePreviewPane(props: {
  sessionId: string;
  file: FileContent;
  highlightLine?: number;
  highlightEndLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  canStepBack?: boolean;
  active?: boolean;
  onBack: () => void;
  onRefresh: () => void;
}) {
  const {
    file,
    sessionId,
    highlightLine: targetLine,
    highlightEndLine,
    gitStatus,
    active = true,
  } = props;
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
  const [refreshTick, setRefreshTick] = useState(0);
  const [prettyJson, setPrettyJson] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const resolveMdImage = useMarkdownImages(hubId, sessionId, file.path, refreshTick);
  const closeMore = useCallback(() => setMoreOpen(false), []);
  useDismiss(moreRef, moreOpen, closeMore);

  const onBackRef = useRef(props.onBack);
  onBackRef.current = props.onBack;
  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchQuery("");
  }, []);

  useEffect(() => {
    if (!active) return;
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
  }, [active, fullscreen, searchOpen, closeSearch]);

  useEffect(() => {
    if (!fullscreen || !active) return;
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !e.shiftKey && !e.altKey) {
        if (
          e.defaultPrevented ||
          isNativeImeEvent(e) ||
          file.binary ||
          document.querySelector('[role="dialog"]')
        )
          return;
        e.preventDefault();
        e.stopPropagation();
        setViewMode("source");
        setSearchOpen(true);
        return;
      }
    };
    const offEscape = registerEscapeHandler(() => {
      if (searchOpen) closeSearch();
      else setFullscreen(false);
      return true;
    }, 0);
    window.addEventListener("keydown", onKey);
    return () => {
      offEscape();
      window.removeEventListener("keydown", onKey);
    };
  }, [fullscreen, active, searchOpen, file.binary, closeSearch]);

  const pdfUrl = usePreviewUrl(isPdf && !inlinePdf ? file.data_base64 : null, "application/pdf");
  const svgBlobUrl = usePreviewUrl(hasSvgInline ? file.content : null, "image/svg+xml");
  // 原生端走独立隔离协议（保留内联脚本绘图且不放松主应用 CSP），纯网页自动回落 UTF-8 Blob URL；截断内容不创建预览。
  const htmlPreviewUrl = useHtmlPreviewUrl(
    isHtml && !file.truncated && viewMode === "preview" ? file.content : null,
  );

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
                  setRefreshTick((t) => t + 1);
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
          onClose={closeSearch}
        />
      ) : null}

      {canDiff && viewMode === "diff" ? (
        <FileDiffView
          sessionId={sessionId}
          path={props.gitPath ?? file.path}
          preferStaged={Boolean(props.gitStaged)}
          refreshTick={refreshTick}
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
              refreshTick={refreshTick}
              onOpenLink={openMdLink}
              onSource={() => setViewMode("source")}
            />
          </Suspense>
        )
      ) : isHtml && viewMode === "preview" ? (
        file.truncated ? (
          <div className={styles.empty}>HTML 已截断，无法安全预览完整页面，请下载原文件</div>
        ) : htmlPreviewUrl ? (
          <iframe
            title={file.path}
            src={htmlPreviewUrl}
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
