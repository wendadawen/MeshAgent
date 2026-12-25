// Mermaid 暗色模式节点文字对比度自动修正与无损 SVG Data URL 导出。

const SHAPE_SELECTOR = "rect, polygon, circle, ellipse, path";
const SVG_NS = "http://www.w3.org/2000/svg";

function parseColorChannel(raw: string): number {
  const s = raw.trim();
  if (s.endsWith("%")) {
    const pct = Number.parseFloat(s.slice(0, -1));
    return Number.isFinite(pct) ? Math.min(255, Math.max(0, (pct / 100) * 255)) : Number.NaN;
  }
  const v = Number.parseFloat(s);
  return Number.isFinite(v) ? Math.min(255, Math.max(0, v)) : Number.NaN;
}

function parseAlphaChannel(raw: string | undefined): number {
  if (!raw) return 1;
  const s = raw.trim();
  if (!s) return 1;
  if (s.endsWith("%")) {
    const pct = Number.parseFloat(s.slice(0, -1));
    return Number.isFinite(pct) ? Math.min(1, Math.max(0, pct / 100)) : Number.NaN;
  }
  const v = Number.parseFloat(s);
  return Number.isFinite(v) ? Math.min(1, Math.max(0, v)) : Number.NaN;
}

/** 解析 CSS 颜色字面量（#rgb / #rgba / #rrggbb / #rrggbbaa / rgb / rgba）为 `[r, g, b, a]`。 */
function parseCssColorRgba(raw: string): [number, number, number, number] | null {
  const s = raw.trim().toLowerCase();
  if (!s || s === "none" || s === "transparent" || s.startsWith("url(")) return null;
  if (s.startsWith("#")) {
    const hex = s.slice(1);
    if ((hex.length === 3 || hex.length === 4) && /^[0-9a-f]+$/.test(hex)) {
      const a = hex.length === 4 ? Number.parseInt(hex[3]! + hex[3]!, 16) / 255 : 1;
      return [
        Number.parseInt(hex[0]! + hex[0]!, 16),
        Number.parseInt(hex[1]! + hex[1]!, 16),
        Number.parseInt(hex[2]! + hex[2]!, 16),
        a,
      ];
    }
    if ((hex.length === 6 || hex.length === 8) && /^[0-9a-f]+$/.test(hex)) {
      const a = hex.length === 8 ? Number.parseInt(hex.slice(6, 8), 16) / 255 : 1;
      return [
        Number.parseInt(hex.slice(0, 2), 16),
        Number.parseInt(hex.slice(2, 4), 16),
        Number.parseInt(hex.slice(4, 6), 16),
        a,
      ];
    }
    return null;
  }
  const rgbMatch =
    /^rgba?\(\s*([\d.]+%?)\s*[,\s]\s*([\d.]+%?)\s*[,\s]\s*([\d.]+%?)(?:\s*[,/]\s*([\d.]+%?))?\s*\)$/.exec(
      s,
    );
  if (!rgbMatch) return null;
  const r = parseColorChannel(rgbMatch[1] ?? "");
  const g = parseColorChannel(rgbMatch[2] ?? "");
  const b = parseColorChannel(rgbMatch[3] ?? "");
  const a = parseAlphaChannel(rgbMatch[4]);
  if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b) || !Number.isFinite(a)) {
    return null;
  }
  return [r, g, b, a];
}

/** 解析 CSS 颜色字面量为 0..255 三元组（完全透明返回 null）。 */
export function parseCssColor(raw: string): [number, number, number] | null {
  const parsed = parseCssColorRgba(raw);
  if (!parsed || parsed[3] <= 0) return null;
  return [parsed[0], parsed[1], parsed[2]];
}

/** 计算 WCAG sRGB 相对亮度（0 = 纯黑，1 = 纯白）。 */
function relativeLuminance(r: number, g: number, b: number): number {
  const channel = (v: number) => {
    const n = v / 255;
    return n <= 0.03928 ? n / 12.92 : ((n + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
}

function compositeOver(
  fg: readonly [number, number, number, number],
  bg: readonly [number, number, number],
): [number, number, number] {
  const a = fg[3];
  const inv = 1 - a;
  return [fg[0] * a + bg[0] * inv, fg[1] * a + bg[1] * inv, fg[2] * a + bg[2] * inv];
}

function readCssToken(token: string): string {
  if (typeof document === "undefined" || typeof window === "undefined") return "";
  return window.getComputedStyle(document.documentElement).getPropertyValue(token).trim();
}

/** 从主题 CSS 令牌读取暗色/浅色文字颜色；离屏灯箱 SVG 无法解析 var(--*)，无令牌时回落具体 RGB 字面量。 */
function resolveThemeInk(kind: "dark" | "light"): string {
  const candidates =
    kind === "dark"
      ? ["--color-on-primary", "--color-qr-fg", "--color-bg", "--color-text"]
      : ["--color-text", "--color-primary-bg", "--color-qr-bg"];
  for (const token of candidates) {
    const value = readCssToken(token);
    if (!value) continue;
    const rgba = parseCssColorRgba(value);
    if (!rgba || rgba[3] < 0.5) continue;
    const lum = relativeLuminance(rgba[0], rgba[1], rgba[2]);
    if (kind === "dark" ? lum < 0.25 : lum > 0.5) return value;
  }
  return kind === "dark" ? "rgb(24, 24, 27)" : "rgb(236, 236, 238)";
}

/** 读取暗色画布底色 RGB，用于将 rgba / 低 alpha 节点背景与画布混合后再评估真实对比度。 */
function readDarkSurfaceRgb(): [number, number, number] {
  for (const token of ["--color-surface", "--color-bg"]) {
    const rgba = parseCssColorRgba(readCssToken(token));
    if (rgba && rgba[3] >= 0.5 && relativeLuminance(rgba[0], rgba[1], rgba[2]) < 0.25) {
      return [rgba[0], rgba[1], rgba[2]];
    }
  }
  return [0, 0, 0];
}

/** 读取当前画布背景色，经颜色字面量校验后注入灯箱导出 SVG `<rect>`，绝不写入 `var(...)` 或系统色 `"Canvas"`。 */
function readSurfaceBackground(svg: Element): string {
  for (const token of ["--color-surface", "--color-bg"]) {
    const tokenColor = readCssToken(token);
    const parsed = tokenColor ? parseCssColorRgba(tokenColor) : null;
    if (parsed && parsed[3] >= 0.5) return tokenColor;
  }
  if (typeof window !== "undefined" && svg.parentElement) {
    const parentBg = window.getComputedStyle(svg.parentElement).backgroundColor.trim();
    const parsed = parseCssColorRgba(parentBg);
    if (parsed && parsed[3] >= 0.5) return parentBg;
  }
  const isDark =
    typeof document !== "undefined" && document.documentElement.dataset.theme === "dark";
  return isDark ? "rgb(29, 29, 32)" : "rgb(255, 255, 255)";
}

const STYLE_PROP_RE: Record<"fill" | "fill-opacity" | "opacity", RegExp> = {
  fill: /(?:^|;)\s*fill\s*:\s*([^;]+)/gi,
  "fill-opacity": /(?:^|;)\s*fill-opacity\s*:\s*([^;]+)/gi,
  opacity: /(?:^|;)\s*opacity\s*:\s*([^;]+)/gi,
};
const IMPORTANT_TAIL_RE = /\s*!important\s*$/i;

function readStyleOrAttr(el: Element, prop: "fill" | "fill-opacity" | "opacity"): string | null {
  const styleAttr = el.getAttribute("style");
  if (styleAttr) {
    const re = STYLE_PROP_RE[prop];
    re.lastIndex = 0;
    let last: string | null = null;
    for (let m = re.exec(styleAttr); m !== null; m = re.exec(styleAttr)) {
      if (m[1]) last = m[1];
    }
    if (last !== null) {
      const stripped = last.trim().replace(IMPORTANT_TAIL_RE, "").trim();
      if (stripped) return stripped;
    }
  }
  const attr = el.getAttribute(prop);
  return attr ? attr.trim().replace(IMPORTANT_TAIL_RE, "").trim() : null;
}

function readEffectiveOpacity(el: Element): number {
  let factor = 1;
  for (const prop of ["fill-opacity", "opacity"] as const) {
    const raw = readStyleOrAttr(el, prop);
    if (!raw) continue;
    const parsed = parseAlphaChannel(raw);
    if (Number.isFinite(parsed)) factor *= parsed;
  }
  return Math.min(1, Math.max(0, factor));
}

function applyTextFill(target: Element, color: string) {
  target.setAttribute("fill", color);
  const prevStyle = target.getAttribute("style") ?? "";
  const cleaned = prevStyle.replace(/(?:^|;)\s*fill\s*:[^;]*/gi, "").replace(/^;+|;+$/g, "");
  const decl = `fill:${color} !important`;
  target.setAttribute("style", cleaned ? `${cleaned};${decl}` : decl);
}

/**
 * 暗色模式下自动修正 Mermaid 自定义浅色底节点的白字隐身问题，以及深色底节点的黑字隐身问题；
 * 对 rgba / 低 alpha 填充先与暗色画布混合再判亮度，杜绝半透明浅色蒙层触发对比度反转。
 */
export function fixMermaidDarkContrast(svg: Element) {
  const darkInk = resolveThemeInk("dark");
  const lightInk = resolveThemeInk("light");
  const surfaceRgb = readDarkSurfaceRgb();
  const groups = svg.querySelectorAll("g");

  for (const group of groups) {
    // 仅处理叶节点容器（避免外层 subgraph 背景色误伤内层独立节点）。
    const directShapes = Array.from(group.children).filter((child) =>
      child.matches(SHAPE_SELECTOR),
    );
    if (directShapes.length === 0) continue;

    let fillColor: [number, number, number] | null = null;
    for (const shape of directShapes) {
      const raw = readStyleOrAttr(shape, "fill");
      if (!raw) continue;
      const parsed = parseCssColorRgba(raw);
      if (!parsed) continue;
      const effAlpha = parsed[3] * readEffectiveOpacity(shape);
      if (effAlpha <= 0.01) continue;
      fillColor = compositeOver([parsed[0], parsed[1], parsed[2], effAlpha], surfaceRgb);
      break;
    }
    if (!fillColor) continue;

    const bgLum = relativeLuminance(fillColor[0], fillColor[1], fillColor[2]);
    if (bgLum > 0.45) {
      // 浅色糖果节点配深色字，防止暗色主题默认浅字看不清。
      for (const textEl of group.querySelectorAll("text, tspan")) {
        applyTextFill(textEl, darkInk);
      }
    } else if (bgLum < 0.2) {
      for (const textEl of group.querySelectorAll("text, tspan")) {
        const rawTextFill = readStyleOrAttr(textEl, "fill");
        const parsedText = rawTextFill ? parseCssColorRgba(rawTextFill) : null;
        if (!parsedText) continue;
        const textAlpha = parsedText[3] * readEffectiveOpacity(textEl);
        if (textAlpha <= 0.01) continue;
        const effText = compositeOver(
          [parsedText[0], parsedText[1], parsedText[2], textAlpha],
          fillColor,
        );
        if (relativeLuminance(effText[0], effText[1], effText[2]) < 0.35) {
          applyTextFill(textEl, lightInk);
        }
      }
    }
  }
}

/** 将已渲染的 Mermaid SVG 序列化为 UTF-8 安全的 data:image/svg+xml;base64 URL，并注入主题底色矩形防止灯箱透明底不可读。 */
export function svgElementToDataUrl(svg: Element): string {
  const clone = svg.cloneNode(true) as Element;
  if (!clone.getAttribute("xmlns")) {
    clone.setAttribute("xmlns", SVG_NS);
  }
  const viewBox = clone
    .getAttribute("viewBox")
    ?.trim()
    .split(/[\s,]+/);
  let bgX = "0";
  let bgY = "0";
  let bgW = "100%";
  let bgH = "100%";
  if (viewBox && viewBox.length === 4) {
    const vbX = Number(viewBox[0]);
    const vbY = Number(viewBox[1]);
    const vbW = Number(viewBox[2]);
    const vbH = Number(viewBox[3]);
    if (
      Number.isFinite(vbX) &&
      Number.isFinite(vbY) &&
      Number.isFinite(vbW) &&
      vbW > 0 &&
      Number.isFinite(vbH) &&
      vbH > 0
    ) {
      bgX = String(vbX);
      bgY = String(vbY);
      bgW = String(vbW);
      bgH = String(vbH);
      if (!clone.getAttribute("width") || clone.getAttribute("width") === "100%") {
        clone.setAttribute("width", String(Math.ceil(vbW)));
      }
      if (!clone.getAttribute("height") || clone.getAttribute("height") === "100%") {
        clone.setAttribute("height", String(Math.ceil(vbH)));
      }
    }
  }

  if (!clone.querySelector('[data-mermaid-bg="true"]')) {
    const bg = readSurfaceBackground(svg);
    const rect = clone.ownerDocument.createElementNS(SVG_NS, "rect");
    rect.setAttribute("data-mermaid-bg", "true");
    rect.setAttribute("x", bgX);
    rect.setAttribute("y", bgY);
    rect.setAttribute("width", bgW);
    rect.setAttribute("height", bgH);
    rect.setAttribute("fill", bg);
    rect.setAttribute("style", `fill:${bg};stroke:none`);
    clone.insertBefore(rect, clone.firstChild);
  }

  const xml = new XMLSerializer().serializeToString(clone);
  const bytes = new TextEncoder().encode(xml);
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]!);
  }
  return `data:image/svg+xml;base64,${window.btoa(binary)}`;
}
