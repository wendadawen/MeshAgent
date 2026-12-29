// 客户端图片轻量无感压缩：在选图/粘贴阶段异步缩放超大截图与照片（最长边 ≤ 2048px，转高画质 WebP），
// 消除移动端发图时的数 MB Base64 IPC 卡顿与弱网回环延迟；保留 GIF 动图与小图原样不重编码。

const MAX_EDGE_PX = 2048;
/** 单边解码硬上限，避免超大纹理直接打爆移动端 GPU/WebView。 */
const MAX_DECODE_EDGE_PX = 16_384;
/** 解码总像素硬上限（50 MP ≈ 200 MB RGBA），覆盖 48 MP 手机原图并拦截 16000×16000 炸弹图。 */
const MAX_DECODE_PIXELS = 50_000_000;
/** 低于 350 KB 的图片本身传输极快，直接原样保留免二次编码损画质。 */
export const COMPRESS_MIN_BYTES = 350 * 1024;
const WEBP_QUALITY = 0.85;
const JPEG_QUALITY = 0.86;
/** 压缩后至少缩小 10% 才采用，避免已高度优化的图片被重编码变大。 */
const MIN_SAVING_RATIO = 0.9;
const HEADER_BASIC_BYTES = 64;
const HEADER_JPEG_BYTES = 256 * 1024;
const JPEG_HOP_CHUNK_BYTES = 4096;
const MAX_JPEG_SEGMENTS = 256;
const MAX_JPEG_FF_PAD = 1024;

let decodeQueue: Promise<void> = Promise.resolve();

/** 全局串行化位图解码，防止多批次或并发调用同时持有两张超大 RGBA 位图。 */
function enqueueDecode<T>(task: () => Promise<T>): Promise<T> {
  const run = decodeQueue.then(task, task);
  decodeQueue = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

function isWithinDecodeLimits(width: number, height: number): boolean {
  return (
    width > 0 &&
    height > 0 &&
    width <= MAX_DECODE_EDGE_PX &&
    height <= MAX_DECODE_EDGE_PX &&
    width * height <= MAX_DECODE_PIXELS
  );
}

function parsePngDimensions(
  bytes: Uint8Array,
  view: DataView,
): { width: number; height: number } | null {
  if (
    bytes.length < 24 ||
    bytes[0] !== 0x89 ||
    bytes[1] !== 0x50 ||
    bytes[2] !== 0x4e ||
    bytes[3] !== 0x47 ||
    bytes[4] !== 0x0d ||
    bytes[5] !== 0x0a ||
    bytes[6] !== 0x1a ||
    bytes[7] !== 0x0a ||
    bytes[12] !== 0x49 ||
    bytes[13] !== 0x48 ||
    bytes[14] !== 0x44 ||
    bytes[15] !== 0x52
  ) {
    return null;
  }
  const width = view.getUint32(16, false);
  const height = view.getUint32(20, false);
  return width > 0 && height > 0 ? { width, height } : null;
}

function parseGifDimensions(
  bytes: Uint8Array,
  view: DataView,
): { width: number; height: number } | null {
  if (
    bytes.length < 10 ||
    bytes[0] !== 0x47 ||
    bytes[1] !== 0x49 ||
    bytes[2] !== 0x46 ||
    bytes[3] !== 0x38 ||
    (bytes[4] !== 0x37 && bytes[4] !== 0x39) ||
    bytes[5] !== 0x61
  ) {
    return null;
  }
  const width = view.getUint16(6, true);
  const height = view.getUint16(8, true);
  return width > 0 && height > 0 ? { width, height } : null;
}

function parseWebpDimensions(bytes: Uint8Array): { width: number; height: number } | null {
  if (
    bytes.length < 30 ||
    bytes[0] !== 0x52 ||
    bytes[1] !== 0x49 ||
    bytes[2] !== 0x46 ||
    bytes[3] !== 0x46 ||
    bytes[8] !== 0x57 ||
    bytes[9] !== 0x45 ||
    bytes[10] !== 0x42 ||
    bytes[11] !== 0x50
  ) {
    return null;
  }
  const chunk = String.fromCharCode(bytes[12]!, bytes[13]!, bytes[14]!, bytes[15]!);
  if (chunk === "VP8X") {
    const width = 1 + (bytes[24]! | (bytes[25]! << 8) | (bytes[26]! << 16));
    const height = 1 + (bytes[27]! | (bytes[28]! << 8) | (bytes[29]! << 16));
    return width > 0 && height > 0 ? { width, height } : null;
  }
  if (chunk === "VP8 " && bytes[23] === 0x9d && bytes[24] === 0x01 && bytes[25] === 0x2a) {
    const width = (bytes[26]! | (bytes[27]! << 8)) & 0x3fff;
    const height = (bytes[28]! | (bytes[29]! << 8)) & 0x3fff;
    return width > 0 && height > 0 ? { width, height } : null;
  }
  if (chunk === "VP8L" && bytes[20] === 0x2f) {
    const bits = bytes[21]! | (bytes[22]! << 8) | (bytes[23]! << 16) | (bytes[24]! << 24);
    const width = (bits & 0x3fff) + 1;
    const height = ((bits >>> 14) & 0x3fff) + 1;
    return width > 0 && height > 0 ? { width, height } : null;
  }
  return null;
}

/** 按 JPEG 段头 segLen 定点跳读（最多 256 段），穿透超过 256 KB 的 EXIF/ICC/XMP/MPF 定位 SOF 尺寸。 */
async function readJpegDimensions(file: Blob): Promise<{ width: number; height: number } | null> {
  if (file.size < 4) return null;
  let chunkStart = 0;
  let buf = await file.slice(0, Math.min(file.size, HEADER_JPEG_BYTES)).arrayBuffer();
  let bytes = new Uint8Array(buf);
  let view = new DataView(buf);
  if (bytes.length < 2 || bytes[0] !== 0xff || bytes[1] !== 0xd8) return null;

  const ensure = async (pos: number, minLen: number): Promise<boolean> => {
    if (pos >= file.size || pos + minLen > file.size) return false;
    if (pos >= chunkStart && pos + minLen <= chunkStart + bytes.length) return true;
    const readLen = Math.min(file.size - pos, Math.max(minLen, JPEG_HOP_CHUNK_BYTES));
    buf = await file.slice(pos, pos + readLen).arrayBuffer();
    bytes = new Uint8Array(buf);
    view = new DataView(buf);
    chunkStart = pos;
    return bytes.length >= minLen;
  };

  let offset = 2;
  for (let hops = 0; hops < MAX_JPEG_SEGMENTS && offset < file.size; hops += 1) {
    if (!(await ensure(offset, 1)) || bytes[offset - chunkStart] !== 0xff) return null;
    offset += 1;
    let marker = 0xff;
    let padCount = 0;
    while (marker === 0xff) {
      if (++padCount > MAX_JPEG_FF_PAD || !(await ensure(offset, 1))) return null;
      marker = bytes[offset - chunkStart]!;
      offset += 1;
    }
    if (marker === 0xd9 || marker === 0xda) return null;
    if (marker === 0x00 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) continue;
    if (!(await ensure(offset, 2))) return null;
    const segLen = view.getUint16(offset - chunkStart, false);
    if (segLen < 2) return null;
    if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
      if (segLen < 7 || !(await ensure(offset, 7))) return null;
      const rel = offset - chunkStart;
      const height = view.getUint16(rel + 3, false);
      const width = view.getUint16(rel + 5, false);
      return width > 0 && height > 0 ? { width, height } : null;
    }
    offset += segLen;
  }
  return null;
}

/** 轻量读取图片二进制头尺寸（不触发位图解码），用于前置拦截超分辨率炸弹图。 */
export async function readImageDimensions(
  file: Blob,
): Promise<{ width: number; height: number } | null> {
  try {
    const headBuf = await file.slice(0, HEADER_BASIC_BYTES).arrayBuffer();
    const headBytes = new Uint8Array(headBuf);
    const headView = new DataView(headBuf);
    const basic =
      parsePngDimensions(headBytes, headView) ??
      parseGifDimensions(headBytes, headView) ??
      parseWebpDimensions(headBytes);
    if (basic) return basic;
    if (headBytes.length >= 2 && headBytes[0] === 0xff && headBytes[1] === 0xd8) {
      return await readJpegDimensions(file);
    }
    return null;
  } catch {
    return null;
  }
}

/** 预检尺寸并显式指定 imageOrientation: "from-image"；仅约束长边 resize 以兼容 EXIF 旋转。 */
async function decodeBoundedBitmap(file: Blob, targetMaxEdge: number): Promise<ImageBitmap | null> {
  const dims = await readImageDimensions(file);
  if (dims && !isWithinDecodeLimits(dims.width, dims.height)) return null;
  const scaled = dims ? computeScaledSize(dims.width, dims.height, targetMaxEdge) : null;
  const opts: ImageBitmapOptions = scaled?.scaled
    ? dims!.width >= dims!.height
      ? { imageOrientation: "from-image", resizeWidth: scaled.width, resizeQuality: "high" }
      : { imageOrientation: "from-image", resizeHeight: scaled.height, resizeQuality: "high" }
    : { imageOrientation: "from-image" };
  let bitmap: ImageBitmap | null = null;
  try {
    bitmap = await createImageBitmap(file, opts);
  } catch {
    try {
      bitmap = await createImageBitmap(file);
    } catch {
      return null;
    }
  }
  if (!isWithinDecodeLimits(bitmap.width, bitmap.height)) {
    bitmap.close();
    return null;
  }
  return bitmap;
}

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
        const blob = await canvas.convertToBlob({ type: mime, quality }).catch(() => null);
        if (blob && blob.size > 0 && blob.type === mime) return blob;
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
  return enqueueDecode(async () => {
    const bitmap = await decodeBoundedBitmap(file, 256);
    if (!bitmap) return false;
    try {
      return bitmap.width > 0 && bitmap.height > 0;
    } finally {
      bitmap.close();
    }
  });
}

/** 必要时对静态大图执行异步压缩与等比缩放；解码失败或超分辨率返回 null，其余情况无损回退原图。 */
export async function compressImageIfNeeded(
  file: File,
  mime: string,
): Promise<{ blob: Blob; mime: string } | null> {
  if (!canCompressImage(mime) || file.size <= COMPRESS_MIN_BYTES) {
    return { blob: file, mime };
  }

  return enqueueDecode(async () => {
    const bitmap = await decodeBoundedBitmap(file, MAX_EDGE_PX);
    if (!bitmap) return null;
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
      bitmap.close();
    }
  });
}
