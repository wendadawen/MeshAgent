// Mermaid 暗色模式节点文字对比度自动修正与无损 SVG Data URL 导出。

const DARK_INK = "rgb(24, 24, 27)";
const LIGHT_INK = "rgb(236, 236, 238)";
const SHAPE_SELECTOR = "rect, polygon, circle, ellipse, path";

/** 解析 CSS 颜色字面量（#rgb / #rrggbb / rgb(...) / rgba(...)）为 0..255 三元组。 */
export function parseCssColor(raw: string): [number, number, number] | null {
  const s = raw.trim().toLowerCase();
  if (!s || s === "none" || s === "transparent" || s.startsWith("url(")) return null;
  if (s.startsWith("#")) {
    const hex = s.slice(1);
    if (hex.length === 3 && /^[0-9a-f]{3}$/.test(hex)) {
      return [
        Number.parseInt(hex[0]! + hex[0]!, 16),
        Number.parseInt(hex[1]! + hex[1]!, 16),
        Number.parseInt(hex[2]! + hex[2]!, 16),
      ];
    }
    if ((hex.length === 6 || hex.length === 8) && /^[0-9a-f]+$/.test(hex)) {
      return [
        Number.parseInt(hex.slice(0, 2), 16),
        Number.parseInt(hex.slice(2, 4), 16),
        Number.parseInt(hex.slice(4, 6), 16),
      ];
    }
    return null;
  }
  const rgbMatch = /^rgba?\(\s*([\d.]+)\s*[,\s]\s*([\d.]+)\s*[,\s]\s*([\d.]+)/.exec(s);
  if (!rgbMatch) return null;
  const r = Math.min(255, Math.max(0, Number(rgbMatch[1])));
  const g = Math.min(255, Math.max(0, Number(rgbMatch[2])));
  const b = Math.min(255, Math.max(0, Number(rgbMatch[3])));
  if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b)) return null;
  return [r, g, b];
}

/** 计算 WCAG sRGB 相对亮度（0 = 纯黑，1 = 纯白）。 */
export function relativeLuminance(r: number, g: number, b: number): number {
  const channel = (v: number) => {
    const n = v / 255;
    return n <= 0.03928 ? n / 12.92 : ((n + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
}

function readInlineFill(el: Element): string | null {
  const styleAttr = el.getAttribute("style") ?? "";
  const styleMatch = /(?:^|;)\s*fill\s*:\s*([^;]+)/i.exec(styleAttr);
  if (styleMatch?.[1]) return styleMatch[1].trim();
  const attr = el.getAttribute("fill");
  return attr ? attr.trim() : null;
}

function applyTextFill(target: Element, color: string) {
  target.setAttribute("fill", color);
  const prevStyle = target.getAttribute("style");
  if (prevStyle) {
    const cleaned = prevStyle.replace(/(?:^|;)\s*fill\s*:[^;]*/gi, "").replace(/^;+|;+$/g, "");
    target.setAttribute("style", cleaned ? `${cleaned};fill:${color}` : `fill:${color}`);
  }
}

/**
 * 暗色模式下自动修正 Mermaid 自定义浅色底节点的白字隐身问题，以及深色底节点的黑字隐身问题。
 */
export function fixMermaidDarkContrast(svg: Element) {
  const groups = svg.querySelectorAll("g");
  for (const group of groups) {
    // 仅处理叶节点容器（避免外层 subgraph 背景色误伤内层独立节点）。
    const directShapes = Array.from(group.children).filter((child) =>
      child.matches(SHAPE_SELECTOR),
    );
    if (directShapes.length === 0) continue;

    let fillColor: [number, number, number] | null = null;
    for (const shape of directShapes) {
      const raw = readInlineFill(shape);
      if (!raw) continue;
      const parsed = parseCssColor(raw);
      if (parsed) {
        fillColor = parsed;
        break;
      }
    }
    if (!fillColor) continue;

    const bgLum = relativeLuminance(fillColor[0], fillColor[1], fillColor[2]);
    if (bgLum > 0.45) {
      // 浅色糖果节点配深色字，防止暗色主题默认浅字看不清。
      for (const textEl of group.querySelectorAll("text, tspan")) {
        applyTextFill(textEl, DARK_INK);
      }
    } else if (bgLum < 0.2) {
      for (const textEl of group.querySelectorAll("text, tspan")) {
        const rawTextFill = readInlineFill(textEl);
        const parsedText = rawTextFill ? parseCssColor(rawTextFill) : null;
        if (parsedText && relativeLuminance(parsedText[0], parsedText[1], parsedText[2]) < 0.35) {
          applyTextFill(textEl, LIGHT_INK);
        }
      }
    }
  }
}

/** 将已渲染的 Mermaid SVG 序列化为 UTF-8 安全的 data:image/svg+xml;base64 URL，供灯箱全屏放大查看。 */
export function svgElementToDataUrl(svg: Element): string {
  const clone = svg.cloneNode(true) as Element;
  if (!clone.getAttribute("xmlns")) {
    clone.setAttribute("xmlns", "http://www.w3.org/2000/svg");
  }
  const viewBox = clone
    .getAttribute("viewBox")
    ?.trim()
    .split(/[\s,]+/);
  if (viewBox && viewBox.length === 4) {
    const vbW = Number(viewBox[2]);
    const vbH = Number(viewBox[3]);
    if (Number.isFinite(vbW) && vbW > 0 && Number.isFinite(vbH) && vbH > 0) {
      if (!clone.getAttribute("width") || clone.getAttribute("width") === "100%") {
        clone.setAttribute("width", String(Math.ceil(vbW)));
      }
      if (!clone.getAttribute("height")) {
        clone.setAttribute("height", String(Math.ceil(vbH)));
      }
    }
  }
  const xml = new XMLSerializer().serializeToString(clone);
  const bytes = new TextEncoder().encode(xml);
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]!);
  }
  return `data:image/svg+xml;base64,${window.btoa(binary)}`;
}
