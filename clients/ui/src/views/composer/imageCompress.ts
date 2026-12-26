// 客户端图片轻量无感压缩：在选图/粘贴阶段异步缩放超大截图与照片（最长边 ≤ 2048px，转高画质 WebP），
// 消除移动端发图时的数 MB Base64 IPC 卡顿与弱网回环延迟；保留 GIF 动图与小图原样不重编码。

const MAX_EDGE_PX = 2048;
/** 低于 350 KB 的图片本身传输极快，直接原样保留免二次编码损画质。 */
const COMPRESS_MIN_BYTES = 350 * 1024;
const WEBP_QUALITY = 0.85;
const JPEG_QUALITY = 0.86;
/** 压缩后至少缩小 10% 才采用，避免已高度优化的图片被重编码变大。 */
const MIN_SAVING_RATIO = 0.9;

/** 等比计算不超过 maxEdge 的目标整数尺寸。 */
export function computeScaledSize(
  width: number,
  height: number,
  maxEdge = MAX_EDGE_PX,
): { width: number; height: number; scaled: boolean } {
  if (width <= 0 || height <= 0) return { width: 0, height: 0, scaled: false };
  const longest = Math.max(width, height);
  if (longest <= maxEdge) return { width, height, scaled: false };
  const ratio = maxEdge / longest;
  return {
    width: Math.max(1, Math.round(width * ratio)),
    height: Math.max(1, Math.round(height * ratio)),
    scaled: true,
  };
}

async function encodeCanvasBlob(
  bitmap: ImageBitmap,
  width: number,
  height: number,
  mime: string,
  quality: number,
): Promise<Blob | null> {
  if (typeof OffscreenCanvas !== "undefined") {
    let canvas: OffscreenCanvas | null = null;
    try {
      canvas = new OffscreenCanvas(width, height);
      const ctx = canvas.getContext("2d");
      if (ctx) {
        ctx.drawImage(bitmap, 0, 0, width, height);
        return await canvas.convertToBlob({ type: mime, quality }).catch(() => null);
      }
    } catch {
      // 部分旧版 WebView 虽暴露 OffscreenCanvas 但不支持 2D/WebP，回落 DOM Canvas。
    } finally {
      if (canvas) {
        canvas.width = 0;
        canvas.height = 0;
      }
    }
  }
  if (typeof document === "undefined") return null;
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  try {
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    ctx.drawImage(bitmap, 0, 0, width, height);
    return await new Promise<Blob | null>((resolve) => {
      canvas.toBlob((blob) => resolve(blob), mime, quality);
    });
  } finally {
    canvas.width = 0;
    canvas.height = 0;
  }
}

/** 判断当前运行环境与图片类型是否支持客户端缩放压缩（GIF 动图或无 createImageBitmap 时不重编码）。 */
export function canCompressImage(mime: string): boolean {
  return mime !== "image/gif" && typeof createImageBitmap === "function";
}

/** 校验文件能否被当前运行时真实解码为图片（仅在支持 createImageBitmap 的环境校验）。 */
export async function verifyImageDecodable(file: Blob): Promise<boolean> {
  if (typeof createImageBitmap !== "function") return true;
  let bitmap: ImageBitmap | null = null;
  try {
    bitmap = await createImageBitmap(file);
    return bitmap.width > 0 && bitmap.height > 0;
  } catch {
    return false;
  } finally {
    bitmap?.close();
  }
}

/** 必要时对静态大图执行异步压缩与等比缩放；解码失败返回 null，其余情况无损回退原图。 */
export async function compressImageIfNeeded(
  file: File,
  mime: string,
): Promise<{ blob: Blob; mime: string } | null> {
  if (!canCompressImage(mime) || file.size <= COMPRESS_MIN_BYTES) {
    return { blob: file, mime };
  }

  let bitmap: ImageBitmap | null = null;
  try {
    bitmap = await createImageBitmap(file);
  } catch {
    return null;
  }
  try {
    const { width, height } = computeScaledSize(bitmap.width, bitmap.height);
    if (width <= 0 || height <= 0) return null;

    // WebP 同时兼容透明通道与文字锐度，且被 Claude / Codex / Antigravity 三家全线支持。
    const webp = await encodeCanvasBlob(bitmap, width, height, "image/webp", WEBP_QUALITY);
    if (
      webp &&
      webp.type === "image/webp" &&
      webp.size > 0 &&
      webp.size < file.size * MIN_SAVING_RATIO
    ) {
      return { blob: webp, mime: "image/webp" };
    }

    // 若当前 WebView 不支持 WebP 编码，对 JPEG 原图回落高质量 JPEG 压缩（PNG 保留透明通道不硬转 JPEG）。
    if (mime === "image/jpeg") {
      const jpeg = await encodeCanvasBlob(bitmap, width, height, "image/jpeg", JPEG_QUALITY);
      if (
        jpeg &&
        jpeg.type === "image/jpeg" &&
        jpeg.size > 0 &&
        jpeg.size < file.size * MIN_SAVING_RATIO
      ) {
        return { blob: jpeg, mime: "image/jpeg" };
      }
    }
    return { blob: file, mime };
  } catch {
    return { blob: file, mime };
  } finally {
    bitmap?.close();
  }
}
