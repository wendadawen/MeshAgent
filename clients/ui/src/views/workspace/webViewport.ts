// 网页标签视口与坐标映射：按容器真实 CSS 尺寸自适应（手机竖屏自动移动排版 + 2x 高分屏），并支持一键切桌面宽屏。

export type WebViewportMode = "fit" | "desktop";

export interface WebViewportSpec {
  width: number;
  height: number;
  dpr: number;
  mobile: boolean;
}

export function computeWebViewport(
  stage: HTMLElement | null,
  mode: WebViewportMode,
): WebViewportSpec {
  const rect = stage?.getBoundingClientRect();
  const fallbackW = typeof window !== "undefined" ? Math.min(window.innerWidth, 1280) : 1280;
  const fallbackH = typeof window !== "undefined" ? Math.max(480, window.innerHeight - 140) : 800;
  const rawW = rect && rect.width >= 200 ? rect.width : fallbackW;
  const rawH = rect && rect.height >= 200 ? rect.height : fallbackH;
  const width = mode === "desktop" ? 1280 : Math.max(320, Math.min(1920, Math.round(rawW)));
  const maxDpr = width < 640 ? 3 : 2;
  const dpr =
    typeof window !== "undefined"
      ? Math.min(maxDpr, Math.max(1, Math.round(window.devicePixelRatio || 2)))
      : 2;

  if (mode === "desktop") {
    const height = Math.round(Math.min(1400, Math.max(800, (width * rawH) / Math.max(320, rawW))));
    return { width, height, dpr, mobile: false };
  }

  const height = Math.max(320, Math.min(1600, Math.round(rawH)));
  return { width, height, dpr, mobile: width < 640 };
}

export function viewportKey(vp: WebViewportSpec): string {
  return `${vp.width}x${vp.height}@${vp.dpr}:${vp.mobile ? "m" : "d"}`;
}

export const SPECIAL_CDP_KEYS = new Set([
  "Enter",
  "Backspace",
  "Tab",
  "Escape",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
]);

export function isBlankBrowserUrl(url: string): boolean {
  return !url || url === "about:blank" || url.startsWith("chrome://newtab");
}

export function dataUrlForFrame(base64: string): string {
  const mime = base64.startsWith("iVBOR")
    ? "image/png"
    : base64.startsWith("UklGR")
      ? "image/webp"
      : "image/jpeg";
  return `data:${mime};base64,${base64}`;
}

export function mapStagePoint(
  el: HTMLImageElement,
  clientX: number,
  clientY: number,
  frameSize: { width: number; height: number },
): { x: number; y: number } | null {
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  return {
    x: Math.round(((clientX - rect.left) / rect.width) * frameSize.width),
    y: Math.round(((clientY - rect.top) / rect.height) * frameSize.height),
  };
}
