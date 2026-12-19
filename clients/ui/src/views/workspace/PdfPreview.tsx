// PDF.js 离线预览：离屏画布双缓冲渲染、透明可选文本层（拖选复制）、跨页关键词搜索高亮与目录大纲抽屉。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  getDocument,
  GlobalWorkerOptions,
  TextLayer,
  type PDFDocumentProxy,
  type RenderTask,
} from "pdfjs-dist/legacy/build/pdf.mjs";
import workerUrl from "pdfjs-dist/legacy/build/pdf.worker.min.mjs?url";
import { Icon } from "../../components/Icon";
import { observeElementResize } from "../../components/asyncHooks";
import { InlineSearchBar } from "../../components/InlineSearchBar";
import { Button, IconButton } from "../../components/controls";
import { base64ToBytes } from "../../state/bytes";
import { collectCrossNodeMatches } from "./markdownHighlight";
import styles from "./PdfPreview.module.css";
import chrome from "./workspaceChrome.module.css";

const MAX_RENDER_PIXELS = 12_000_000;
const MAX_RENDER_EDGE = 4096;
const MAX_OUTLINE_ITEMS = 200;
const MAX_SEARCH_CACHE_CHARS = 4_000_000;
const MAX_SEARCH_HITS = 2000;
const SEARCH_DEBOUNCE_MS = 180;
GlobalWorkerOptions.workerSrc = workerUrl;

function resourceUrl(directory: string) {
  const root = import.meta.env.DEV ? "/node_modules/pdfjs-dist/" : "./pdfjs/";
  return new URL(`${root}${directory}/`, document.baseURI).href;
}

interface OutlineNode {
  title: string;
  dest: unknown;
  items?: OutlineNode[];
}

type DestroyablePdfDoc = PDFDocumentProxy & { destroy?: () => Promise<void> };

interface FlatOutlineItem {
  id: string;
  title: string;
  level: number;
  dest: unknown;
}

interface PdfSearchHit {
  page: number;
  matchIndexInPage: number;
}

function flattenOutline(nodes: OutlineNode[] | null | undefined): FlatOutlineItem[] {
  if (!nodes || nodes.length === 0) return [];
  const out: FlatOutlineItem[] = [];
  const walk = (list: OutlineNode[], level: number) => {
    for (const node of list) {
      if (out.length >= MAX_OUTLINE_ITEMS) return;
      const title = (node.title ?? "").trim();
      if (title) {
        out.push({ id: `${out.length}-${level}`, title, level, dest: node.dest });
      }
      if (node.items && node.items.length > 0) {
        walk(node.items, level + 1);
      }
    }
  };
  walk(nodes, 0);
  return out;
}

async function resolveOutlinePage(pdf: PDFDocumentProxy, dest: unknown): Promise<number | null> {
  try {
    const resolved =
      typeof dest === "string" ? await pdf.getDestination(dest) : Array.isArray(dest) ? dest : null;
    if (!resolved || resolved.length === 0) return null;
    const ref = resolved[0] as Parameters<PDFDocumentProxy["getPageIndex"]>[0];
    if (typeof ref === "number" && Number.isFinite(ref)) {
      return Math.min(pdf.numPages, Math.max(1, ref + 1));
    }
    const idx = await pdf.getPageIndex(ref);
    return Math.min(pdf.numPages, Math.max(1, idx + 1));
  } catch {
    return null;
  }
}

function outlineLevelClass(level: number): string {
  if (level <= 0) return styles.outlineL0 ?? "";
  if (level === 1) return styles.outlineL1 ?? "";
  if (level === 2) return styles.outlineL2 ?? "";
  return styles.outlineL3 ?? "";
}

function applyTextLayerHighlights(
  container: HTMLDivElement | null,
  query: string,
  activeMatchIndexInPage: number | null,
) {
  if (!container) return;
  const hitCls = styles.textHit ?? "";
  const activeCls = styles.textHitActive ?? "";
  const spans = container.querySelectorAll("span");
  spans.forEach((span) => {
    if (hitCls) span.classList.remove(hitCls);
    if (activeCls) span.classList.remove(activeCls);
  });
  if (!query.trim()) return;
  // 与跨页文本提取保持一致的 `" "` 节点拼接策略，确保跨 span 短语与同 span 多命中精确映射。
  const matches = collectCrossNodeMatches(container, query, { separatorBetweenNodes: " " });
  let activeSpan: HTMLElement | null = null;
  for (let i = 0; i < matches.length; i += 1) {
    const match = matches[i]!;
    const isTarget = activeMatchIndexInPage !== null && i === activeMatchIndexInPage;
    for (const textNode of match.nodes) {
      const span = textNode.parentElement?.closest("span") ?? textNode.parentElement;
      if (!span) continue;
      if (hitCls) span.classList.add(hitCls);
      if (isTarget) {
        if (activeCls) span.classList.add(activeCls);
        if (!activeSpan) activeSpan = span;
      }
    }
  }
  if (activeSpan) {
    activeSpan.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }
}

export default function PdfPreview(props: { base64: string; onDownload: () => void }) {
  const [loaded, setLoaded] = useState<{ data: string; pdf: PDFDocumentProxy } | null>(null);
  const pdf = loaded?.data === props.base64 ? loaded.pdf : null;
  const pdfRef = useRef<PDFDocumentProxy | null>(null);
  pdfRef.current = pdf;
  const outlineSeqRef = useRef(0);
  const [page, setPage] = useState(1);
  const [zoom, setZoom] = useState(100);
  const [error, setError] = useState<string | null>(null);
  const [width, setWidth] = useState(0);
  const [outline, setOutline] = useState<FlatOutlineItem[]>([]);
  const [outlineOpen, setOutlineOpen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchHits, setSearchHits] = useState<PdfSearchHit[]>([]);
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [rendered, setRendered] = useState<{
    pdf: PDFDocumentProxy;
    page: number;
    width: number;
    zoom: number;
  } | null>(null);
  const [textLayerTick, setTextLayerTick] = useState(0);

  const rendering =
    !rendered ||
    rendered.pdf !== pdf ||
    rendered.page !== page ||
    rendered.width !== width ||
    rendered.zoom !== zoom;

  const scrollRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const textLayerRef = useRef<HTMLDivElement>(null);
  const currentPageRef = useRef(page);
  currentPageRef.current = page;
  const pageTextCacheRef = useRef<Map<number, string>>(new Map());
  const searchCacheCharsRef = useRef(0);

  // 加载 PDF 文档与目录大纲（切换文件时重置搜索态）。
  useEffect(() => {
    let disposed = false;
    outlineSeqRef.current += 1;
    setLoaded(null);
    setRendered(null);
    setPage(1);
    setError(null);
    setOutline([]);
    setOutlineOpen(false);
    setSearchOpen(false);
    setSearchQuery("");
    setSearchHits([]);
    setActiveHitIdx(0);
    pageTextCacheRef.current = new Map();
    searchCacheCharsRef.current = 0;

    let task: ReturnType<typeof getDocument>;
    let resolvedDoc: DestroyablePdfDoc | null = null;
    try {
      // 变量承接参数，避免 pdf.js 类型未声明 isEvalSupported 时被多余属性检查拒绝。
      const source = {
        data: base64ToBytes(props.base64),
        cMapUrl: resourceUrl("cmaps"),
        cMapPacked: true,
        standardFontDataUrl: resourceUrl("standard_fonts"),
        wasmUrl: resourceUrl("wasm"),
        iccUrl: resourceUrl("iccs"),
        enableXfa: false,
        isEvalSupported: false,
      };
      task = getDocument(source);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      return;
    }
    void task.promise.then(
      (doc) => {
        const destroyable = doc as DestroyablePdfDoc;
        if (disposed) {
          if (typeof destroyable.destroy === "function") {
            void destroyable.destroy().catch(() => undefined);
          }
          return;
        }
        resolvedDoc = destroyable;
        setLoaded({ data: props.base64, pdf: doc });
        if (typeof doc.getOutline === "function") {
          void doc.getOutline().then(
            (rawOutline) => {
              if (!disposed) {
                setOutline(flattenOutline(rawOutline as OutlineNode[] | null));
              }
            },
            () => undefined,
          );
        }
      },
      (err: unknown) => {
        if (!disposed) {
          setError(err instanceof Error ? err.message : String(err));
        }
      },
    );
    return () => {
      disposed = true;
      outlineSeqRef.current += 1;
      pdfRef.current = null;
      const docToDestroy = resolvedDoc;
      resolvedDoc = null;
      if (docToDestroy && typeof docToDestroy.destroy === "function") {
        void docToDestroy.destroy().catch(() => undefined);
      }
      void task.destroy().catch(() => undefined);
    };
  }, [props.base64]);

  const bindCanvas = useCallback((el: HTMLCanvasElement | null) => {
    if (!el && canvasRef.current) {
      canvasRef.current.width = 0;
      canvasRef.current.height = 0;
    }
    canvasRef.current = el;
  }, []);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const measure = () => setWidth(el.clientWidth);
    measure();
    return observeElementResize(el, measure);
  }, []);

  // 离屏 Canvas 渲染 + 叠加透明可选文本层。
  useEffect(() => {
    if (!pdf || width <= 0) return;
    let disposed = false;
    let renderTask: RenderTask | undefined;
    let textLayer: TextLayer | undefined;
    let offscreen: HTMLCanvasElement | null = null;
    const releaseOffscreen = () => {
      if (!offscreen) return;
      offscreen.width = 0;
      offscreen.height = 0;
      offscreen = null;
    };
    setError(null);
    void (async () => {
      let pdfPage: Awaited<ReturnType<PDFDocumentProxy["getPage"]>> | undefined;
      try {
        pdfPage = await pdf.getPage(page);
        if (disposed) return;
        const natural = pdfPage.getViewport({ scale: 1 });
        if (!(natural.width > 0) || !(natural.height > 0)) {
          throw new Error("PDF 页面尺寸无效");
        }
        const dpr = Math.min(3, Math.max(1, window.devicePixelRatio || 1));
        const scale = Math.min(
          (width * dpr * zoom) / (natural.width * 100),
          MAX_RENDER_EDGE / natural.width,
          MAX_RENDER_EDGE / natural.height,
          Math.sqrt(MAX_RENDER_PIXELS / (natural.width * natural.height)),
        );
        const viewport = pdfPage.getViewport({ scale });
        // 离屏渲染完成再替换画面，快速翻页与窗口调整不会争用同一个 canvas。
        offscreen = document.createElement("canvas");
        offscreen.width = Math.max(1, Math.ceil(viewport.width));
        offscreen.height = Math.max(1, Math.ceil(viewport.height));
        renderTask = pdfPage.render({ canvas: offscreen, viewport });
        await renderTask.promise;
        if (disposed || !canvasRef.current || !stageRef.current || !offscreen) return;
        const canvas = canvasRef.current;
        canvas.width = offscreen.width;
        canvas.height = offscreen.height;
        const context = canvas.getContext("2d");
        if (!context) throw new Error("无法创建页面渲染画布");
        context.drawImage(offscreen, 0, 0);
        releaseOffscreen();
        stageRef.current.style.setProperty("--pdf-width", `${zoom}%`);
        setRendered({ pdf, page, width, zoom });

        const textHost = textLayerRef.current;
        if (textHost && typeof pdfPage.getTextContent === "function") {
          try {
            if (typeof TextLayer === "function") {
              textHost.replaceChildren();
              // 文本层缩放严格对齐画布 CSS 显示宽度（不受像素/边长上限钳制影响），消除高 DPR/高倍缩放偏移。
              const cssScale = Math.max(0.01, (width * zoom) / (natural.width * 100));
              textHost.style.setProperty("--total-scale-factor", String(cssScale));
              const textContent = await pdfPage.getTextContent();
              if (!disposed) {
                const cssViewport = pdfPage.getViewport({ scale: cssScale });
                textLayer = new TextLayer({
                  textContentSource: textContent,
                  container: textHost,
                  viewport: cssViewport,
                });
                await textLayer.render();
                if (!disposed) setTextLayerTick((t) => t + 1);
              }
            }
          } catch {
            // 文本层失败不阻塞画布渲染。
          }
        }
      } catch (err) {
        if (!disposed) {
          setError(err instanceof Error ? err.message : String(err));
        }
      } finally {
        releaseOffscreen();
        pdfPage?.cleanup();
      }
    })();
    return () => {
      disposed = true;
      renderTask?.cancel();
      textLayer?.cancel();
      releaseOffscreen();
    };
  }, [pdf, page, width, zoom]);

  // 跨页关键词搜索（带 180ms 防抖、4MB 缓存上限，且不清理当前展示页资源）。
  useEffect(() => {
    const needle = searchQuery.trim().toLowerCase();
    if (!pdf || !searchOpen || !needle) {
      setSearchHits([]);
      setActiveHitIdx(0);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      void (async () => {
        const hits: PdfSearchHit[] = [];
        for (let p = 1; p <= pdf.numPages; p += 1) {
          if (cancelled || hits.length >= MAX_SEARCH_HITS) break;
          let text = pageTextCacheRef.current.get(p);
          if (text === undefined) {
            try {
              const pdfPage = await pdf.getPage(p);
              const content = await pdfPage.getTextContent();
              // 跳过当前展示页的 cleanup，避免释放正在渲染或显示的页面资源。
              if (p !== currentPageRef.current) pdfPage.cleanup();
              text = content.items
                .map((item) => ("str" in item ? item.str : ""))
                .filter((str) => str.length > 0)
                .join(" ")
                .toLowerCase();
              if (searchCacheCharsRef.current + text.length <= MAX_SEARCH_CACHE_CHARS) {
                pageTextCacheRef.current.set(p, text);
                searchCacheCharsRef.current += text.length;
              }
            } catch {
              text = "";
            }
          }
          if (cancelled) return;
          let offset = 0;
          let matchIndexInPage = 0;
          while (offset <= text.length - needle.length && hits.length < MAX_SEARCH_HITS) {
            const idx = text.indexOf(needle, offset);
            if (idx < 0) break;
            hits.push({ page: p, matchIndexInPage });
            matchIndexInPage += 1;
            offset = idx + Math.max(1, needle.length);
          }
        }
        if (!cancelled) {
          setSearchHits(hits);
          setActiveHitIdx(0);
          const firstHit = hits[0];
          if (firstHit) {
            outlineSeqRef.current += 1;
            setPage(firstHit.page);
          }
        }
      })();
    }, SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [pdf, searchOpen, searchQuery]);

  const safeHitIdx = searchHits.length > 0 ? activeHitIdx % searchHits.length : 0;
  const activeHit = searchHits[safeHitIdx] ?? null;

  // 当前页渲染完成或搜索状态变化时刷新文本层命中高亮。
  useEffect(() => {
    if (rendering) return;
    if (!searchOpen || !searchQuery.trim()) {
      applyTextLayerHighlights(textLayerRef.current, "", null);
      return;
    }
    const pageHit = activeHit && activeHit.page === page ? activeHit.matchIndexInPage : null;
    applyTextLayerHighlights(textLayerRef.current, searchQuery, pageHit);
  }, [rendering, searchOpen, searchQuery, activeHit, page, textLayerTick]);

  const changePage = useCallback((next: number) => {
    outlineSeqRef.current += 1;
    setPage(next);
    scrollRef.current?.scrollTo?.({ top: 0 });
  }, []);

  const jumpToHit = useCallback(
    (nextIdx: number) => {
      if (searchHits.length === 0) return;
      const wrapped = ((nextIdx % searchHits.length) + searchHits.length) % searchHits.length;
      setActiveHitIdx(wrapped);
      const hit = searchHits[wrapped];
      if (hit && hit.page !== page) {
        outlineSeqRef.current += 1;
        setPage(hit.page);
      }
    },
    [searchHits, page],
  );

  const hasOutline = outline.length > 0;
  const outlineTitle = useMemo(() => `目录 (${outline.length})`, [outline.length]);

  return (
    <div className={chrome.paneFlex}>
      {pdf ? (
        <div className={styles.toolbar}>
          {hasOutline ? (
            <IconButton
              size="sm"
              title="文档目录"
              active={outlineOpen}
              onClick={() => setOutlineOpen((v) => !v)}
            >
              <Icon name="sidebar" size={14} />
            </IconButton>
          ) : null}
          <IconButton title="上一页" disabled={page <= 1} onClick={() => changePage(page - 1)}>
            <Icon name="chevR" className={styles.prev} />
          </IconButton>
          <span>
            {page} / {pdf.numPages}
          </span>
          <IconButton
            title="下一页"
            disabled={page >= pdf.numPages}
            onClick={() => changePage(page + 1)}
          >
            <Icon name="chevR" />
          </IconButton>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            aria-label="缩小"
            disabled={zoom <= 50}
            onClick={() => setZoom((v) => Math.max(50, v - 25))}
          >
            −
          </Button>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            title="恢复适应宽度"
            onClick={() => setZoom(100)}
          >
            {zoom}%
          </Button>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            aria-label="放大"
            disabled={zoom >= 300}
            onClick={() => setZoom((v) => Math.min(300, v + 25))}
          >
            +
          </Button>
          <IconButton
            size="sm"
            title="搜索 PDF"
            active={searchOpen}
            onClick={() => {
              if (searchOpen) {
                setSearchOpen(false);
                setSearchQuery("");
              } else {
                setSearchOpen(true);
              }
            }}
          >
            <Icon name="search" size={13} />
          </IconButton>
          <IconButton title="下载 PDF" onClick={props.onDownload}>
            <Icon name="download" size={14} />
          </IconButton>
        </div>
      ) : null}

      {pdf && searchOpen ? (
        <InlineSearchBar
          query={searchQuery}
          total={searchHits.length}
          activeIndex={safeHitIdx}
          placeholder="在 PDF 中查找…"
          inputAriaLabel="在 PDF 中查找"
          barAriaLabel="PDF 搜索"
          variant="boxed"
          clearable
          onChange={setSearchQuery}
          onPrev={() => jumpToHit(safeHitIdx - 1)}
          onNext={() => jumpToHit(safeHitIdx + 1)}
          onClose={() => {
            setSearchOpen(false);
            setSearchQuery("");
          }}
        />
      ) : null}

      <div className={styles.body}>
        {hasOutline && outlineOpen ? (
          <nav className={styles.outline} aria-label="PDF 目录大纲">
            <div className={styles.outlineTitle}>{outlineTitle}</div>
            {outline.map((item) => (
              <button
                key={item.id}
                type="button"
                className={`${styles.outlineItem} ${outlineLevelClass(item.level)}`}
                title={item.title}
                onClick={() => {
                  if (!pdf) return;
                  const seq = ++outlineSeqRef.current;
                  void resolveOutlinePage(pdf, item.dest).then((targetPage) => {
                    if (outlineSeqRef.current === seq && pdfRef.current === pdf && targetPage) {
                      changePage(targetPage);
                    }
                  });
                }}
              >
                {item.title}
              </button>
            ))}
          </nav>
        ) : null}

        <div ref={scrollRef} className={styles.scroll} aria-busy={rendering && !error}>
          {error ? (
            <div className={chrome.paneEmpty} role="alert">
              PDF 预览失败：{error}
            </div>
          ) : null}
          {rendering && !error ? <div className={chrome.paneEmpty}>正在加载 PDF…</div> : null}
          <div ref={stageRef} className={styles.pageStage} hidden={rendering || Boolean(error)}>
            <canvas
              ref={bindCanvas}
              aria-label={`PDF 第 ${page} 页`}
              className={styles.page}
              hidden={rendering || Boolean(error)}
            />
            <div ref={textLayerRef} className={styles.textLayer} aria-label="PDF 可选文本层" />
          </div>
        </div>
      </div>
    </div>
  );
}
