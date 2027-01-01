// Mermaid 暗色模式节点文字对比度自动修正与无损 SVG Data URL 导出。

const SHAPE_SELECTOR = "rect, polygon, circle, ellipse, path";
const SVG_NS = "http://www.w3.org/2000/svg";
const MAX_EXPORT_SVG_DIM = 8192;

const CSS_NAMED_HEX =
  "black:000000 white:ffffff red:ff0000 green:008000 blue:0000ff yellow:ffff00 cyan:00ffff aqua:00ffff " +
  "magenta:ff00ff fuchsia:ff00ff gray:808080 grey:808080 darkgray:a9a9a9 darkgrey:a9a9a9 lightgray:d3d3d3 " +
  "lightgrey:d3d3d3 silver:c0c0c0 dimgray:696969 dimgrey:696969 whitesmoke:f5f5f5 ghostwhite:f8f8ff " +
  "snow:fffafa ivory:fffff0 linen:faf0e6 beige:f5f5dc cornsilk:fff8dc aliceblue:f0f8ff azure:f0ffff " +
  "lavender:e6e6fa honeydew:f0fff0 mintcream:f5fffa mistyrose:ffe4e1 lightyellow:ffffe0 lightblue:add8e6 " +
  "lightgreen:90ee90 lightpink:ffb6c1 lightcyan:e0ffff lightsteelblue:b0c4de lightslategray:778899 " +
  "lightslategrey:778899 slategray:708090 slategrey:708090 darkslategray:2f4f4f darkslategrey:2f4f4f " +
  "navy:000080 darkblue:00008b midnightblue:191970 indigo:4b0082 purple:800080 maroon:800000 darkred:8b0000 " +
  "darkgreen:006400 teal:008080 olive:808000 orange:ffa500 gold:ffd700 pink:ffc0cb coral:ff7f50 " +
  "salmon:fa8072 lime:00ff00 brown:a52a2a tan:d2b48c khaki:f0e68c plum:dda0dd violet:ee82ee wheat:f5deb3 " +
  "gainsboro:dcdcdc rebeccapurple:663399 steelblue:4682b4 royalblue:4169e1 dodgerblue:1e90ff skyblue:87ceeb " +
  "powderblue:b0e0e6 crimson:dc143c tomato:ff6347";

const CSS_NAMED_COLORS: Readonly<Record<string, readonly [number, number, number]>> =
  Object.fromEntries(
    CSS_NAMED_HEX.split(" ").map((pair) => {
      const [name, hex] = pair.split(":");
      return [
        name!,
        [
          Number.parseInt(hex!.slice(0, 2), 16),
          Number.parseInt(hex!.slice(2, 4), 16),
          Number.parseInt(hex!.slice(4, 6), 16),
        ] as const,
      ];
    }),
  );

function parseHueDegrees(raw: string): number {
  const s = raw.trim().toLowerCase();
  let deg = Number.NaN;
  if (s.endsWith("turn")) deg = Number.parseFloat(s.slice(0, -4)) * 360;
  else if (s.endsWith("rad")) deg = (Number.parseFloat(s.slice(0, -3)) * 180) / Math.PI;
  else if (s.endsWith("grad")) deg = Number.parseFloat(s.slice(0, -4)) * 0.9;
  else if (s.endsWith("deg")) deg = Number.parseFloat(s.slice(0, -3));
  else deg = Number.parseFloat(s);
  if (!Number.isFinite(deg)) return Number.NaN;
  return ((deg % 360) + 360) % 360;
}

function hslToRgb(h: number, s: number, l: number): [number, number, number] {
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const hp = h / 60;
  const x = c * (1 - Math.abs((hp % 2) - 1));
  let r1 = 0;
  let g1 = 0;
  let b1 = 0;
  if (hp < 1) [r1, g1, b1] = [c, x, 0];
  else if (hp < 2) [r1, g1, b1] = [x, c, 0];
  else if (hp < 3) [r1, g1, b1] = [0, c, x];
  else if (hp < 4) [r1, g1, b1] = [0, x, c];
  else if (hp < 5) [r1, g1, b1] = [x, 0, c];
  else [r1, g1, b1] = [c, 0, x];
  const m = l - c / 2;
  return [(r1 + m) * 255, (g1 + m) * 255, (b1 + m) * 255];
}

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

/** 解析 CSS 颜色字面量（hex / rgb / rgba / hsl / hsla / 具名色）为 `[r, g, b, a]`。 */
function parseCssColorRgba(raw: string): [number, number, number, number] | null {
  const s = raw.trim().toLowerCase();
  if (!s || s === "none" || s === "transparent" || s.startsWith("url(")) return null;
  if (Object.hasOwn(CSS_NAMED_COLORS, s)) {
    const rgb = CSS_NAMED_COLORS[s]!;
    return [rgb[0], rgb[1], rgb[2], 1];
  }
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
  if (rgbMatch) {
    const r = parseColorChannel(rgbMatch[1] ?? "");
    const g = parseColorChannel(rgbMatch[2] ?? "");
    const b = parseColorChannel(rgbMatch[3] ?? "");
    const a = parseAlphaChannel(rgbMatch[4]);
    if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b) || !Number.isFinite(a)) {
      return null;
    }
    return [r, g, b, a];
  }
  const hslMatch =
    /^hsla?\(\s*([-+]?[\d.]+(?:deg|grad|rad|turn)?)\s*[,\s]\s*([\d.]+)%\s*[,\s]\s*([\d.]+)%(?:\s*[,/]\s*([\d.]+%?))?\s*\)$/.exec(
      s,
    );
  if (!hslMatch) return null;
  const h = parseHueDegrees(hslMatch[1] ?? "");
  const sat = Number.parseFloat(hslMatch[2] ?? "") / 100;
  const light = Number.parseFloat(hslMatch[3] ?? "") / 100;
  const a = parseAlphaChannel(hslMatch[4]);
  if (
    !Number.isFinite(h) ||
    !Number.isFinite(sat) ||
    !Number.isFinite(light) ||
    !Number.isFinite(a)
  ) {
    return null;
  }
  const [r, g, b] = hslToRgb(h, Math.min(1, Math.max(0, sat)), Math.min(1, Math.max(0, light)));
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
    let lastNormal: string | null = null;
    let lastImportant: string | null = null;
    for (let m = re.exec(styleAttr); m !== null; m = re.exec(styleAttr)) {
      if (!m[1]) continue;
      const raw = m[1].trim();
      if (IMPORTANT_TAIL_RE.test(raw)) {
        const val = raw.replace(IMPORTANT_TAIL_RE, "").trim();
        if (val) lastImportant = val;
      } else if (raw) {
        lastNormal = raw;
      }
    }
    const chosen = lastImportant ?? lastNormal;
    if (chosen !== null) return chosen;
  }
  const attr = el.getAttribute(prop);
  return attr ? attr.trim().replace(IMPORTANT_TAIL_RE, "").trim() : null;
}

type ComputedStyleCache = Map<Element, CSSStyleDeclaration | null>;

function getCachedComputedStyle(
  el: Element,
  cache?: ComputedStyleCache,
): CSSStyleDeclaration | null {
  if (
    !el.isConnected ||
    typeof window === "undefined" ||
    typeof window.getComputedStyle !== "function"
  ) {
    return null;
  }
  if (cache) {
    const hit = cache.get(el);
    if (hit !== undefined) return hit;
    const cs = window.getComputedStyle(el);
    cache.set(el, cs);
    return cs;
  }
  return window.getComputedStyle(el);
}

/** 优先读取已挂载真实 DOM 上的计算样式（覆盖内嵌 `<style>` 规则），离屏或无值时回退行内样式与属性。 */
function readComputedOrAttr(
  el: Element,
  prop: "fill" | "fill-opacity" | "opacity",
  styleCache?: ComputedStyleCache,
): string | null {
  const cs = getCachedComputedStyle(el, styleCache);
  if (cs) {
    const val = (
      prop === "fill" ? cs.fill : prop === "fill-opacity" ? cs.fillOpacity : cs.opacity
    )?.trim();
    const tag = el.tagName.toLowerCase();
    const isText = tag === "text" || tag === "tspan";
    if (
      val &&
      (prop !== "fill" || isText || val !== "rgb(0, 0, 0)" || readStyleOrAttr(el, "fill") !== null)
    ) {
      return val;
    }
  }
  return readStyleOrAttr(el, prop);
}

function readEffectiveOpacity(el: Element, styleCache?: ComputedStyleCache): number {
  let factor = 1;
  for (const prop of ["fill-opacity", "opacity"] as const) {
    const raw = readComputedOrAttr(el, prop, styleCache);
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

type ShapeFillState =
  | { kind: "color"; rgba: [number, number, number, number] }
  | { kind: "transparent" }
  | { kind: "unstyled" }
  | { kind: "opaque-unknown" };

type GroupBg =
  { kind: "color"; rgba: [number, number, number, number] } | { kind: "theme-default" };

function inspectShapeFill(
  shape: Element,
  groupFill: string | null,
  styleCache: ComputedStyleCache,
): ShapeFillState {
  const opacity = readEffectiveOpacity(shape, styleCache);
  if (opacity <= 0.01) return { kind: "transparent" };
  const raw = readComputedOrAttr(shape, "fill", styleCache) ?? groupFill;
  if (raw === null) return { kind: "unstyled" };
  const lower = raw.trim().toLowerCase();
  if (!lower || lower === "none" || lower === "transparent") return { kind: "transparent" };
  const parsed = parseCssColorRgba(raw);
  if (!parsed) return { kind: "opaque-unknown" };
  const effAlpha = parsed[3] * opacity;
  if (effAlpha <= 0.01) return { kind: "transparent" };
  return { kind: "color", rgba: [parsed[0], parsed[1], parsed[2], effAlpha] };
}

function collectDirectShapes(group: Element): Element[] {
  const shapes: Element[] = [];
  for (const child of Array.from(group.children)) {
    if (child.matches(SHAPE_SELECTOR)) {
      shapes.push(child);
    } else if (child.tagName.toLowerCase() === "g" && child.classList.contains("label-container")) {
      for (const nested of Array.from(child.children)) {
        if (nested.matches(SHAPE_SELECTOR)) shapes.push(nested);
      }
    }
  }
  return shapes;
}

function inspectGroupBackground(group: Element, styleCache: ComputedStyleCache): GroupBg | null {
  const shapes = collectDirectShapes(group);
  if (shapes.length === 0) return null;
  const groupOpacity = readEffectiveOpacity(group, styleCache);
  if (groupOpacity <= 0.01) return null;
  const groupFill = readStyleOrAttr(group, "fill");
  let hasOwnThemeShape = false;

  for (const shape of shapes) {
    const state = inspectShapeFill(shape, groupFill, styleCache);
    if (state.kind === "color") {
      const effAlpha = state.rgba[3] * groupOpacity;
      if (effAlpha > 0.01) {
        return { kind: "color", rgba: [state.rgba[0], state.rgba[1], state.rgba[2], effAlpha] };
      }
      continue;
    }
    if (
      (state.kind === "unstyled" || state.kind === "opaque-unknown") &&
      (group.classList.contains("node") ||
        shape.classList.contains("label-container") ||
        Boolean(shape.parentElement?.classList.contains("label-container")))
    ) {
      hasOwnThemeShape = true;
    }
  }
  return hasOwnThemeShape ? { kind: "theme-default" } : null;
}

/** 由内向外查找文字节点最近的归属背景，完整乘入所有祖先 `<g opacity>` 防止暗底误判为纯白。 */
function resolveTextBackground(
  textEl: Element,
  svg: Element,
  surfaceRgb: readonly [number, number, number],
  cache: Map<Element, GroupBg | null>,
  styleCache: ComputedStyleCache,
): [number, number, number] | null {
  const chain: Array<{ el: Element; bg: GroupBg | null; ownOpacity: number }> = [];
  for (let cur = textEl.parentElement; cur && cur !== svg; cur = cur.parentElement) {
    if (cur.tagName.toLowerCase() !== "g") continue;
    let bg = cache.get(cur);
    if (bg === undefined) {
      bg = inspectGroupBackground(cur, styleCache);
      cache.set(cur, bg);
    }
    chain.push({ el: cur, bg, ownOpacity: readEffectiveOpacity(cur, styleCache) });
  }

  // 计算每一层从外到内的累积祖先透明度
  const outerOpacity: number[] = new Array(chain.length).fill(1);
  let accOpacity = 1;
  for (let i = chain.length - 1; i >= 0; i -= 1) {
    outerOpacity[i] = accOpacity;
    accOpacity *= chain[i]!.ownOpacity;
  }

  const layers: Array<[number, number, number, number]> = [];
  let foundAny = false;
  for (let i = 0; i < chain.length; i += 1) {
    const { bg } = chain[i]!;
    if (!bg) continue;
    foundAny = true;
    if (bg.kind === "theme-default") break;
    const effAlpha = Math.min(1, Math.max(0, bg.rgba[3] * outerOpacity[i]!));
    if (effAlpha > 0.01) {
      layers.push([bg.rgba[0], bg.rgba[1], bg.rgba[2], effAlpha]);
    }
    if (effAlpha >= 0.99) break;
  }

  if (!foundAny) return null;
  let acc: [number, number, number] = [surfaceRgb[0], surfaceRgb[1], surfaceRgb[2]];
  for (let i = layers.length - 1; i >= 0; i -= 1) {
    acc = compositeOver(layers[i]!, acc);
  }
  return acc;
}

/** 读取文字节点的有效填充色（tspan 无显式填充时向上回退到父 `<text>`）。 */
function readTextFill(textEl: Element, styleCache: ComputedStyleCache): string | null {
  const direct = readComputedOrAttr(textEl, "fill", styleCache);
  if (direct) return direct;
  if (textEl.tagName.toLowerCase() === "tspan" && textEl.parentElement) {
    return readComputedOrAttr(textEl.parentElement, "fill", styleCache);
  }
  return null;
}

/** 读取浅色模式画布底色 RGB，用于评估低透明自定义色块合成后的真实亮度。 */
function readLightSurfaceRgb(): [number, number, number] {
  for (const token of ["--color-surface", "--color-bg"]) {
    const rgba = parseCssColorRgba(readCssToken(token));
    if (rgba && rgba[3] >= 0.5 && relativeLuminance(rgba[0], rgba[1], rgba[2]) > 0.5) {
      return [rgba[0], rgba[1], rgba[2]];
    }
  }
  return [255, 255, 255];
}

/**
 * 自动修正 Mermaid 节点文字对比度问题（阶段一纯读+缓存 getComputedStyle → 阶段二统一写属性，杜绝 Style Thrashing）：
 * - 暗色模式：修正浅底白字与深底黑字；
 * - 亮色模式：仅救援显式深色底配深色字的低对比节点。
 */
export function fixMermaidContrast(svg: Element, isDark: boolean) {
  const darkInk = resolveThemeInk("dark");
  const lightInk = resolveThemeInk("light");
  const surfaceRgb = isDark ? readDarkSurfaceRgb() : readLightSurfaceRgb();
  const groupBgCache = new Map<Element, GroupBg | null>();
  const styleCache: ComputedStyleCache = new Map();
  const writes: Array<{ el: Element; color: string }> = [];

  for (const textEl of svg.querySelectorAll("text, tspan")) {
    const fillColor = resolveTextBackground(textEl, svg, surfaceRgb, groupBgCache, styleCache);
    if (!fillColor) continue;

    const bgLum = relativeLuminance(fillColor[0], fillColor[1], fillColor[2]);
    if (isDark && bgLum > 0.45) {
      // 浅色糖果节点配深色字，防止暗色主题默认浅字看不清。
      writes.push({ el: textEl, color: darkInk });
    } else if (bgLum < 0.2) {
      const rawTextFill = readTextFill(textEl, styleCache);
      const parsedText = rawTextFill ? parseCssColorRgba(rawTextFill) : null;
      if (!parsedText) continue;
      const textAlpha = parsedText[3] * readEffectiveOpacity(textEl, styleCache);
      if (textAlpha <= 0.01) continue;
      const effText = compositeOver(
        [parsedText[0], parsedText[1], parsedText[2], textAlpha],
        fillColor,
      );
      if (relativeLuminance(effText[0], effText[1], effText[2]) < 0.35) {
        writes.push({ el: textEl, color: lightInk });
      }
    }
  }
  for (const { el, color } of writes) applyTextFill(el, color);
}

export function fixMermaidDarkContrast(svg: Element) {
  fixMermaidContrast(svg, true);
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
        const scale = Math.min(1, MAX_EXPORT_SVG_DIM / Math.max(vbW, vbH));
        const outW = Math.max(1, Math.min(MAX_EXPORT_SVG_DIM, Math.ceil(vbW * scale)));
        const outH = Math.max(1, Math.min(MAX_EXPORT_SVG_DIM, Math.ceil(vbH * scale)));
        clone.setAttribute("width", String(outW));
        clone.setAttribute("height", String(outH));
      } else {
        const rawW = Number.parseFloat(clone.getAttribute("width") ?? "");
        const rawH = Number.parseFloat(clone.getAttribute("height") ?? "");
        if (
          Number.isFinite(rawW) &&
          Number.isFinite(rawH) &&
          Math.max(rawW, rawH) > MAX_EXPORT_SVG_DIM
        ) {
          const scale = MAX_EXPORT_SVG_DIM / Math.max(rawW, rawH);
          clone.setAttribute("width", String(Math.max(1, Math.ceil(rawW * scale))));
          clone.setAttribute("height", String(Math.max(1, Math.ceil(rawH * scale))));
        }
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
