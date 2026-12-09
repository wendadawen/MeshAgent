// 网页标签视口与坐标映射：桌面侧栏始终保持桌面排版避免被缩成移动端微字，触屏窄屏自动启用高分移动排版。

export type WebViewportMode = "fit" | "desktop";

export interface WebViewportSpec {
  width: number;
  height: number;
  dpr: number;
  mobile: boolean;
}

export interface StageZoomState {
  scale: number;
  tx: number;
  ty: number;
}

export function computeWebViewport(
  stage: HTMLElement | null,
  mode: WebViewportMode,
  isDesktop: boolean,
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
  // 桌面端即使侧栏宽度 < 640px 也严禁切入 mobile 仿真，否则内部 PC 后台系统会被缩放成极小字号。
  return { width, height, dpr, mobile: !isDesktop && width < 640 };
}

export function viewportKey(vp: WebViewportSpec): string {
  return `${vp.width}x${vp.height}@${vp.dpr}:${vp.mobile ? "m" : "d"}`;
}

export const SPECIAL_CDP_KEYS = new Set([
  "Enter",
  "Backspace",
  "Tab",
  "Escape",
  "Delete",
  "Home",
  "End",
  "PageUp",
  "PageDown",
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

export function clampStageZoom(
  rect: { width: number; height: number },
  scale: number,
  tx: number,
  ty: number,
): StageZoomState {
  const s = Math.max(1, Math.min(3.5, scale));
  if (s <= 1.01) {
    return { scale: 1, tx: 0, ty: 0 };
  }
  const minTx = rect.width * (1 - s);
  const minTy = rect.height * (1 - s);
  return {
    scale: s,
    tx: Math.max(minTx, Math.min(0, tx)),
    ty: Math.max(minTy, Math.min(0, ty)),
  };
}

export function mapStagePoint(
  el: HTMLElement,
  clientX: number,
  clientY: number,
  frameSize: { width: number; height: number },
  zoom: StageZoomState = { scale: 1, tx: 0, ty: 0 },
): { x: number; y: number } | null {
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const localX = (clientX - rect.left - zoom.tx) / zoom.scale;
  const localY = (clientY - rect.top - zoom.ty) / zoom.scale;
  const clampedX = Math.max(0, Math.min(rect.width, localX));
  const clampedY = Math.max(0, Math.min(rect.height, localY));
  return {
    x: Math.round((clampedX / rect.width) * frameSize.width),
    y: Math.round((clampedY / rect.height) * frameSize.height),
  };
}
