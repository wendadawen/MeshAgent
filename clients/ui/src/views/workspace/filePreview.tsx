// 文件预览渲染器：HTML 安全沙箱预览、Markdown（含本地插图与内链跳转）、PDF、图片/SVG、CSV 表格、JSON 格式化、源码行号定位与全屏阅读。

import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { Button, IconButton } from "../../components/controls";
import { isNativeImeEvent } from "../../components/keys";
import { MenuItem, Popover } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { handleCanvasAction, loadCanvasData } from "../../state/canvas";
import { useMesh } from "../../state/store";
import { capabilities, currentHubEpoch, isHubEpoch } from "../../state/connection";
import { downloadWorkspaceFile } from "../../state/downloads";
import { reportError } from "../../state/errors";
import {
  handleMarkdownLink,
  isAbsoluteFilePath,
  resolveRelativeWorkspacePath,
} from "../../state/linkRouter";
import type { FileContent } from "../../state/types";
import { copyText, openLightbox, writeClipboard } from "../../state/ui";
import { readWorkspaceFile, setWorkspaceFileShared } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileSearchBar, findMatchingLineNumbers } from "./FileSearchBar";
import {
  base64ToBytes,
  EXT_LANG,
  fileExt,
  fileName,
  formatBytes,
  highlightLine,
  MAX_HIGHLIGHT_CHARS,
  MAX_HIGHLIGHT_LINES,
  parseDelimited,
} from "./filePreviewHelpers";
import styles from "./FilesTab.module.css";

const PdfPreview = lazy(() => import("./PdfPreview"));
const CanvasPreview = lazy(() => import("./canvas/CanvasPreview"));

export function FilePreviewPane(props: {
  sessionId: string;
  file: FileContent;
  highlightLine?: number;
  highlightEndLine?: number;
  canStepBack?: boolean;
  onBack: () => void;
  onRefresh: () => void;
}) {
  const { file, sessionId, highlightLine: targetLine, highlightEndLine } = props;
  const ext = fileExt(file.path);
  const isHtml = (ext === "html" || ext === "htm") && !file.binary;
  const isMarkdown = (ext === "md" || ext === "markdown" || ext === "mdx") && !file.binary;
  const isSvg = ext === "svg" && Boolean(file.data_base64);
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
  const mountedRef = useRef(true);
  const prevPathRef = useRef(file.path);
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
    const blob = new Blob([base64ToBytes(file.data_base64)], { type: "application/pdf" });
    const url = URL.createObjectURL(blob);
    setPdfUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [isPdf, inlinePdf, file.data_base64]);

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
            : null;
        cache.set(cacheKey, url);
        return url;
      } catch {
        if (alive()) cache.set(cacheKey, null);
        return null;
      }
    },
    [hubId, sessionId, file.path],
  );

  const handleDownload = () => {
    void downloadWorkspaceFile(sessionId, file.path, fileName(file.path));
  };
  const updateSharing = () => {
    const epoch = currentHubEpoch();
    const scope = scopeRef.current;
    const alive = () =>
      mountedRef.current &&
      isHubEpoch(epoch) &&
      scopeRef.current === scope &&
      useMesh.getState().hubId === scope.hubId;
    void setWorkspaceFileShared(sessionId, file.path, !file.shared_with_write)
      .then(() => {
        if (alive()) props.onRefresh();
      })
      .catch((err) => {
        if (alive()) reportError(err);
      });
  };

  const endLine = targetLine ? Math.max(targetLine, highlightEndLine ?? targetLine) : 0;
  const openMdLink = useCallback(
    (url: string) => handleMarkdownLink(sessionId, url, file.path),
    [sessionId, file.path],
  );

  const readCanvasData = useCallback(() => loadCanvasData(sessionId, file.path), [sessionId, file]);
  const onCanvasAction = useCallback(
    (action: Record<string, unknown>) => handleCanvasAction(sessionId, file.path, action),
    [sessionId, file.path],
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
        {file.truncated ? <span className={styles.truncChip}>已截断</span> : null}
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
                  props.onRefresh();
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
              {typeof file.shared_with_write === "boolean" ? (
                <MenuItem
                  icon="file"
                  label={
                    file.shared_with_write ? "取消读写 Link 文件授权" : "允许读写 Link 查看此文件"
                  }
                  onClick={() => {
                    closeMore();
                    updateSharing();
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

      {inlinePdf && file.data_base64 ? (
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
              onAction={onCanvasAction}
              onSource={() => setViewMode("source")}
            />
          </Suspense>
        )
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
                <span className={styles.lineNo}>{no}</span>
                <span className={styles.lineText}>{rendered}</span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
