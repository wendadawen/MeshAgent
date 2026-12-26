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
const MAX_CSS_FIXPOINT_PASSES = 4;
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
const SAFE_CSS_PROP_RE = /^(?:--[A-Za-z0-9_-]+|-?[A-Za-z][A-Za-z0-9_-]*)$/;
const SAFE_LOCAL_URL_AT_RE =
  /^url\s*\(\s*(?:"#[A-Za-z0-9_.:-]+"|'#[A-Za-z0-9_.:-]+'|#[A-Za-z0-9_.:-]+)\s*\)/i;
const CSS_COMMENT_RE = /\/\*[\s\S]*?(?:\*\/|$)/g;
const CSS_FORBID_PROPS = new Set(["behavior", "-moz-binding", "binding", "src"]);
const CSS_DANGEROUS_TOKEN_RE =
  /[{}\\]|[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]|@import|expression\s*\(|(?:-webkit-)?image-set\s*\(|(?:^|[^a-z0-9_-])(?:image|src)\s*\(|(?:javascript|vbscript|data)\s*:|(?:behavior|-moz-binding)\s*:|\/\*|\*\//i;
const CSS_NESTED_AT_RE = /^@(?:media|supports|layer)\b/i;

function skipCssAtom(css: string, i: number): number {
  const ch = css[i];
  if (ch === "/" && css[i + 1] === "*") {
    const end = css.indexOf("*/", i + 2);
    return end === -1 ? css.length : end + 2;
  }
  if (ch === '"' || ch === "'") {
    let j = i + 1;
    while (j < css.length && css[j] !== ch) j += css[j] === "\\" ? 2 : 1;
    return Math.min(css.length, j + 1);
  }
  return i;
}

function stripCssComments(raw: string, replacement: string): string {
  let cur = raw;
  for (let i = 0; i < MAX_CSS_FIXPOINT_PASSES; i += 1) {
    const next = cur.replace(CSS_COMMENT_RE, replacement);
    if (next === cur) break;
    cur = next;
  }
  return cur.replace(/\/\*|\*\//g, replacement);
}

function hasUnsafeCssUrlIn(text: string): boolean {
  const re = /url\s*\(/gi;
  for (let m = re.exec(text); m !== null; m = re.exec(text)) {
    if (!SAFE_LOCAL_URL_AT_RE.test(text.slice(m.index))) return true;
  }
  return false;
}

function hasUnsafeCssUrl(raw: string): boolean {
  return (
    hasUnsafeCssUrlIn(stripCssComments(raw, " ")) || hasUnsafeCssUrlIn(stripCssComments(raw, ""))
  );
}

function hasDangerousCssText(raw: string): boolean {
  for (const text of [stripCssComments(raw, " "), stripCssComments(raw, "")]) {
    if (CSS_DANGEROUS_TOKEN_RE.test(text) || hasUnsafeCssUrlIn(text)) return true;
  }
  return false;
}

function splitCssTopLevel(raw: string, sep: "," | ";"): string[] {
  const out: string[] = [];
  let start = 0;
  let paren = 0;
  let bracket = 0;
  for (let i = 0; i < raw.length; i += 1) {
    const skipped = skipCssAtom(raw, i);
    if (skipped > i) {
      i = skipped - 1;
      continue;
    }
    const ch = raw[i];
    if (ch === "(") paren += 1;
    else if (ch === ")") paren = Math.max(0, paren - 1);
    else if (ch === "[") bracket += 1;
    else if (ch === "]") bracket = Math.max(0, bracket - 1);
    else if (ch === sep && paren === 0 && bracket === 0) {
      out.push(raw.slice(start, i));
      start = i + 1;
    }
  }
  out.push(raw.slice(start));
  return out;
}

function cleanSingleDeclaration(rawDecl: string): string | null {
  if (!rawDecl.trim() || hasDangerousCssText(rawDecl)) return null;
  const spaced = stripCssComments(rawDecl, " ").trim();
  const colon = spaced.indexOf(":");
  if (colon <= 0) return null;
  const prop = spaced.slice(0, colon).trim();
  const val = spaced.slice(colon + 1).trim();
  if (!val || !SAFE_CSS_PROP_RE.test(prop) || CSS_FORBID_PROPS.has(prop.toLowerCase())) return null;
  return `${prop}:${val}`;
}

/** 结构化声明清洗 + 不动点校验：整条丢弃含危险函数/协议/外部 url() 的声明，杜绝空串删除拼合绕过。 */
export function cleanCssDeclarations(decls: string): string {
  let cur = decls;
  for (let pass = 0; pass < MAX_CSS_FIXPOINT_PASSES; pass += 1) {
    const cleaned = splitCssTopLevel(cur, ";")
      .map(cleanSingleDeclaration)
      .filter((d): d is string => Boolean(d))
      .join(";");
    if (cleaned === cur) break;
    cur = cleaned;
  }
  return cur && !hasDangerousCssText(cur) ? cur : "";
}

/** 检测紧跟在 `#${scopeId}` 顶层复合选择器之后的兄弟组合器（`+`/`~`），防止样式溢出 SVG 兄弟节点。 */
function hasTopLevelSiblingCombinator(afterPrefix: string): boolean {
  let i = 0;
  let paren = 0;
  let bracket = 0;
  while (i < afterPrefix.length) {
    const skipped = skipCssAtom(afterPrefix, i);
    if (skipped > i) {
      i = skipped;
      continue;
    }
    const ch = afterPrefix[i]!;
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

/** 清洗 SVG 内嵌 `<style>`：剔除危险 @ 规则、@keyframes、CSS Nesting、转义、外部 url() 与变异载荷，并限制在 `#${scopeId}` 作用域内。 */
export function sanitizeSvgStyle(rawCss: string, scopeId: string, nestDepth = 0): string {
  const out: string[] = [];
  for (let i = 0, n = rawCss.length; i < n;) {
    while (i < n) {
      if (/\s/.test(rawCss[i]!)) i += 1;
      else if (rawCss[i] === "/" && rawCss[i + 1] === "*") i = skipCssAtom(rawCss, i);
      else break;
    }
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      const skipped = skipCssAtom(rawCss, i);
      if (skipped > i) i = skipped;
      else if (rawCss[i] === "{") {
        brace = i;
        break;
      } else if (rawCss[i++] === ";") break;
    }
    if (brace === -1) continue;
    const headerRaw = rawCss.slice(start, brace);
    let depth = 1;
    for (i = brace + 1; i < n && depth > 0;) {
      const skipped = skipCssAtom(rawCss, i);
      if (skipped > i) i = skipped;
      else {
        if (rawCss[i] === "{") depth += 1;
        else if (rawCss[i] === "}") depth -= 1;
        i += 1;
      }
    }
    if (depth !== 0) continue;
    const bodyRaw = rawCss.slice(brace + 1, i - 1);
    const header = stripCssComments(headerRaw, " ").trim();
    const headerCollapsed = stripCssComments(headerRaw, "").trim();
    if (!header || hasDangerousCssText(headerRaw)) continue;
    if (header.startsWith("@") || headerCollapsed.startsWith("@")) {
      if (
        CSS_NESTED_AT_RE.test(header) &&
        CSS_NESTED_AT_RE.test(headerCollapsed) &&
        nestDepth < MAX_CSS_NEST_DEPTH
      ) {
        const inner = sanitizeSvgStyle(bodyRaw, scopeId, nestDepth + 1);
        if (inner) out.push(`${header}{${inner}}`);
      }
      continue;
    }
    if (/[{}]/.test(stripCssComments(bodyRaw, " "))) continue;
    const scoped = splitCssTopLevel(header, ",")
      .map((s) => scopeSingleSelector(s.trim(), scopeId))
      .filter((s): s is string => Boolean(s));
    if (scoped.length > 0) {
      const cleanedBody = cleanCssDeclarations(bodyRaw);
      if (cleanedBody) out.push(`${scoped.join(",")}{${cleanedBody}}`);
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
        const cleaned = cleanCssDeclarations(attr.value);
        if (!cleaned) removeSvgAttr(el, attr);
        else if (cleaned !== attr.value) el.setAttribute(attr.name, cleaned);
      } else if ((tag === "a" && name === "target") || name === "xlink:show" || local === "show") {
        removeSvgAttr(el, attr);
      } else if (
        /^(?:javascript|vbscript|data):/i.test(compact) ||
        /(?:javascript|vbscript):/i.test(compact) ||
        hasUnsafeCssUrl(attr.value)
      ) {
        removeSvgAttr(el, attr);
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
      sandbox.className = styles.sandbox ?? "";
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
