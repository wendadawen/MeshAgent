// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { InlineSearchBar } from "../../components/InlineSearchBar";
import { Markdown } from "../../components/Markdown";
import { isNativeImeEvent } from "../../components/keys";
import { registerEscapeHandler, useFocusTrap } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { loadCanvasData } from "../../state/canvas";
import { useMesh } from "../../state/store";
import { capabilities, openExternalUrl } from "../../state/connection";
import { downloadWorkspaceFile } from "../../state/downloads";
import { formatBytes } from "../../state/format";
import { handleMarkdownLink, isAbsoluteFilePath } from "../../state/linkRouter";
import type { FileContent } from "../../state/types";
import { copyText, openLightbox, writeClipboard } from "../../state/ui";
import { useMarkdownImages, usePreviewUrl } from "./usePreviewAssets";
import { FileDiffView } from "./FileDiffView";
import { FilePreviewHeader } from "./FilePreviewHeader";
import type { ReviewSessionContext } from "./fileReviewHelpers";
import {
  detectCodeLanguage,
  fileExt,
  fileName,
  findMatchingLineNumbers,
  parseDelimited,
} from "./filePreviewHelpers";
import { HtmlDoubleBuffer } from "./HtmlDoubleBuffer";
import { ImageZoomView } from "./ImageZoomView";
import {
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  createHighlightOwner,
} from "./markdownHighlight";
import { VirtualCodeLines } from "./VirtualCodeLines";
import { FullscreenExitContext } from "./ReviewQuoteBar";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

const PdfPreview = lazy(() => import("./PdfPreview"));
const CanvasPreview = lazy(() => import("./canvas/CanvasPreview"));
export function FilePreviewPane(props: {
  sessionId: string;
  file: FileContent;
  deleted?: boolean;
  highlightLine?: number;
  highlightEndLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  gitBaseSha?: string;
  gitHeadSha?: string;
  initialDiff?: boolean;
  fallbackDiff?: string;
  review?: ReviewSessionContext;
  jumpTick?: number;
  canStepBack?: boolean;
  active?: boolean;
  onBack: () => void;
  onStepReview?: (delta: -1 | 1) => void;
  onSelectDir?: (dirPath: string) => void;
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
  const composerInsertTick = useMesh((s) =>
    s.composerInsert?.sessionId === sessionId ? s.composerInsert.tick : null,
  );
  const isPdf = file.mime_type === "application/pdf" && Boolean(file.data_base64);
  const inlinePdf = isPdf && capabilities().platform === "android";
  const isImage = Boolean(
    file.mime_type && file.mime_type.startsWith("image/") && file.data_base64 && file.binary,
  );
  const isExternal = isAbsoluteFilePath(file.path);
  const hasRichPreview = !props.deleted && (isHtml || isMarkdown || isSvg || isTable || isCanvas);
  const canDiff = Boolean(
    !file.binary &&
    (props.deleted ||
      (!isExternal &&
        (gitStatus || props.initialDiff || Boolean(props.gitHeadSha) || Boolean(props.review))) ||
      props.fallbackDiff),
  );

  const [viewMode, setViewMode] = useState<"preview" | "source" | "diff">(
    (props.deleted || props.initialDiff) && canDiff
      ? "diff"
      : hasRichPreview && !targetLine
        ? "preview"
        : "source",
  );
  const [diffAutoOpened, setDiffAutoOpened] = useState(Boolean(props.initialDiff && canDiff));
  const [diffFallbackNotice, setDiffFallbackNotice] = useState(false);
  const [ignoreWs, setIgnoreWs] = useState(false);
  const [canToggleIgnoreWs, setCanToggleIgnoreWs] = useState(!isExternal);
  const [refreshTick, setRefreshTick] = useState(0);
  const [prettyJson, setPrettyJson] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [mdSearchTotal, setMdSearchTotal] = useState(0);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const mdRootRef = useRef<HTMLDivElement | null>(null);
  const highlightOwnerRef = useRef<symbol | null>(null);
  if (highlightOwnerRef.current === null) {
    highlightOwnerRef.current = createHighlightOwner();
  }
  const prevTargetLineRef = useRef(targetLine);
  const prevJumpTickRef = useRef(props.jumpTick);
  const prevInsertTickRef = useRef(composerInsertTick);
  const skipFocusRestoreRef = useRef(false);
  const resolveMdImage = useMarkdownImages(hubId, sessionId, file.path, refreshTick);
  const isMdPreview = isMarkdown && viewMode === "preview";
  const isFullscreen = fullscreen && active;

  useEffect(() => {
    if (isFullscreen) skipFocusRestoreRef.current = false;
  }, [isFullscreen]);

  useEffect(() => {
    if (!active && fullscreen) setFullscreen(false);
  }, [active, fullscreen]);

  const exitFullscreenForComposer = useCallback(() => {
    skipFocusRestoreRef.current = true;
    setFullscreen(false);
  }, []);

  useEffect(() => {
    const prev = prevInsertTickRef.current;
    prevInsertTickRef.current = composerInsertTick;
    if (composerInsertTick !== null && composerInsertTick !== prev && fullscreen) {
      skipFocusRestoreRef.current = true;
      setFullscreen(false);
    }
  }, [composerInsertTick, fullscreen]);

  useFocusTrap(rootRef, isFullscreen, () => !skipFocusRestoreRef.current);

  // 同文件重复点击行号链接或 Diff 审阅入口时不卸载重挂，按 jumpTick 平滑切到对应视图。
  useEffect(() => {
    const prevTick = prevJumpTickRef.current;
    prevJumpTickRef.current = props.jumpTick;
    const prev = prevTargetLineRef.current;
    prevTargetLineRef.current = targetLine;
    if (props.jumpTick !== undefined && props.jumpTick !== prevTick) {
      if (props.initialDiff && canDiff) {
        setDiffAutoOpened(true);
        setDiffFallbackNotice(false);
        return setViewMode("diff");
      }
      if (targetLine) {
        setDiffAutoOpened(false);
        setDiffFallbackNotice(false);
        return setViewMode("source");
      }
    }
    if (targetLine && targetLine !== prev && viewMode !== "source") setViewMode("source");
  }, [targetLine, viewMode, props.jumpTick, props.initialDiff, canDiff]);

  useEffect(() => {
    setIgnoreWs(false);
    setCanToggleIgnoreWs(!isExternal);
  }, [file.path, isExternal, props.gitBaseSha, props.gitHeadSha]);

  const handleEmptyDiffFallback = useCallback(() => {
    setDiffAutoOpened(false);
    setDiffFallbackNotice(true);
    setViewMode(hasRichPreview && !targetLine ? "preview" : "source");
  }, [hasRichPreview, targetLine]);

  const handleSwitchToSource = useCallback(() => {
    setDiffAutoOpened(false);
    setDiffFallbackNotice(false);
    setViewMode(hasRichPreview && !targetLine ? "preview" : "source");
  }, [hasRichPreview, targetLine]);

  // 全屏态仅以 CSS 覆盖视口而不 Portal 重挂子树，同时通知宿主工作区面板解除 contain/transform 裁切。
  useEffect(() => {
    const panel = rootRef.current?.closest("[data-workspace-panel]");
    if (!panel || panel === rootRef.current) return;
    if (isFullscreen) panel.setAttribute("data-fullscreen-child", "true");
    else panel.removeAttribute("data-fullscreen-child");
    return () => panel.removeAttribute("data-fullscreen-child");
  }, [isFullscreen]);

  const onBackRef = useRef(props.onBack);
  onBackRef.current = props.onBack;
  const searchOpenRef = useRef(searchOpen);
  searchOpenRef.current = searchOpen;
  const isFullscreenRef = useRef(isFullscreen);
  isFullscreenRef.current = isFullscreen;
  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchQuery("");
    setMdSearchTotal(0);
    clearMarkdownSearchHighlight(mdRootRef.current, highlightOwnerRef.current ?? undefined);
  }, []);

  useEffect(() => {
    if (!active) return;
    return registerBackHandler(() => {
      if (searchOpenRef.current) {
        closeSearch();
        return true;
      }
      if (isFullscreenRef.current) {
        setFullscreen(false);
        return true;
      }
      onBackRef.current();
      return true;
    });
  }, [active, closeSearch]);

  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !e.shiftKey && !e.altKey) {
        if (
          e.defaultPrevented ||
          isNativeImeEvent(e) ||
          file.binary ||
          Array.from(document.querySelectorAll('[role="dialog"]')).some(
            (el) => el !== rootRef.current,
          )
        )
          return;
        // 非全屏严格按焦点/事件归属接管 Cmd/Ctrl+F，避免误抢对话区快捷键。
        const inPreview =
          (e.target instanceof Node && Boolean(rootRef.current?.contains(e.target))) ||
          (document.activeElement instanceof Node &&
            Boolean(rootRef.current?.contains(document.activeElement)));
        if (!isFullscreen && !inPreview) {
          return;
        }
        e.preventDefault();
        e.stopPropagation();
        if (!isMdPreview && viewMode !== "source") {
          setViewMode("source");
        }
        setSearchOpen(true);
        return;
      }
    };
    const offEscape = isFullscreen
      ? registerEscapeHandler(() => {
          if (searchOpen) closeSearch();
          else setFullscreen(false);
          return true;
        }, 1)
      : null;
    window.addEventListener("keydown", onKey);
    return () => {
      offEscape?.();
      window.removeEventListener("keydown", onKey);
    };
  }, [isFullscreen, active, searchOpen, file.binary, isMdPreview, viewMode, closeSearch]);

  const pdfUrl = usePreviewUrl(isPdf && !inlinePdf ? file.data_base64 : null, "application/pdf");
  const svgBlobUrl = usePreviewUrl(hasSvgInline ? file.content : null, "image/svg+xml");

  const displayedSource = useMemo(() => {
    if (!isJson || !prettyJson || file.binary) return file.content;
    try {
      return JSON.stringify(JSON.parse(file.content), null, 2);
    } catch {
      return file.content;
    }
  }, [file.content, file.binary, isJson, prettyJson]);

  const lang = useMemo(
    () => detectCodeLanguage(file.path, file.binary ? undefined : file.content),
    [file.path, file.binary, file.content],
  );
  const handleSelectDir = useCallback(
    (dirPath: string) => {
      if (!props.onSelectDir) return;
      setFullscreen(false);
      props.onSelectDir(dirPath);
    },
    [props.onSelectDir],
  );
  const lines = useMemo(
    () => (file.binary ? [] : displayedSource.split("\n")),
    [file.binary, displayedSource],
  );
  const matchedLineNos = useMemo(
    () =>
      searchOpen && !file.binary && !isMdPreview ? findMatchingLineNumbers(lines, searchQuery) : [],
    [searchOpen, file.binary, isMdPreview, lines, searchQuery],
  );
  const matchedLineSet = useMemo(() => new Set(matchedLineNos), [matchedLineNos]);
  const safeHitIdx = matchedLineNos.length > 0 ? activeHitIdx % matchedLineNos.length : 0;
  const activeSearchLine = matchedLineNos[safeHitIdx] ?? null;
  const safeMdHitIdx = mdSearchTotal > 0 ? activeHitIdx % mdSearchTotal : 0;

  useEffect(() => {
    setActiveHitIdx(0);
  }, [searchQuery]);

  // Markdown 渲染态原地搜索高亮（零 DOM 撕裂、不踢回源码）。
  useEffect(() => {
    const owner = highlightOwnerRef.current ?? undefined;
    if (!isMdPreview || !searchOpen) {
      setMdSearchTotal(0);
      clearMarkdownSearchHighlight(mdRootRef.current, owner);
      return;
    }
    const result = applyMarkdownSearchHighlight(mdRootRef.current, searchQuery, activeHitIdx, {
      owner,
    });
    setMdSearchTotal(result.total);
  }, [isMdPreview, searchOpen, searchQuery, activeHitIdx, file.content]);

  useEffect(() => {
    const owner = highlightOwnerRef.current ?? undefined;
    return () => clearMarkdownSearchHighlight(mdRootRef.current, owner);
  }, []);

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

  const handleCopyPreviewLink = useCallback((url: string) => {
    copyText(url, "已复制链接");
  }, []);

  return (
    <div
      ref={rootRef}
      tabIndex={-1}
      className={isFullscreen ? `${chrome.root} ${styles.fullscreen}` : chrome.root}
      data-fullscreen-overlay={isFullscreen || undefined}
      role={isFullscreen ? "dialog" : undefined}
      aria-modal={isFullscreen ? "true" : undefined}
      aria-label={isFullscreen ? `全屏预览：${fileName(file.path)}` : undefined}
    >
      <FilePreviewHeader
        sessionId={sessionId}
        filePath={file.path}
        binary={file.binary}
        truncated={file.truncated}
        isExternal={isExternal}
        deleted={props.deleted}
        gitStatus={gitStatus}
        canDiff={canDiff}
        hasRichPreview={hasRichPreview}
        isJson={isJson}
        prettyJson={prettyJson}
        viewMode={viewMode}
        searchOpen={searchOpen}
        isFullscreen={isFullscreen}
        canStepBack={props.canStepBack}
        targetLine={targetLine}
        highlightEndLine={highlightEndLine}
        displayedSource={displayedSource}
        review={props.review}
        onStepReview={props.onStepReview}
        ignoreWs={ignoreWs}
        canToggleIgnoreWs={canToggleIgnoreWs}
        onToggleIgnoreWs={() => setIgnoreWs((v) => !v)}
        onBack={props.onBack}
        onExitFullscreen={() => setFullscreen(false)}
        onEnterFullscreen={() => setFullscreen(true)}
        onSelectDir={props.onSelectDir ? handleSelectDir : undefined}
        onSetViewMode={(next) => {
          setDiffAutoOpened(false);
          setDiffFallbackNotice(false);
          if (next !== "source") closeSearch();
          setViewMode(next);
        }}
        onTogglePrettyJson={() => setPrettyJson((v) => !v)}
        onToggleSearch={() => {
          if (searchOpen) return closeSearch();
          if (!isMdPreview && viewMode !== "source") setViewMode("source");
          setSearchOpen(true);
        }}
        onRefresh={() => {
          setRefreshTick((t) => t + 1);
          props.onRefresh();
        }}
        onDownload={handleDownload}
      />

      {searchOpen && !file.binary && !props.deleted ? (
        <InlineSearchBar
          query={searchQuery}
          total={isMdPreview ? mdSearchTotal : matchedLineNos.length}
          activeIndex={isMdPreview ? safeMdHitIdx : safeHitIdx}
          placeholder="在文件内查找…"
          inputAriaLabel={isMdPreview ? "在渲染正文内查找" : "在文件内查找"}
          barAriaLabel={isMdPreview ? "Markdown 渲染态搜索" : "文件内搜索"}
          variant="boxed"
          clearable
          prevTitle="上一处（Shift+Enter）"
          nextTitle="下一处（Enter）"
          closeTitle="关闭搜索（Esc）"
          onChange={setSearchQuery}
          onPrev={() => {
            const count = isMdPreview ? mdSearchTotal : matchedLineNos.length;
            setActiveHitIdx((i) => (i - 1 + count) % count);
          }}
          onNext={() => {
            const count = isMdPreview ? mdSearchTotal : matchedLineNos.length;
            setActiveHitIdx((i) => (i + 1) % count);
          }}
          onClose={closeSearch}
        />
      ) : null}

      {diffFallbackNotice && viewMode !== "diff" ? (
        <div className={styles.diffNotice}>
          <span>工作区暂无未提交 Diff（可能已提交或无文本差异），已展示最新源码</span>
          <button
            type="button"
            className={styles.diffNoticeBtn}
            onClick={() => setDiffFallbackNotice(false)}
          >
            知道了
          </button>
        </div>
      ) : null}

      {canDiff && viewMode === "diff" ? (
        <FullscreenExitContext.Provider value={exitFullscreenForComposer}>
          <FileDiffView
            sessionId={sessionId}
            path={props.gitPath ?? file.path}
            pathInRepo={Boolean(props.gitPath)}
            preferStaged={Boolean(props.gitStaged)}
            deleted={props.deleted}
            gitBaseSha={props.gitBaseSha}
            gitHeadSha={props.gitHeadSha}
            fallbackDiff={props.fallbackDiff}
            autoOpened={diffAutoOpened}
            ignoreWs={ignoreWs}
            onIgnoreWsChange={setIgnoreWs}
            onFallbackStateChange={(isFallback) => setCanToggleIgnoreWs(!isFallback)}
            onEmptyAutoFallback={handleEmptyDiffFallback}
            onSwitchToSource={handleSwitchToSource}
            refreshTick={refreshTick}
          />
        </FullscreenExitContext.Provider>
      ) : inlinePdf && file.data_base64 ? (
        <Suspense fallback={<div className={chrome.paneEmpty}>正在加载 PDF…</div>}>
          <PdfPreview base64={file.data_base64} onDownload={handleDownload} />
        </Suspense>
      ) : isPdf && pdfUrl ? (
        <iframe title={file.path} src={pdfUrl} className={styles.docFrame} />
      ) : (isImage || (isSvg && viewMode === "preview")) && imgSrc ? (
        <ImageZoomView
          src={imgSrc}
          alt={file.path}
          meta={`${isSvg ? "SVG" : file.mime_type} · ${formatBytes(file.size)}`}
          classNames={{
            stage: styles.imageStage,
            img: styles.imagePreview,
            meta: styles.imageMeta,
            lightboxBtn: styles.imageBtn,
          }}
          onOpenLightbox={() => openLightbox(isSvg ? (svgInlineHref ?? imgSrc) : imgSrc)}
        />
      ) : file.binary ? (
        <div className={chrome.paneEmpty}>
          {file.mime_type && file.truncated
            ? `文件超过 20 MB 预览上限（${formatBytes(file.size)}）`
            : `二进制文件 · ${formatBytes(file.size)}`}
        </div>
      ) : isCanvas && viewMode === "preview" ? (
        file.truncated ? (
          <div className={chrome.paneEmpty}>画布源文件超过完整预览上限，请查看源码</div>
        ) : (
          <Suspense fallback={<div className={chrome.paneEmpty}>正在加载画布…</div>}>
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
          <div className={chrome.paneEmpty}>HTML 已截断，无法安全预览完整页面，请下载原文件</div>
        ) : (
          <HtmlDoubleBuffer
            title={file.path}
            html={file.content}
            onOpenExternal={openExternalUrl}
            onCopyLink={handleCopyPreviewLink}
          />
        )
      ) : isMarkdown && viewMode === "preview" ? (
        <div className={styles.mdWrap}>
          <Markdown
            containerRef={mdRootRef}
            text={file.content}
            onOpenLink={openMdLink}
            onResolveImage={resolveMdImage}
            onPreviewImage={openLightbox}
            onCopy={writeClipboard}
          />
        </div>
      ) : isSvg && viewMode === "preview" ? (
        <div className={chrome.paneEmpty}>正在加载 SVG…</div>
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
        <FullscreenExitContext.Provider value={exitFullscreenForComposer}>
          <VirtualCodeLines
            sessionId={isAbsoluteFilePath(file.path) ? undefined : sessionId}
            filePath={file.path}
            lines={lines}
            sourceLength={displayedSource.length}
            lang={lang}
            targetLine={targetLine}
            endLine={endLine}
            jumpTick={props.jumpTick}
            matchedLineSet={matchedLineSet}
            activeSearchLine={activeSearchLine}
            searchJumpKey={safeHitIdx}
          />
        </FullscreenExitContext.Provider>
      )}
    </div>
  );
}
