// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { InlineSearchBar } from "../../components/InlineSearchBar";
import { Markdown } from "../../components/Markdown";
import { detectCodeLanguage } from "../../components/syntax";
import { extractCodeOutline } from "../../lib/codeOutline";
import { formatBytes } from "../../lib/format";
import { loadCanvasData } from "../../state/canvas";
import { capabilities, openExternalUrl } from "../../state/connection";
import { popNativeBrowserOverlay, pushNativeBrowserOverlay } from "../../state/desktopBrowser";
import { downloadWorkspaceFile } from "../../state/downloads";
import {
  canOpenDownloadOnClient,
  handleMarkdownLink,
  isAbsoluteFilePath,
  openHtmlPreviewLocalLink,
} from "../../state/linkRouter";
import { resolveCodeWrap, usePrefs } from "../../state/prefs";
import { toast, useMesh } from "../../state/store";
import type { FileContent } from "../../state/types";
import { copyText, openLightbox, writeClipboard } from "../../state/ui";
import { useNarrow } from "../hooks";
import { FileDiffView } from "./FileDiffView";
import { FilePreviewHeader } from "./FilePreviewHeader";
import { fileExt, fileName, parseDelimitedWithMeta } from "./filePreviewHelpers";
import type { ReviewSessionContext } from "./fileReviewHelpers";
import { HtmlDoubleBuffer } from "./HtmlDoubleBuffer";
import { ImageZoomView } from "./ImageZoomView";
import { FullscreenExitContext } from "./ReviewQuoteBar";
import { useFilePreviewSearch } from "./useFilePreviewSearch";
import { useMarkdownImages, usePreviewUrlState } from "./usePreviewAssets";
import { VirtualCodeLines } from "./VirtualCodeLines";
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
  scopeKey?: string;
  embeddedInSplit?: boolean;
  treePinned?: boolean;
  onToggleTree?: () => void;
  onSearchSymbol?: (symbol: string) => void;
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
  const isBinary = useMemo(
    () => file.binary || (!file.data_base64 && file.content.includes("\0")),
    [file.binary, file.data_base64, file.content],
  );
  const isHtml = (ext === "html" || ext === "htm") && !isBinary;
  const isMarkdown = (ext === "md" || ext === "markdown" || ext === "mdx") && !isBinary;
  const isSvgType = ext === "svg" || file.mime_type === "image/svg+xml";
  const hasSvgInline =
    isSvgType && !file.data_base64 && !isBinary && !file.truncated && Boolean(file.content);
  const isSvg = isSvgType && (Boolean(file.data_base64) || hasSvgInline);
  const isTable = (ext === "csv" || ext === "tsv") && !isBinary;
  const isJson = ext === "json" && !isBinary;
  const isCanvas = file.path.toLowerCase().endsWith(".canvas.tsx") && !isBinary;
  const hubId = useMesh((s) => s.hubId);
  const isPdf = file.mime_type === "application/pdf" && Boolean(file.data_base64);
  const inlinePdf = isPdf && capabilities().platform === "android";
  const isImage = Boolean(file.mime_type?.startsWith("image/") && file.data_base64 && isBinary);
  const isExternal = isAbsoluteFilePath(file.path);
  const parsedTable = useMemo(
    () =>
      isTable
        ? parseDelimitedWithMeta(file.content, ext === "tsv" ? "\t" : ",")
        : { rows: [], truncated: false },
    [isTable, file.content, ext],
  );
  // 二进制 SVG 与空 CSV/TSV 无可切换的富预览/源码对偶视图，避免顶栏按钮空转或锁死。
  const hasRichPreview =
    !props.deleted &&
    (isHtml ||
      isMarkdown ||
      (isSvg && !isBinary) ||
      (isTable && parsedTable.rows.length > 0) ||
      isCanvas);
  const canDiff = Boolean(
    !isBinary &&
    (props.deleted ||
      (!isExternal && (gitStatus || props.initialDiff || props.gitHeadSha || props.review)) ||
      props.fallbackDiff),
  );
  const resolveInitialMode = () =>
    (props.deleted || props.initialDiff) && canDiff
      ? "diff"
      : hasRichPreview && !targetLine
        ? "preview"
        : "source";

  const [viewMode, setViewMode] = useState<"preview" | "source" | "diff">(resolveInitialMode);
  const [diffAutoOpened, setDiffAutoOpened] = useState(Boolean(props.initialDiff && canDiff));
  const [diffFallbackNotice, setDiffFallbackNotice] = useState(false);
  const [refreshTick, setRefreshTick] = useState(0);
  const [prettyJson, setPrettyJson] = useState(false);
  const [outlineJump, setOutlineJump] = useState<{ line: number; tick: number } | null>(null);
  const [containerWidth, setContainerWidth] = useState(0);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const mdRootRef = useRef<HTMLDivElement | null>(null);
  const prevTargetLineRef = useRef(targetLine);
  const prevJumpTickRef = useRef(props.jumpTick);
  const narrow = useNarrow();
  const codeWrapPref = usePrefs((s) => s.codeWrap);
  const diffLayout = usePrefs((s) => s.diffLayout);
  const setPrefs = usePrefs((s) => s.set);
  const wordWrap = resolveCodeWrap(codeWrapPref, narrow);
  const canSplitDiff = containerWidth >= 760;
  const resolveMdImage = useMarkdownImages(hubId, sessionId, file.path, refreshTick);
  const isMdPreview = isMarkdown && viewMode === "preview";

  useLayoutEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    const sync = () =>
      setContainerWidth((prev) => (prev === el.clientWidth ? prev : el.clientWidth));
    sync();
    return observeElementResize(el, sync);
  }, []);

  const prettyJsonResult = useMemo(() => {
    if (!isJson || isBinary || file.truncated) return null;
    try {
      return JSON.stringify(JSON.parse(file.content), null, 2);
    } catch {
      return null;
    }
  }, [file.content, isBinary, file.truncated, isJson]);
  const canPrettyJson = prettyJsonResult !== null;
  useEffect(() => {
    if (prettyJson && !canPrettyJson) setPrettyJson(false);
  }, [prettyJson, canPrettyJson]);
  const displayedSource =
    isJson && prettyJson && prettyJsonResult !== null ? prettyJsonResult : file.content;

  // 统一剥离 CRLF 的行尾 `\r`，避免缩进参考线断裂与缩进宽度误判。
  const lines = useMemo(
    () => (isBinary ? [] : displayedSource.split(/\r?\n/)),
    [isBinary, displayedSource],
  );

  const switchToSourceMode = useCallback(() => setViewMode("source"), []);
  const ctrl = useFilePreviewSearch({
    sessionId,
    active,
    binary: isBinary,
    deleted: props.deleted,
    isMdPreview,
    viewMode,
    lines,
    fileContent: file.content,
    rootRef,
    mdRootRef,
    onSwitchToSourceForSearch: switchToSourceMode,
    onBack: props.onBack,
  });

  const prevFilePathRef = useRef(file.path);
  useEffect(() => {
    if (prevFilePathRef.current === file.path) return;
    prevFilePathRef.current = file.path;
    ctrl.closeSearch();
    setPrettyJson(false);
    setOutlineJump(null);
    setDiffAutoOpened(Boolean(props.initialDiff && canDiff));
    setDiffFallbackNotice(false);
    setViewMode(resolveInitialMode());
  }, [
    file.path,
    props.initialDiff,
    props.deleted,
    canDiff,
    hasRichPreview,
    targetLine,
    ctrl.closeSearch,
  ]);

  // 同文件重复点击行号链接或 Diff 审阅入口时不卸载重挂，按 jumpTick 平滑切到对应视图。
  useEffect(() => {
    const prevTick = prevJumpTickRef.current;
    prevJumpTickRef.current = props.jumpTick;
    const prev = prevTargetLineRef.current;
    prevTargetLineRef.current = targetLine;
    if (props.deleted && canDiff) {
      if (viewMode !== "diff") setViewMode("diff");
      return;
    }
    if (props.jumpTick !== undefined && props.jumpTick !== prevTick) {
      ctrl.closeSearch();
      setOutlineJump(null);
      setDiffAutoOpened(Boolean(props.initialDiff && canDiff));
      setDiffFallbackNotice(false);
      if (props.initialDiff && canDiff) return setViewMode("diff");
      return setViewMode(
        targetLine && targetLine >= 1 ? "source" : hasRichPreview ? "preview" : "source",
      );
    }
    if (targetLine && targetLine >= 1 && targetLine !== prev && viewMode !== "source") {
      setViewMode("source");
    }
  }, [
    targetLine,
    viewMode,
    props.jumpTick,
    props.initialDiff,
    props.deleted,
    canDiff,
    hasRichPreview,
    ctrl.closeSearch,
  ]);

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

  const effectiveViewMode = viewMode === "preview" && !hasRichPreview ? "source" : viewMode;
  const pdfState = usePreviewUrlState(
    active && isPdf && !inlinePdf ? file.data_base64 : null,
    "application/pdf",
  );
  const svgState = usePreviewUrlState(
    active && hasSvgInline && effectiveViewMode === "preview" ? file.content : null,
    "image/svg+xml",
  );
  const lang = useMemo(
    () => detectCodeLanguage(file.path, isBinary ? undefined : file.content),
    [file.path, isBinary, file.content],
  );
  const outlineSymbols = useMemo(
    () =>
      !isBinary && !props.deleted && (effectiveViewMode === "source" || isMarkdown)
        ? extractCodeOutline(lines, lang, file.path)
        : [],
    [isBinary, props.deleted, effectiveViewMode, isMarkdown, lines, lang, file.path],
  );
  const handleToggleWrap = useCallback(
    () => setPrefs({ codeWrap: !wordWrap }),
    [setPrefs, wordWrap],
  );
  const handleToggleDiffLayout = useCallback(
    () => setPrefs({ diffLayout: diffLayout === "split" ? "unified" : "split" }),
    [setPrefs, diffLayout],
  );
  const handleSelectOutline = useCallback((line: number) => {
    setOutlineJump((prev) => ({ line, tick: (prev?.tick ?? 0) + 1 }));
    setViewMode("source");
  }, []);
  const handleSelectDir = useCallback(
    (dirPath: string) => {
      if (!props.onSelectDir) return;
      ctrl.setFullscreen(false);
      props.onSelectDir(dirPath);
    },
    [props.onSelectDir, ctrl.setFullscreen],
  );
  const tableRows = isTable && effectiveViewMode === "preview" ? parsedTable.rows : [];
  const imgSrc =
    file.mime_type && file.data_base64
      ? `data:${file.mime_type};base64,${file.data_base64}`
      : isSvgType && file.data_base64
        ? `data:image/svg+xml;base64,${file.data_base64}`
        : svgState.url;

  const handleSetViewMode = useCallback(
    (next: "preview" | "source" | "diff") => {
      setDiffAutoOpened(false);
      setDiffFallbackNotice(false);
      if (next === "diff" || (next === "preview" && !isMarkdown)) ctrl.closeSearch();
      setViewMode(next);
    },
    [isMarkdown, ctrl.closeSearch],
  );
  const handleTogglePrettyJson = useCallback(() => {
    if (!prettyJson && !canPrettyJson) {
      toast("JSON 内容无效或已截断，无法格式化", "alert", "", "error");
      return;
    }
    setPrettyJson((v) => !v);
  }, [prettyJson, canPrettyJson]);
  const handleRefresh = useCallback(() => {
    setRefreshTick((t) => t + 1);
    props.onRefresh();
  }, [props.onRefresh]);
  const handleOpenPreviewExternal = useCallback((url: string) => {
    if (!canOpenDownloadOnClient(url)) {
      toast("该链接属于 Hub 本地地址，无法在当前 Link 打开", "alert", "", "error");
      return;
    }
    openExternalUrl(url);
  }, []);
  const handleOpenPreviewLocal = useCallback(
    (href: string) => openHtmlPreviewLocalLink(sessionId, href, file.path),
    [sessionId, file.path],
  );
  const handleCopyPreviewLink = useCallback((url: string) => copyText(url, "已复制链接"), []);
  const handleDownload = useCallback(
    () => void downloadWorkspaceFile(sessionId, file.path, fileName(file.path)),
    [sessionId, file.path],
  );
  const openMdLink = useCallback(
    (url: string) => handleMarkdownLink(sessionId, url, file.path),
    [sessionId, file.path],
  );
  const readCanvasData = useCallback(
    () => loadCanvasData(sessionId, file.path),
    [sessionId, file.path],
  );

  const activeTargetLine = outlineJump ? outlineJump.line : targetLine;
  const activeJumpTick = outlineJump ? 1_000_000 + outlineJump.tick : props.jumpTick;
  const safeEndLine = outlineJump
    ? outlineJump.line
    : typeof highlightEndLine === "number" && Number.isFinite(highlightEndLine)
      ? highlightEndLine
      : targetLine;
  const endLine =
    activeTargetLine && Number.isFinite(activeTargetLine) && activeTargetLine >= 1
      ? Math.max(activeTargetLine, safeEndLine ?? activeTargetLine)
      : 0;

  useEffect(() => {
    if (!ctrl.isFullscreen) return;
    pushNativeBrowserOverlay();
    return () => popNativeBrowserOverlay();
  }, [ctrl.isFullscreen]);

  return (
    <div
      ref={rootRef}
      tabIndex={-1}
      className={ctrl.isFullscreen ? `${chrome.root} ${styles.fullscreen}` : chrome.root}
      data-fullscreen-overlay={ctrl.isFullscreen || undefined}
      role={ctrl.isFullscreen ? "dialog" : undefined}
      aria-modal={ctrl.isFullscreen ? "true" : undefined}
      aria-label={ctrl.isFullscreen ? `全屏预览：${fileName(file.path)}` : undefined}
    >
      <FilePreviewHeader
        sessionId={sessionId}
        active={active}
        filePath={file.path}
        binary={isBinary}
        truncated={file.truncated}
        isExternal={isExternal}
        deleted={props.deleted}
        gitStatus={gitStatus}
        canDiff={canDiff}
        hasRichPreview={hasRichPreview}
        isJson={isJson}
        canPrettyJson={canPrettyJson}
        prettyJson={prettyJson && canPrettyJson}
        viewMode={effectiveViewMode}
        searchOpen={ctrl.searchOpen}
        isFullscreen={ctrl.isFullscreen}
        canStepBack={props.canStepBack}
        embeddedInSplit={props.embeddedInSplit}
        treePinned={props.treePinned}
        onToggleTree={props.onToggleTree}
        wordWrap={wordWrap}
        onToggleWrap={handleToggleWrap}
        outlineSymbols={outlineSymbols}
        onSelectOutline={handleSelectOutline}
        targetLine={activeTargetLine}
        highlightEndLine={outlineJump ? undefined : highlightEndLine}
        displayedSource={displayedSource}
        review={props.review}
        onStepReview={props.onStepReview}
        onBack={props.onBack}
        onExitFullscreen={() => ctrl.setFullscreen(false)}
        onExitFullscreenForComposer={ctrl.exitFullscreenForComposer}
        onEnterFullscreen={() => ctrl.setFullscreen(true)}
        onSelectDir={props.onSelectDir ? handleSelectDir : undefined}
        onSetViewMode={handleSetViewMode}
        onTogglePrettyJson={handleTogglePrettyJson}
        onToggleSearch={ctrl.toggleSearch}
        onRefresh={handleRefresh}
        onDownload={handleDownload}
      />

      {ctrl.searchOpen && !isBinary && !props.deleted ? (
        <InlineSearchBar
          query={ctrl.searchQuery}
          total={ctrl.searchTotal}
          activeIndex={ctrl.searchActiveIndex}
          placeholder="在文件内查找…"
          inputAriaLabel={isMdPreview ? "在渲染正文内查找" : "在文件内查找"}
          barAriaLabel={isMdPreview ? "Markdown 渲染态搜索" : "文件内搜索"}
          variant="boxed"
          clearable
          prevTitle="上一处（Shift+Enter）"
          nextTitle="下一处（Enter）"
          closeTitle="关闭搜索（Esc）"
          onChange={ctrl.setSearchQuery}
          onPrev={() => ctrl.stepSearch(-1)}
          onNext={() => ctrl.stepSearch(1)}
          onClose={ctrl.closeSearch}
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
        <FullscreenExitContext.Provider value={ctrl.exitFullscreenForComposer}>
          <FileDiffView
            sessionId={sessionId}
            path={file.path}
            gitPath={props.gitPath}
            pathInRepo={Boolean(props.gitPath)}
            preferStaged={Boolean(props.gitStaged)}
            deleted={props.deleted}
            gitBaseSha={props.gitBaseSha}
            gitHeadSha={props.gitHeadSha}
            fallbackDiff={props.fallbackDiff}
            autoOpened={diffAutoOpened}
            wordWrap={wordWrap}
            layout={canSplitDiff ? diffLayout : "unified"}
            canSplit={canSplitDiff}
            onToggleWrap={handleToggleWrap}
            onToggleLayout={handleToggleDiffLayout}
            onEmptyAutoFallback={handleEmptyDiffFallback}
            onSwitchToSource={handleSwitchToSource}
            refreshTick={refreshTick}
          />
        </FullscreenExitContext.Provider>
      ) : inlinePdf && file.data_base64 ? (
        <Suspense fallback={<div className={chrome.paneEmpty}>正在加载 PDF…</div>}>
          <PdfPreview base64={file.data_base64} active={active} />
        </Suspense>
      ) : isPdf && pdfState.url ? (
        <iframe title={file.path} src={pdfState.url} className={styles.docFrame} />
      ) : isPdf && !inlinePdf && pdfState.failed ? (
        <div className={chrome.paneEmpty}>PDF 文件数据无效或预览资源创建失败，请下载原文件查看</div>
      ) : (isImage || (isSvg && effectiveViewMode === "preview")) && imgSrc ? (
        <ImageZoomView
          src={imgSrc}
          alt={file.path}
          meta={`${isSvg ? "SVG" : file.mime_type} · ${formatBytes(file.size)}`}
          onOpenLightbox={() => openLightbox(imgSrc)}
        />
      ) : isBinary ? (
        <div className={chrome.paneEmpty}>
          {file.truncated
            ? `文件超过 20 MB 预览上限（${formatBytes(file.size)}）`
            : `二进制文件 · ${formatBytes(file.size)}`}
        </div>
      ) : isCanvas && effectiveViewMode === "preview" ? (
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
      ) : isHtml && effectiveViewMode === "preview" ? (
        file.truncated ? (
          <div className={chrome.paneEmpty}>HTML 已截断，无法安全预览完整页面，请下载原文件</div>
        ) : (
          <HtmlDoubleBuffer
            title={file.path}
            html={file.content}
            active={active}
            refreshTick={refreshTick}
            onOpenExternal={handleOpenPreviewExternal}
            onCopyLink={handleCopyPreviewLink}
            onOpenLocal={handleOpenPreviewLocal}
          />
        )
      ) : isMarkdown && effectiveViewMode === "preview" ? (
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
      ) : isSvg && effectiveViewMode === "preview" ? (
        <div className={chrome.paneEmpty}>
          {svgState.failed ? "SVG 预览资源创建失败，请切换到源码查看" : "正在加载 SVG…"}
        </div>
      ) : isTable && effectiveViewMode === "preview" && tableRows.length > 0 ? (
        <>
          {parsedTable.truncated ? (
            <div className={styles.diffNotice}>
              <span>表格仅展示前 200 行，可切换到源码或下载原文件查看完整内容</span>
            </div>
          ) : null}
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
        </>
      ) : (
        <FullscreenExitContext.Provider value={ctrl.exitFullscreenForComposer}>
          <VirtualCodeLines
            sessionId={isAbsoluteFilePath(file.path) ? undefined : sessionId}
            scopeKey={props.scopeKey}
            wordWrap={wordWrap}
            onSearchSymbol={props.onSearchSymbol}
            filePath={file.path}
            lines={lines}
            sourceLength={displayedSource.length}
            lang={lang}
            targetLine={activeTargetLine}
            endLine={endLine}
            jumpTick={activeJumpTick}
            matchedLineSet={ctrl.matchedLineSet}
            activeSearchLine={ctrl.activeSearchLine}
            searchJumpKey={ctrl.searchJumpKey}
          />
        </FullscreenExitContext.Provider>
      )}
    </div>
  );
}
