// PDF.js 离线预览：离屏画布双缓冲渲染、透明可选文本层（拖选复制）、跨页关键词搜索高亮与目录大纲抽屉。

import { useCallback, useEffect, useRef, useState } from "react";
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
import { errorLine } from "../../state/errors";
import { base64ToBytes } from "../../lib/bytes";
import {
  acquirePage,
  cleanupIdlePage,
  flattenOutline,
  type OutlineNode,
  releasePage,
  usePdfNavigation,
} from "./usePdfNavigation";
import styles from "./PdfPreview.module.css";
import chrome from "./workspaceChrome.module.css";

const MAX_RENDER_PIXELS = 12_000_000;
const MAX_RENDER_EDGE = 4096;
GlobalWorkerOptions.workerSrc = workerUrl;

function resourceUrl(directory: string) {
  const root = import.meta.env.DEV ? "/node_modules/pdfjs-dist/" : "./pdfjs/";
  return new URL(`${root}${directory}/`, document.baseURI).href;
}

type DestroyablePdfDoc = PDFDocumentProxy & { destroy?: () => Promise<void> };

function isPdfPasswordError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const rec = err as { name?: unknown; code?: unknown };
  return rec.name === "PasswordException" || rec.code === 1 || rec.code === 2;
}

const OUTLINE_LEVELS = [styles.outlineL0, styles.outlineL1, styles.outlineL2, styles.outlineL3];
const outlineLevelClass = (level: number) => OUTLINE_LEVELS[Math.min(3, Math.max(0, level))] ?? "";

export default function PdfPreview(props: {
  base64: string;
  active?: boolean;
  fullscreen?: boolean;
}) {
  const active = props.active ?? true;
  const [loaded, setLoaded] = useState<{ data: string; pdf: PDFDocumentProxy } | null>(null);
  const pdf = loaded?.data === props.base64 ? loaded.pdf : null;
  const pdfRef = useRef<PDFDocumentProxy | null>(null);
  pdfRef.current = pdf;
  const mountedRef = useRef(true);
  const [page, setPage] = useState(1);
  const [zoom, setZoom] = useState(100);
  const [error, setError] = useState<string | null>(null);
  const [passwordNeededFor, setPasswordNeededFor] = useState<string | null>(null);
  const passwordNeeded = passwordNeededFor === props.base64;
  const [passwordDraftEntry, setPasswordDraftEntry] = useState<{ data: string; value: string }>({
    data: props.base64,
    value: "",
  });
  const passwordDraft = passwordDraftEntry.data === props.base64 ? passwordDraftEntry.value : "";
  const [passwordEntry, setPasswordEntry] = useState<{ data: string; value: string } | null>(null);
  const password = passwordEntry?.data === props.base64 ? passwordEntry.value : null;
  const [reloadTick, setReloadTick] = useState(0);
  const [width, setWidth] = useState(0);
  const [rendered, setRendered] = useState<{
    pdf: PDFDocumentProxy;
    page: number;
    width: number;
    zoom: number;
  } | null>(null);
  const [textLayerTick, setTextLayerTick] = useState(0);

  const hasPages = Boolean(pdf && pdf.numPages > 0);
  const rendering =
    hasPages &&
    (!rendered ||
      rendered.pdf !== pdf ||
      rendered.page !== page ||
      rendered.width !== width ||
      rendered.zoom !== zoom);

  const bodyRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const textLayerRef = useRef<HTMLDivElement>(null);
  const currentPageRef = useRef(page);
  currentPageRef.current = page;

  const selectPageWithScroll = useCallback((next: number) => {
    setPage(next);
    scrollRef.current?.scrollTo?.({ top: 0 });
  }, []);

  const nav = usePdfNavigation({
    pdf,
    pdfRef,
    page,
    currentPageRef,
    active,
    fullscreen: props.fullscreen,
    rendering,
    textLayerTick,
    textLayerRef,
    onSelectPage: selectPageWithScroll,
    onJumpPage: setPage,
  });
  const resetNavigation = nav.resetForDocument;
  const setOutline = nav.setOutline;
  const bumpOutlineSeq = nav.bumpOutlineSeq;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 加载 PDF 文档与目录大纲（切换文件时重置搜索态与缩放比，且密码状态严格绑定 base64 绝不跨文件泄漏）。
  useEffect(() => {
    let disposed = false;
    resetNavigation();
    setLoaded(null);
    setRendered(null);
    setPage(1);
    setZoom(100);
    setError(null);
    setPasswordNeededFor((cur) => (cur === props.base64 ? null : cur));

    let task: ReturnType<typeof getDocument>;
    let resolvedDoc: DestroyablePdfDoc | null = null;
    try {
      // 变量承接参数，避免 pdf.js 类型未声明 isEvalSupported 时被多余属性检查拒绝。
      const source = {
        data: base64ToBytes(props.base64),
        ...(password !== null ? { password } : {}),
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
      setError(errorLine(err));
      return;
    }
    void task.promise.then(
      (doc) => {
        const destroyable = doc as DestroyablePdfDoc;
        if (disposed) {
          void destroyable.destroy?.().catch(() => undefined);
          return;
        }
        resolvedDoc = destroyable;
        setLoaded({ data: props.base64, pdf: doc });
        void doc.getOutline?.().then(
          (raw) => {
            if (!disposed) setOutline(flattenOutline(raw as OutlineNode[] | null));
          },
          () => undefined,
        );
      },
      (err: unknown) => {
        if (disposed) return;
        if (isPdfPasswordError(err)) {
          setPasswordNeededFor(props.base64);
          setError(password !== null ? "密码不正确，请重试" : "该 PDF 已加密，请输入密码解锁");
          return;
        }
        setError(errorLine(err));
      },
    );
    return () => {
      disposed = true;
      bumpOutlineSeq();
      pdfRef.current = null;
      const docToDestroy = resolvedDoc;
      resolvedDoc = null;
      void docToDestroy?.destroy?.().catch(() => undefined);
      void task.destroy().catch(() => undefined);
    };
  }, [props.base64, password, reloadTick, resetNavigation, setOutline, bumpOutlineSeq]);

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

  // 仅在切页、切文档或组件卸载且无在途引用时释放旧展示页缓存，避免与缩放或并发搜索冲突。
  useEffect(() => {
    return () => {
      cleanupIdlePage(pdf, page);
    };
  }, [pdf, page]);

  // 离屏 Canvas 渲染 + 叠加透明可选文本层。
  useEffect(() => {
    if (!pdf || pdf.numPages <= 0 || width <= 0) return;
    let disposed = false;
    let acquired = false;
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
      try {
        const pdfPage = await acquirePage(pdf, page);
        acquired = true;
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
        if (
          textHost &&
          typeof pdfPage.getTextContent === "function" &&
          typeof TextLayer === "function"
        ) {
          try {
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
          } catch {
            // 文本层失败不阻塞画布渲染。
          }
        }
      } catch (err) {
        if (!disposed) {
          setError(errorLine(err));
        }
      } finally {
        releaseOffscreen();
        if (acquired) {
          const stillSamePage =
            mountedRef.current && pdfRef.current === pdf && currentPageRef.current === page;
          releasePage(pdf, page, stillSamePage);
        }
      }
    })();
    return () => {
      disposed = true;
      renderTask?.cancel();
      textLayer?.cancel();
      releaseOffscreen();
    };
  }, [pdf, page, width, zoom]);

  const changePage = useCallback(
    (next: number) => {
      bumpOutlineSeq();
      selectPageWithScroll(next);
    },
    [bumpOutlineSeq, selectPageWithScroll],
  );

  const hasOutline = nav.outline.length > 0;

  return (
    <div className={chrome.paneFlex}>
      {pdf ? (
        <div className={styles.toolbar}>
          {hasOutline ? (
            <Button
              size="xs"
              variant={nav.outlineOpen ? "primary" : "ghost"}
              title="文档目录"
              aria-pressed={nav.outlineOpen}
              onClick={() => nav.setOutlineOpen((v) => !v)}
            >
              <Icon name="sidebar" size={13} />
              目录
            </Button>
          ) : null}
          <IconButton
            title="上一页"
            disabled={!hasPages || page <= 1}
            onClick={() => changePage(page - 1)}
          >
            <Icon name="chevR" className={styles.prev} />
          </IconButton>
          <span>
            {hasPages ? page : 0} / {Math.max(0, pdf.numPages)}
          </span>
          <IconButton
            title="下一页"
            disabled={!hasPages || page >= pdf.numPages}
            onClick={() => changePage(page + 1)}
          >
            <Icon name="chevR" />
          </IconButton>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            aria-label="缩小"
            disabled={!hasPages || zoom <= 50}
            onClick={() => setZoom((v) => Math.max(50, v - 25))}
          >
            −
          </Button>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            title="恢复适应宽度"
            disabled={!hasPages}
            onClick={() => setZoom(100)}
          >
            {zoom}%
          </Button>
          <Button
            size="xs"
            variant="ghost"
            className={styles.zoomBtn}
            aria-label="放大"
            disabled={!hasPages || zoom >= 300}
            onClick={() => setZoom((v) => Math.min(300, v + 25))}
          >
            +
          </Button>
          <IconButton
            size="sm"
            title="搜索 PDF"
            disabled={!hasPages}
            active={nav.searchOpen}
            onClick={() => (nav.searchOpen ? nav.closeSearch() : nav.setSearchOpen(true))}
          >
            <Icon name="search" size={13} />
          </IconButton>
        </div>
      ) : null}

      {pdf && nav.searchOpen ? (
        <InlineSearchBar
          query={nav.searchQuery}
          total={nav.searchHits.length}
          activeIndex={nav.safeHitIdx}
          placeholder="在 PDF 中查找…"
          inputAriaLabel="在 PDF 中查找"
          barAriaLabel="PDF 搜索"
          variant="boxed"
          clearable
          onChange={nav.setSearchQuery}
          onPrev={() => nav.jumpToHit(nav.safeHitIdx - 1)}
          onNext={() => nav.jumpToHit(nav.safeHitIdx + 1)}
          onClose={nav.closeSearch}
        />
      ) : null}

      <div ref={bodyRef} className={styles.body}>
        {hasOutline && nav.outlineOpen ? (
          <nav className={styles.outline} aria-label="PDF 目录大纲">
            <div className={styles.outlineTitle}>{nav.outlineTitle}</div>
            {nav.outline.map((item) => (
              <button
                key={item.id}
                type="button"
                className={`${styles.outlineItem} ${outlineLevelClass(item.level)}`}
                title={item.title}
                onClick={() => nav.selectOutlineItem(item, bodyRef.current?.clientWidth || width)}
              >
                {item.title}
              </button>
            ))}
          </nav>
        ) : null}

        <div ref={scrollRef} className={styles.scroll} aria-busy={rendering && !error}>
          {error ? (
            <div className={`${chrome.paneEmpty} ${styles.errorState}`} role="alert">
              <span>PDF 预览失败：{error}</span>
              {passwordNeeded ? (
                <form
                  className={styles.unlockForm}
                  onSubmit={(e) => {
                    e.preventDefault();
                    setPasswordEntry({ data: props.base64, value: passwordDraft });
                    setReloadTick((t) => t + 1);
                  }}
                >
                  <input
                    type="password"
                    className={styles.passwordInput}
                    aria-label="PDF 解锁密码"
                    placeholder="输入密码…"
                    value={passwordDraft}
                    onChange={(e) =>
                      setPasswordDraftEntry({ data: props.base64, value: e.target.value })
                    }
                  />
                  <Button size="xs" variant="primary" type="submit">
                    解锁
                  </Button>
                </form>
              ) : null}
              <Button size="xs" variant="ghost" onClick={() => setReloadTick((t) => t + 1)}>
                重试
              </Button>
            </div>
          ) : null}
          {pdf && pdf.numPages <= 0 && !error ? (
            <div className={chrome.paneEmpty}>PDF 文件暂无页面</div>
          ) : null}
          {rendering && !error ? <div className={chrome.paneEmpty}>正在加载 PDF…</div> : null}
          <div
            ref={stageRef}
            className={styles.pageStage}
            hidden={!hasPages || rendering || Boolean(error)}
          >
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
