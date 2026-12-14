// PDF.js 离线单页预览：原生 WebView 不支持 PDF 时使用独立解析 Worker 与可取消的画布渲染。

import { useEffect, useRef, useState } from "react";
import {
  getDocument,
  GlobalWorkerOptions,
  type PDFDocumentProxy,
  type RenderTask,
} from "pdfjs-dist/legacy/build/pdf.mjs";
import workerUrl from "pdfjs-dist/legacy/build/pdf.worker.min.mjs?url";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { base64ToBytes } from "./filePreviewHelpers";
import styles from "./PdfPreview.module.css";

const MAX_RENDER_PIXELS = 12_000_000;
const MAX_RENDER_EDGE = 4096;
GlobalWorkerOptions.workerSrc = workerUrl;

function resourceUrl(directory: string) {
  const root = import.meta.env.DEV ? "/node_modules/pdfjs-dist/" : "./pdfjs/";
  return new URL(`${root}${directory}/`, document.baseURI).href;
}

export default function PdfPreview(props: { base64: string; onDownload: () => void }) {
  const [loaded, setLoaded] = useState<{ data: string; pdf: PDFDocumentProxy } | null>(null);
  const pdf = loaded?.data === props.base64 ? loaded.pdf : null;
  const [page, setPage] = useState(1);
  const [zoom, setZoom] = useState(100);
  const [error, setError] = useState<string | null>(null);
  const [width, setWidth] = useState(0);
  const [rendered, setRendered] = useState<{
    pdf: PDFDocumentProxy;
    page: number;
    width: number;
    zoom: number;
  } | null>(null);
  const rendering =
    !rendered ||
    rendered.pdf !== pdf ||
    rendered.page !== page ||
    rendered.width !== width ||
    rendered.zoom !== zoom;
  const scrollRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    let disposed = false;
    setLoaded(null);
    setRendered(null);
    setPage(1);
    setError(null);
    let task: ReturnType<typeof getDocument>;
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
      (document) => {
        if (!disposed) setLoaded({ data: props.base64, pdf: document });
      },
      (err: unknown) => {
        if (!disposed) {
          setError(err instanceof Error ? err.message : String(err));
        }
      },
    );
    return () => {
      disposed = true;
      void task.destroy().catch(() => undefined);
    };
  }, [props.base64]);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const measure = () => setWidth(el.clientWidth);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!pdf || width <= 0) return;
    let disposed = false;
    let renderTask: RenderTask | undefined;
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
        const offscreen = document.createElement("canvas");
        offscreen.width = Math.max(1, Math.ceil(viewport.width));
        offscreen.height = Math.max(1, Math.ceil(viewport.height));
        renderTask = pdfPage.render({ canvas: offscreen, viewport });
        await renderTask.promise;
        if (disposed || !canvasRef.current) return;
        const canvas = canvasRef.current;
        canvas.width = offscreen.width;
        canvas.height = offscreen.height;
        const context = canvas.getContext("2d");
        if (!context) throw new Error("无法创建页面渲染画布");
        context.drawImage(offscreen, 0, 0);
        canvas.style.setProperty("--pdf-width", `${zoom}%`);
        setRendered({ pdf, page, width, zoom });
      } catch (err) {
        if (!disposed) {
          setError(err instanceof Error ? err.message : String(err));
        }
      } finally {
        pdfPage?.cleanup();
      }
    })();
    return () => {
      disposed = true;
      renderTask?.cancel();
    };
  }, [pdf, page, width, zoom]);

  const changePage = (next: number) => {
    setPage(next);
    scrollRef.current?.scrollTo?.({ top: 0 });
  };

  return (
    <div className={styles.root}>
      {pdf ? (
        <div className={styles.toolbar}>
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
            aria-label="缩小"
            disabled={zoom <= 100}
            onClick={() => setZoom((v) => v - 25)}
          >
            −
          </Button>
          <Button size="xs" title="恢复适应宽度" onClick={() => setZoom(100)}>
            {zoom}%
          </Button>
          <Button
            size="xs"
            aria-label="放大"
            disabled={zoom >= 250}
            onClick={() => setZoom((v) => v + 25)}
          >
            +
          </Button>
          <IconButton title="下载 PDF" onClick={props.onDownload}>
            <Icon name="download" size={14} />
          </IconButton>
        </div>
      ) : null}
      <div ref={scrollRef} className={styles.scroll} aria-busy={rendering && !error}>
        {error ? (
          <div className={styles.message} role="alert">
            PDF 预览失败：{error}
          </div>
        ) : null}
        {rendering && !error ? <div className={styles.message}>正在加载 PDF…</div> : null}
        <canvas
          ref={canvasRef}
          aria-label={`PDF 第 ${page} 页`}
          className={styles.page}
          hidden={rendering || Boolean(error)}
        />
      </div>
    </div>
  );
}
