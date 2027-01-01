// Mermaid 流程图与图表渲染块：按需懒加载 mermaid，流式输出期间平滑显示源码，完成后渲染 SVG 并支持源码切换。

import {
  memo,
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type KeyboardEvent,
  type MouseEvent,
} from "react";
import { useCopyFeedback, useDocumentTheme } from "./asyncHooks";
import { Icon } from "./Icon";
import { fixMermaidContrast, svgElementToDataUrl } from "./mermaidContrast";
import {
  cleanCssDeclarations,
  isSafeSvgHref,
  sanitizeSvgStyle,
  sanitizeSvgTree,
  SVG_NS,
} from "./mermaidSanitize";
import layout from "./layout.module.css";
import styles from "./MarkdownCodeBlock.module.css";

export { cleanCssDeclarations, sanitizeSvgStyle };

type MermaidTheme = "dark" | "neutral";

interface MermaidApi {
  initialize(config: {
    startOnLoad: boolean;
    securityLevel: "strict";
    suppressErrorRendering: boolean;
    theme: MermaidTheme;
    htmlLabels: boolean;
    flowchart: { htmlLabels: boolean };
    class: { htmlLabels: boolean };
    secure: string[];
  }): void;
  render(id: string, text: string, container?: Element): Promise<{ svg: string }>;
}

const MERMAID_SECURE_KEYS = [
  "secure",
  "securityLevel",
  "startOnLoad",
  "maxTextSize",
  "maxEdges",
  "htmlLabels",
  "suppressErrorRendering",
  "themeCSS",
  "flowchart",
  "class",
];

const RENDER_TIMEOUT_MS = 8_000;
/** 渲染超时或取消后最多额外等待底层 render() settle 的宽限期，防病理图表永久锁死全局队列。 */
const QUEUE_DRAIN_GRACE_MS = 4_000;

let mermaidLoader: Promise<MermaidApi> | null = null;
let lastTheme: MermaidTheme | null = null;
let renderSeq = 0;
let renderQueue: Promise<void> = Promise.resolve();

function waitWithCap(promise: Promise<void>, capMs: number): Promise<void> {
  return new Promise((resolve) => {
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      window.clearTimeout(timer);
      resolve();
    };
    const timer = window.setTimeout(finish, capMs);
    promise.then(finish, finish);
  });
}

/** 串行化 Mermaid 全局初始化与渲染，超时/取消后带上限等待底层 render() settle 防永久死锁。 */
function enqueueMermaidRender<T>(
  task: (holdQueueUntil: (promise: Promise<unknown>) => void) => Promise<T>,
): Promise<T> {
  let pending: Promise<void> = Promise.resolve();
  let pendingCount = 0;
  const holdQueueUntil = (promise: Promise<unknown>) => {
    pendingCount += 1;
    const settled = promise.then(
      () => {
        pendingCount -= 1;
      },
      () => {
        pendingCount -= 1;
      },
    );
    pending = pending.then(() => settled);
  };
  const run = renderQueue.then(
    () => task(holdQueueUntil),
    () => task(holdQueueUntil),
  );
  renderQueue = run
    .then(
      () => undefined,
      () => undefined,
    )
    .then(() => (pendingCount > 0 ? waitWithCap(pending, QUEUE_DRAIN_GRACE_MS) : undefined));
  return run;
}

function loadMermaid(): Promise<MermaidApi> {
  if (!mermaidLoader) {
    mermaidLoader = import("mermaid")
      .then((mod) => mod.default as unknown as MermaidApi)
      .catch((err) => {
        mermaidLoader = null;
        throw err;
      });
  }
  return mermaidLoader;
}

/** 防止窄屏将宽幅 Mermaid SVG 压缩到不可读字号，按 viewBox 保留固有宽度交由容器横向滚动。 */
function normalizeSvgViewport(svg: Element) {
  const vbRaw = svg
    .getAttribute("viewBox")
    ?.trim()
    .split(/[\s,]+/);
  if (!vbRaw || vbRaw.length !== 4) return;
  const vbW = Number(vbRaw[2]);
  const vbH = Number(vbRaw[3]);
  if (!Number.isFinite(vbW) || vbW <= 0 || !Number.isFinite(vbH) || vbH <= 0) return;
  if (svg.getAttribute("width") === "100%") {
    svg.setAttribute("width", String(Math.ceil(vbW)));
    const prevStyle = svg.getAttribute("style") ?? "";
    if (prevStyle) {
      const stripped = prevStyle
        .replace(/(?:^|;)\s*max-width\s*:[^;]*/gi, "")
        .replace(/^;+|;+$/g, "");
      if (stripped) svg.setAttribute("style", stripped);
      else svg.removeAttribute("style");
    }
  }
}

/** 在真实浏览器挂载后若内容超出 viewBox，适度外扩 viewBox 避免右/底边文字裁切。 */
function expandClippedViewBox(svg: Element) {
  if (typeof (svg as SVGGraphicsElement).getBBox !== "function") return;
  try {
    const bbox = (svg as SVGGraphicsElement).getBBox();
    if (
      !Number.isFinite(bbox.x) ||
      !Number.isFinite(bbox.y) ||
      !Number.isFinite(bbox.width) ||
      !Number.isFinite(bbox.height) ||
      bbox.width <= 0 ||
      bbox.height <= 0
    ) {
      return;
    }
    const vbRaw = svg
      .getAttribute("viewBox")
      ?.trim()
      .split(/[\s,]+/);
    if (!vbRaw || vbRaw.length !== 4) return;
    const [vx, vy, vw, vh] = vbRaw.map(Number);
    if (
      !Number.isFinite(vx) ||
      !Number.isFinite(vy) ||
      !Number.isFinite(vw) ||
      !Number.isFinite(vh)
    ) {
      return;
    }
    const pad = 8;
    const minX = Math.min(vx!, bbox.x - pad);
    const minY = Math.min(vy!, bbox.y - pad);
    const maxX = Math.max(vx! + vw!, bbox.x + bbox.width + pad);
    const maxY = Math.max(vy! + vh!, bbox.y + bbox.height + pad);
    if (minX < vx! || minY < vy! || maxX > vx! + vw! || maxY > vy! + vh!) {
      const nextW = maxX - minX;
      const nextH = maxY - minY;
      svg.setAttribute("viewBox", `${minX} ${minY} ${nextW} ${nextH}`);
      if (svg.getAttribute("width") && svg.getAttribute("width") !== "100%") {
        svg.setAttribute("width", String(Math.ceil(nextW)));
      }
    }
  } catch {
    // 离屏或受限环境 getBBox 可能抛错，保持原始 viewBox
  }
}

function mountSvg(
  container: HTMLDivElement,
  svgMarkup: string,
  isDark: boolean,
  preferredScopeId: string,
): boolean {
  const doc = new DOMParser().parseFromString(svgMarkup, "image/svg+xml");
  const svg = doc.documentElement;
  if (
    !svg ||
    svg.nodeName.toLowerCase() !== "svg" ||
    svg.namespaceURI !== SVG_NS ||
    doc.querySelector("parsererror")
  ) {
    return false;
  }
  if (!sanitizeSvgTree(svg, preferredScopeId)) return false;
  normalizeSvgViewport(svg);
  const imported = document.importNode(svg, true);
  container.replaceChildren(imported);
  // 挂载进真实 DOM 后再执行对比度修正，确保读取到内嵌 `<style>` 级联后的真实填充色。
  fixMermaidContrast(imported, isDark);
  expandClippedViewBox(imported);
  return true;
}

function withTimeoutAndAbort<T>(task: Promise<T>, ms: number, signal: AbortSignal): Promise<T> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(new Error("图表渲染已取消"));
      return;
    }
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      reject(new Error("图表渲染已取消"));
    };
    const timer = window.setTimeout(() => {
      if (settled) return;
      settled = true;
      signal.removeEventListener("abort", onAbort);
      reject(new Error("图表渲染超时"));
    }, ms);
    signal.addEventListener("abort", onAbort, { once: true });
    task.then(
      (value) => {
        if (settled) return;
        settled = true;
        window.clearTimeout(timer);
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (err: unknown) => {
        if (settled) return;
        settled = true;
        window.clearTimeout(timer);
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

function readSvgAnchorHref(anchor: Element): string {
  return (
    anchor.getAttribute("href") ??
    anchor.getAttributeNS("http://www.w3.org/1999/xlink", "href") ??
    anchor.getAttribute("xlink:href") ??
    ""
  ).trim();
}

export const MermaidBlock = memo(function MermaidBlock(props: {
  code: string;
  streaming?: boolean;
  onCopy?: (text: string) => Promise<boolean>;
  onPreviewImage?: (src: string) => void;
  onOpenLink?: (url: string) => void;
}) {
  const { code, streaming = false, onCopy, onPreviewImage, onOpenLink } = props;
  const rawId = useId();
  const renderId = `mmd-${rawId.replace(/[^a-zA-Z0-9_-]/g, "")}`;
  const hostRef = useRef<HTMLDivElement>(null);
  const theme: MermaidTheme = useDocumentTheme() === "dark" ? "dark" : "neutral";
  const [showSource, setShowSource] = useState(false);
  const [status, setStatus] = useState<"idle" | "ready" | "error">("idle");
  // 将 SVG 源码与渲染时的主题强绑定，消除切换主题当帧对旧主题 SVG 误跑对比度修正导致的错帧闪烁。
  const [rendered, setRendered] = useState<{
    markup: string;
    theme: MermaidTheme;
    scopeId: string;
  } | null>(null);
  const { copied, copy } = useCopyFeedback(onCopy);

  // 流式输出完成后懒加载 mermaid 并渲染 SVG；语法未闭合或非法时平滑回落源码。
  useEffect(() => {
    if (streaming || !code.trim()) {
      setStatus("idle");
      setRendered(null);
      return;
    }
    const abortCtrl = new AbortController();
    let cancelled = false;
    void enqueueMermaidRender(async (holdQueueUntil) => {
      if (cancelled || abortCtrl.signal.aborted) return;
      const api = await loadMermaid();
      if (cancelled || abortCtrl.signal.aborted) return;
      if (lastTheme !== theme) {
        api.initialize({
          startOnLoad: false,
          securityLevel: "strict",
          suppressErrorRendering: true,
          theme,
          htmlLabels: false,
          flowchart: { htmlLabels: false },
          class: { htmlLabels: false },
          secure: [...MERMAID_SECURE_KEYS],
        });
        lastTheme = theme;
      }
      const seq = (renderSeq += 1);
      const id = `${renderId}-${seq}`;
      const sandbox = document.createElement("div");
      sandbox.setAttribute("aria-hidden", "true");
      sandbox.className = styles.sandbox ?? "";
      document.body.appendChild(sandbox);
      const cleanupTemp = () => {
        sandbox.remove();
        document.getElementById(`d${id}`)?.remove();
        document.getElementById(id)?.remove();
      };
      let renderTask: Promise<{ svg: string }>;
      try {
        renderTask = api.render(id, code, sandbox);
      } catch (err) {
        cleanupTemp();
        throw err;
      }
      // 即使超时或取消提前返回，仍带上限等待原始 render() settle；迟到 settle 时依旧兜底清理临时 DOM。
      holdQueueUntil(renderTask.then(cleanupTemp, cleanupTemp));
      try {
        const { svg } = await withTimeoutAndAbort(renderTask, RENDER_TIMEOUT_MS, abortCtrl.signal);
        if (cancelled || abortCtrl.signal.aborted) return;
        setRendered({ markup: svg, theme, scopeId: id });
        setStatus("ready");
      } finally {
        cleanupTemp();
      }
    }).catch(() => {
      if (!cancelled && !abortCtrl.signal.aborted) {
        setRendered(null);
        setStatus("error");
      }
    });
    return () => {
      cancelled = true;
      abortCtrl.abort();
    };
  }, [code, streaming, theme, renderId]);

  useEffect(() => {
    if (showSource || status !== "ready" || !rendered || !hostRef.current) return;
    if (!mountSvg(hostRef.current, rendered.markup, rendered.theme === "dark", rendered.scopeId)) {
      setStatus("error");
    }
  }, [showSource, status, rendered]);

  const handleZoom = useCallback(() => {
    if (!onPreviewImage) return;
    const svg = hostRef.current?.querySelector("svg");
    if (!svg) return;
    onPreviewImage(svgElementToDataUrl(svg));
  }, [onPreviewImage]);

  const renderDiagram = !streaming && !showSource && status === "ready" && rendered !== null;
  const canZoom = renderDiagram && Boolean(onPreviewImage);

  // 拦截内联 SVG `<a>` 导航，防止点击直接劫持 Tauri 主窗口跳离应用源；外链统一走 onOpenLink 回调。
  const handleCanvasClick = useCallback(
    (e: MouseEvent<HTMLDivElement>) => {
      const target = e.target instanceof Element ? e.target : null;
      const anchor = target?.closest("a");
      if (anchor) {
        e.preventDefault();
        e.stopPropagation();
        const href = readSvgAnchorHref(anchor);
        if (href && /^https:\/\//i.test(href) && isSafeSvgHref(href)) onOpenLink?.(href);
        return;
      }
      if (canZoom) handleZoom();
    },
    [canZoom, handleZoom, onOpenLink],
  );

  const handleCanvasAuxClick = useCallback((e: MouseEvent<HTMLDivElement>) => {
    const target = e.target instanceof Element ? e.target : null;
    if (target?.closest("a")) e.preventDefault();
  }, []);

  const handleCanvasKeyDown = useCallback(
    (e: KeyboardEvent<HTMLDivElement>) => {
      const target = e.target instanceof Element ? e.target : null;
      const anchor = target?.closest("a");
      if (anchor) {
        if (e.key === "Enter") {
          e.preventDefault();
          const href = readSvgAnchorHref(anchor);
          if (href && /^https:\/\//i.test(href) && isSafeSvgHref(href)) onOpenLink?.(href);
        }
        return;
      }
      if (canZoom && (e.key === "Enter" || e.key === " ")) {
        e.preventDefault();
        handleZoom();
      }
    },
    [canZoom, handleZoom, onOpenLink],
  );

  return (
    <div className={layout.codeSurface}>
      <div className={styles.head}>
        <span className={styles.lang}>mermaid</span>
        {streaming ? (
          <span className={`${layout.truncate} ${styles.note}`}>生成完成后渲染图表</span>
        ) : null}
        {status === "error" ? (
          <span className={`${layout.truncate} ${styles.note}`}>语法待完善 · 已显示源码</span>
        ) : null}
        <span className={styles.spacer} />
        {canZoom ? (
          <button type="button" className={styles.cbAct} title="放大查看图表" onClick={handleZoom}>
            <Icon name="maximize" size={12} />
            放大
          </button>
        ) : null}
        {status === "ready" ? (
          <button
            type="button"
            className={styles.cbAct}
            onClick={() => setShowSource((prev) => !prev)}
          >
            {showSource ? "查看图表" : "查看源码"}
          </button>
        ) : null}
        <button
          type="button"
          className={copied ? `${styles.cbAct} ${styles.cbDone}` : styles.cbAct}
          onClick={() => copy(code)}
        >
          <Icon name={copied ? "check" : "copy"} size={13} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      {renderDiagram ? (
        <div
          className={canZoom ? `${styles.canvas} ${styles.canvasZoom}` : styles.canvas}
          ref={hostRef}
          role={canZoom ? "button" : undefined}
          tabIndex={canZoom ? 0 : undefined}
          title={canZoom ? "点击放大查看图表" : undefined}
          onClick={handleCanvasClick}
          onAuxClick={handleCanvasAuxClick}
          onKeyDown={handleCanvasKeyDown}
        />
      ) : (
        <pre className={styles.pre}>
          <code>{code}</code>
        </pre>
      )}
    </div>
  );
});
