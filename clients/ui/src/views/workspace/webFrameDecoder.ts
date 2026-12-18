// 离屏帧解码（优先 createImageBitmap + 及时 close 释放内存，不支持时平滑回落 Image）与 AI 光标 160ms 波纹绘制。

import type { WebPointerAction } from "../../protocol/generated/WebPointerAction";
import type { StageFrame } from "./webViewport";

export const AI_CURSOR_DURATION_MS = 160;

export interface DecodedStageImage {
  source: CanvasImageSource;
  width: number;
  height: number;
  dispose: () => void;
}

export interface AiCursorPulse {
  x: number;
  y: number;
  action: WebPointerAction;
  startedAt: number;
}

function dataUrlToBlob(src: string): Blob | null {
  const comma = src.indexOf(",");
  if (comma < 0) return null;
  const header = src.slice(0, comma);
  const body = src.slice(comma + 1);
  const mimeMatch = /^data:([^;,]+)/i.exec(header);
  const mime = mimeMatch ? mimeMatch[1] : "image/jpeg";
  try {
    const bin = atob(body);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i += 1) {
      bytes[i] = bin.charCodeAt(i);
    }
    return new Blob([bytes], { type: mime });
  } catch {
    return null;
  }
}

function decodeViaImage(frame: StageFrame): Promise<DecodedStageImage | null> {
  return new Promise((resolve) => {
    const img = new Image();
    img.decoding = "async";
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      if (!ok) {
        resolve(null);
        return;
      }
      resolve({
        source: img,
        width: frame.width,
        height: frame.height,
        dispose: () => undefined,
      });
    };
    if (typeof img.decode === "function") {
      img.src = frame.src;
      void img.decode().then(
        () => finish(true),
        () => finish(img.complete && img.naturalWidth > 0),
      );
    } else {
      img.onload = () => finish(true);
      img.onerror = () => finish(false);
      img.src = frame.src;
    }
  });
}

/** 优先使用 `createImageBitmap` 离屏异步解码；不可用或失败时平滑回落 `Image`。 */
export async function decodeStageFrame(frame: StageFrame): Promise<DecodedStageImage | null> {
  if (typeof globalThis.createImageBitmap === "function") {
    const blob = dataUrlToBlob(frame.src);
    if (blob) {
      try {
        const bitmap = await globalThis.createImageBitmap(blob);
        return {
          source: bitmap,
          width: frame.width,
          height: frame.height,
          dispose: () => {
            if (typeof bitmap.close === "function") bitmap.close();
          },
        };
      } catch {
        // 某些测试替身或受限环境可能拒绝特定 MIME，回落到标准 Image 解码。
      }
    }
  }
  return decodeViaImage(frame);
}

export function disposeStageImage(img: DecodedStageImage | null): void {
  img?.dispose();
}

/** 从 canvas 读取当前主题强调色，避免在 TS 中硬编码色值。 */
function resolveAccentColor(canvas: HTMLCanvasElement): string {
  try {
    const value = getComputedStyle(canvas).getPropertyValue("--color-accent").trim();
    if (value) return value;
  } catch {
    // 忽略受限环境
  }
  return "currentColor";
}

/** 在 Canvas 上绘制短暂柔和的 AI 光标波纹（持续 160ms，结束后返回 false 以停用 rAF）。 */
export function paintAiCursorPulse(
  canvas: HTMLCanvasElement,
  pulse: AiCursorPulse | null,
  rect: { width: number; height: number },
  frameSize: { width: number; height: number },
  now: number,
): boolean {
  if (!pulse || rect.width <= 0 || rect.height <= 0) return false;
  const elapsed = now - pulse.startedAt;
  if (elapsed < 0 || elapsed >= AI_CURSOR_DURATION_MS) return false;
  const ctx = canvas.getContext("2d");
  if (!ctx) return false;
  const progress = elapsed / AI_CURSOR_DURATION_MS;
  const alpha = Math.max(0, 1 - progress);
  const cx = (pulse.x / Math.max(1, frameSize.width)) * rect.width;
  const cy = (pulse.y / Math.max(1, frameSize.height)) * rect.height;
  const isClick = pulse.action === "click";
  const radius = isClick ? 8 + progress * 20 : 6 + progress * 6;
  const color = resolveAccentColor(canvas);

  ctx.save();
  ctx.globalAlpha = alpha * (isClick ? 0.72 : 0.45);
  ctx.strokeStyle = color;
  ctx.lineWidth = isClick ? 2 : 1.5;
  ctx.beginPath();
  ctx.arc(cx, cy, radius, 0, Math.PI * 2);
  ctx.stroke();

  ctx.globalAlpha = alpha * 0.85;
  ctx.fillStyle = color;
  ctx.beginPath();
  ctx.arc(cx, cy, isClick ? 3.5 : 2.5, 0, Math.PI * 2);
  ctx.fill();
  ctx.restore();
  return true;
}
