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
import { fixMermaidDarkContrast, svgElementToDataUrl } from "./mermaidContrast";
import layout from "./layout.module.css";
import styles from "./MermaidBlock.module.css";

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

let mermaidLoader: Promise<MermaidApi> | null = null;
let lastTheme: MermaidTheme | null = null;
let renderSeq = 0;
let renderQueue: Promise<void> = Promise.resolve();

/** 串行化 Mermaid 全局初始化与渲染，防止多图并发污染全局状态或交错切主题。 */
function enqueueMermaidRender<T>(task: () => Promise<T>): Promise<T> {
  const run = renderQueue.then(task, task);
  renderQueue = run.then(
    () => undefined,
    () => undefined,
  );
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

const SVG_NS = "http://www.w3.org/2000/svg";
const MAX_CSS_NEST_DEPTH = 4;
const SVG_DROP_TAGS = new Set([
  "script",
  "foreignobject",
  "iframe",
  "object",
  "embed",
  "use",
  "image",
  "feimage",
  "animate",
  "animatemotion",
  "animatetransform",
  "set",
]);
const SAFE_SVG_ID_RE = /^[A-Za-z_][A-Za-z0-9_-]*$/;
const SAFE_SVG_HREF_RE = /^(?:#[A-Za-z0-9_.:-]+|https:\/\/[^\s"'<>]+)$/i;
const CSS_COMMENT_RE = /\/\*[\s\S]*?(?:\*\/|$)/g;
const CSS_EXTERNAL_URL_RE = /url\s*\((?!\s*["']?\s*#)[^)]*(?:\)|$)/gi;
const CSS_DANGEROUS_EXPR_RE =
  /(?:expression\s*\([^)]*(?:\)|$)|@import[^;]*;?|behavior\s*:[^;]*;?|-moz-binding\s*:[^;]*;?)/gi;
const CSS_FORBID_BODY_RE = /[{}\\]|(?:^|[^a-z0-9_-])(?:-webkit-)?image-set\s*\(/i;
const CSS_FORBID_AT_RE = /^@(?:import|charset|namespace|font-face)\b/i;
const CSS_NESTED_AT_RE = /^@(?:media|supports|layer)\b/i;

function skipQuoted(css: string, start: number): number {
  const quote = css[start];
  let i = start + 1;
  while (i < css.length && css[i] !== quote) i += css[i] === "\\" ? 2 : 1;
  return Math.min(css.length, i + 1);
}

function splitCssSelectors(raw: string): string[] {
  const out: string[] = [];
  let start = 0;
  let paren = 0;
  let bracket = 0;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === '"' || ch === "'") {
      i = skipQuoted(raw, i) - 1;
    } else if (ch === "(") {
      paren += 1;
    } else if (ch === ")") {
      paren = Math.max(0, paren - 1);
    } else if (ch === "[") {
      bracket += 1;
    } else if (ch === "]") {
      bracket = Math.max(0, bracket - 1);
    } else if (ch === "," && paren === 0 && bracket === 0) {
      out.push(raw.slice(start, i).trim());
      start = i + 1;
    }
  }
  out.push(raw.slice(start).trim());
  return out.filter(Boolean);
}

function cleanCssDeclarations(decls: string): string {
  return decls
    .replace(CSS_EXTERNAL_URL_RE, "none")
    .replace(CSS_DANGEROUS_EXPR_RE, "")
    .replace(/javascript\s*:/gi, "");
}

/** 检测紧跟在 `#${scopeId}` 顶层复合选择器之后的兄弟组合器（`+`/`~`），防止样式溢出 SVG 兄弟节点。 */
function hasTopLevelSiblingCombinator(afterPrefix: string): boolean {
  let i = 0;
  let paren = 0;
  let bracket = 0;
  while (i < afterPrefix.length) {
    const ch = afterPrefix[i]!;
    if (ch === '"' || ch === "'") {
      i = skipQuoted(afterPrefix, i);
      continue;
    }
    if (ch === "(") paren += 1;
    else if (ch === ")") paren = Math.max(0, paren - 1);
    else if (ch === "[") bracket += 1;
    else if (ch === "]") bracket = Math.max(0, bracket - 1);
    else if (paren === 0 && bracket === 0) {
      if (ch === "+" || ch === "~") return true;
      if (ch === ">") return false;
      if (/\s/.test(ch)) {
        while (i < afterPrefix.length && /\s/.test(afterPrefix[i]!)) i += 1;
        const next = afterPrefix[i];
        return next === "+" || next === "~";
      }
    }
    i += 1;
  }
  return false;
}

function scopeSingleSelector(sel: string, scopeId: string): string | null {
  if (!sel || sel.includes("@") || sel.includes("\\")) return null;
  const prefix = `#${scopeId}`;
  let scoped: string;
  if (sel.startsWith(prefix)) {
    const next = sel[prefix.length];
    scoped = !next || /[\s.:#[>,+~]/.test(next) ? sel : `${prefix} ${sel}`;
  } else if (/^svg(?=[\s.:#[>]|$)/i.test(sel)) {
    scoped = sel.replace(/^svg/i, prefix);
  } else {
    if (/^[+~]/.test(sel)) return null;
    scoped = `${prefix} ${sel}`;
  }
  if (hasTopLevelSiblingCombinator(scoped.slice(prefix.length))) return null;
  return scoped;
}

/** 清洗 SVG 内嵌 `<style>`：剔除危险 @ 规则、@keyframes、CSS Nesting、转义、`image-set(` 与外部 url()，并限制在 `#${scopeId}` 作用域内。 */
function sanitizeSvgStyle(rawCss: string, scopeId: string, nestDepth = 0): string {
  const stripped = rawCss.replace(CSS_COMMENT_RE, "");
  const out: string[] = [];
  let i = 0;
  const n = stripped.length;
  while (i < n) {
    while (i < n && /\s/.test(stripped[i]!)) i += 1;
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      const ch = stripped[i];
      if (ch === '"' || ch === "'") i = skipQuoted(stripped, i);
      else if (ch === "{") {
        brace = i;
        break;
      } else if (ch === ";") {
        i += 1;
        break;
      } else {
        i += 1;
      }
    }
    if (brace === -1) continue;
    const header = stripped.slice(start, brace).trim();
    let depth = 1;
    i = brace + 1;
    while (i < n && depth > 0) {
      const ch = stripped[i];
      if (ch === '"' || ch === "'") i = skipQuoted(stripped, i);
      else {
        if (ch === "{") depth += 1;
        else if (ch === "}") depth -= 1;
        i += 1;
      }
    }
    if (depth !== 0) continue;
    const body = stripped.slice(brace + 1, i - 1);
    if (!header || header.includes("\\") || CSS_FORBID_AT_RE.test(header)) continue;
    if (header.startsWith("@")) {
      if (CSS_NESTED_AT_RE.test(header) && nestDepth < MAX_CSS_NEST_DEPTH) {
        const inner = sanitizeSvgStyle(body, scopeId, nestDepth + 1);
        if (inner) out.push(`${header}{${inner}}`);
      }
      continue;
    }
    if (CSS_FORBID_BODY_RE.test(body)) continue;
    const scoped = splitCssSelectors(header)
      .map((s) => scopeSingleSelector(s, scopeId))
      .filter((s): s is string => Boolean(s));
    if (scoped.length > 0) {
      out.push(`${scoped.join(",")}{${cleanCssDeclarations(body)}}`);
    }
  }
  return out.join("\n");
}

function removeSvgAttr(el: Element, attr: Attr) {
  if (attr.namespaceURI) el.removeAttributeNS(attr.namespaceURI, attr.localName);
  el.removeAttribute(attr.name);
}

function sanitizeSvgTree(root: Element) {
  const rawId = root.getAttribute("id")?.trim() ?? "";
  const scopeId = SAFE_SVG_ID_RE.test(rawId) ? rawId : "mmd-svg";
  if (rawId !== scopeId) root.setAttribute("id", scopeId);

  const doomed: Element[] = [];
  const nodes = [root, ...root.querySelectorAll("*")];
  for (const el of nodes) {
    if (el.namespaceURI !== SVG_NS) {
      doomed.push(el);
      continue;
    }
    const tag = (el.localName || el.tagName).toLowerCase();
    if (SVG_DROP_TAGS.has(tag)) {
      doomed.push(el);
      continue;
    }
    if (tag === "style") {
      const scoped = sanitizeSvgStyle(el.textContent ?? "", scopeId);
      if (!scoped) doomed.push(el);
      else el.textContent = scoped;
    }
    for (const attr of [...el.attributes]) {
      const name = attr.name.toLowerCase();
      const local = attr.localName.toLowerCase();
      const compact = attr.value.replace(/[\u0000-\s]+/g, "");
      if (name.startsWith("on")) {
        removeSvgAttr(el, attr);
      } else if (name === "href" || name === "xlink:href" || local === "href") {
        const trimmed = attr.value.trim();
        if (/[\u0000-\u001f\u007f]/.test(trimmed) || !SAFE_SVG_HREF_RE.test(trimmed)) {
          removeSvgAttr(el, attr);
        }
      } else if (name === "style") {
        const uncommented = attr.value.replace(CSS_COMMENT_RE, "");
        if (CSS_FORBID_BODY_RE.test(uncommented)) {
          removeSvgAttr(el, attr);
        } else {
          const cleaned = cleanCssDeclarations(uncommented).trim();
          if (!cleaned) removeSvgAttr(el, attr);
          else if (cleaned !== attr.value) el.setAttribute(attr.name, cleaned);
        }
      } else if ((tag === "a" && name === "target") || name === "xlink:show" || local === "show") {
        removeSvgAttr(el, attr);
      } else if (
        /^(?:javascript|vbscript|data):/i.test(compact) ||
        CSS_EXTERNAL_URL_RE.test(attr.value)
      ) {
        CSS_EXTERNAL_URL_RE.lastIndex = 0;
        removeSvgAttr(el, attr);
      } else {
        CSS_EXTERNAL_URL_RE.lastIndex = 0;
      }
    }
  }
  for (const el of doomed) el.remove();
}

function mountSvg(container: HTMLDivElement, svgMarkup: string, isDark: boolean): boolean {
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
  sanitizeSvgTree(svg);
  if (isDark) fixMermaidDarkContrast(svg);
  const imported = document.importNode(svg, true);
  container.replaceChildren(imported);
  return true;
}

function withTimeout<T>(task: Promise<T>, ms: number): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => reject(new Error("图表渲染超时")), ms);
    task.then(
      (value) => {
        window.clearTimeout(timer);
        resolve(value);
      },
      (err: unknown) => {
        window.clearTimeout(timer);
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
  const [rendered, setRendered] = useState<{ markup: string; theme: MermaidTheme } | null>(null);
  const { copied, copy } = useCopyFeedback(onCopy);

  // 流式输出完成后懒加载 mermaid 并渲染 SVG；语法未闭合或非法时平滑回落源码。
  useEffect(() => {
    if (streaming || !code.trim()) {
      setStatus("idle");
      setRendered(null);
      return;
    }
    let cancelled = false;
    void enqueueMermaidRender(async () => {
      if (cancelled) return;
      const api = await loadMermaid();
      if (cancelled) return;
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
      sandbox.hidden = true;
      document.body.appendChild(sandbox);
      try {
        const { svg } = await withTimeout(api.render(id, code, sandbox), 8_000);
        if (cancelled) return;
        setRendered({ markup: svg, theme });
        setStatus("ready");
      } finally {
        sandbox.remove();
        document.getElementById(`d${id}`)?.remove();
        document.getElementById(id)?.remove();
      }
    }).catch(() => {
      if (!cancelled) {
        setRendered(null);
        setStatus("error");
      }
    });
    return () => {
      cancelled = true;
    };
  }, [code, streaming, theme, renderId]);

  useEffect(() => {
    if (showSource || status !== "ready" || !rendered || !hostRef.current) return;
    if (!mountSvg(hostRef.current, rendered.markup, rendered.theme === "dark")) setStatus("error");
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
        if (href && /^https:\/\//i.test(href)) onOpenLink?.(href);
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
          if (href && /^https:\/\//i.test(href)) onOpenLink?.(href);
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
          <button type="button" className={styles.act} title="放大查看图表" onClick={handleZoom}>
            <Icon name="maximize" size={12} />
            放大
          </button>
        ) : null}
        {status === "ready" ? (
          <button
            type="button"
            className={styles.act}
            onClick={() => setShowSource((prev) => !prev)}
          >
            {showSource ? "查看图表" : "查看源码"}
          </button>
        ) : null}
        <button
          type="button"
          className={copied ? `${styles.act} ${styles.done}` : styles.act}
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
        <pre className={styles.source}>
          <code>{code}</code>
        </pre>
      )}
    </div>
  );
});
