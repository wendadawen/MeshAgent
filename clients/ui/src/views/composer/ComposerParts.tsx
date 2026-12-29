// 输入舱图片 MIME 解析与异步读取编码（直连轻量压缩管线）。

import type { ImageAttachment } from "../../state/types";
import {
  canCompressImage,
  COMPRESS_MIN_BYTES,
  compressImageIfNeeded,
  verifyImageDecodable,
} from "./imageCompress";

/** 提取剪贴板图片文件，兼容仅通过 items 暴露文件的 WebView。 */
export function extractClipboardFiles(clipboardData: DataTransfer): File[] {
  const direct = Array.from(clipboardData.files ?? []);
  if (direct.some((f) => resolveImageMime(f).kind !== "ignore")) return direct;
  const items = clipboardData.items ? Array.from(clipboardData.items) : [];
  const fromItems: File[] = [];
  for (const item of items) {
    if (item.kind !== "file") continue;
    const f = item.getAsFile();
    if (f) fromItems.push(f);
  }
  return fromItems.length > 0 ? fromItems : direct;
}

/** 混合剪贴板粘贴时优先走 execCommand("insertText") 保留原生撤销栈，失败再回落 setRangeText/赋值。 */
export function insertPlainTextPreservingUndo(
  target: HTMLTextAreaElement,
  plainText: string,
): void {
  let inserted = false;
  if (document.activeElement === target && typeof document.execCommand === "function") {
    try {
      inserted = document.execCommand("insertText", false, plainText);
    } catch {
      inserted = false;
    }
  }
  if (!inserted) {
    const start = target.selectionStart ?? target.value.length;
    const end = target.selectionEnd ?? start;
    if (typeof target.setRangeText === "function") {
      target.setRangeText(plainText, start, end, "end");
    } else {
      target.value = target.value.slice(0, start) + plainText + target.value.slice(end);
      const nextCursor = start + plainText.length;
      target.setSelectionRange(nextCursor, nextCursor);
    }
  }
}

const EXT_IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  webp: "image/webp",
  gif: "image/gif",
};

const SUPPORTED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

/** 解析可上传图片 MIME；兼容 Android 空 type 文件，拦截 HEIC 等不支持格式。 */
export function resolveImageMime(file: File): {
  kind: "ok" | "unsupported" | "ignore";
  mime?: string;
} {
  const raw = file.type.split(";")[0]?.trim().toLowerCase() ?? "";
  if (raw === "image/jpg") return { kind: "ok", mime: "image/jpeg" };
  if (SUPPORTED_IMAGE_MIMES.has(raw)) return { kind: "ok", mime: raw };
  const ext = file.name.split(".").pop()?.toLowerCase() ?? "";
  if ((!raw || raw === "application/octet-stream") && ext in EXT_IMAGE_MIME) {
    return { kind: "ok", mime: EXT_IMAGE_MIME[ext] };
  }
  if (raw.startsWith("image/") || ext === "heic" || ext === "heif" || ext === "avif") {
    return { kind: "unsupported" };
  }
  return { kind: "ignore" };
}

function blobToDataUrl(blob: Blob): Promise<string> {
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => resolve(typeof reader.result === "string" ? reader.result : "");
    reader.onerror = () => resolve("");
    reader.readAsDataURL(blob);
  });
}

const MAX_IMAGE_NAME_CHARS = 255;
const DEFAULT_IMAGE_NAME = "粘贴的图片.png";
// 与后端 crates/server/src/gateway/auth_pending.rs::has_forbidden_name_char 严格对齐。
const IMAGE_NAME_STRIP_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u115f\u1160\u17b4\u17b5\u180e\u200b-\u200f\u2028-\u202e\u2060-\u2069\u3164\ufeff\uffa0]/g;

/** 净化图片文件名以对齐后端 session_validate.rs：剥离路径/控制/零宽/BiDi 字符，折叠连续 ..，按 255 码点保留扩展名截断。 */
export function sanitizeImageName(raw: string): string {
  const stripped = raw.replace(IMAGE_NAME_STRIP_RE, "");
  const segments = stripped.split(/[/\\]+/).filter(Boolean);
  let name = (segments[segments.length - 1] ?? "").trim().replace(/\.{2,}/g, ".");
  if (!name || name === ".") return DEFAULT_IMAGE_NAME;
  const chars = Array.from(name);
  if (chars.length > MAX_IMAGE_NAME_CHARS) {
    const dotIdx = name.lastIndexOf(".");
    if (dotIdx > 0) {
      const ext = name.slice(dotIdx);
      const extChars = Array.from(ext);
      if (extChars.length < MAX_IMAGE_NAME_CHARS) {
        const stemLimit = MAX_IMAGE_NAME_CHARS - extChars.length;
        const stem = Array.from(name.slice(0, dotIdx))
          .slice(0, stemLimit)
          .join("")
          .replace(/[\s.]+$/, "");
        name = stem ? `${stem}${ext}` : `image${ext}`;
      } else {
        name = chars.slice(0, MAX_IMAGE_NAME_CHARS).join("");
      }
    } else {
      name = chars.slice(0, MAX_IMAGE_NAME_CHARS).join("");
    }
    name = name.trim().replace(/\.{2,}/g, ".");
  }
  if (!name || name === "." || Array.from(name).length > MAX_IMAGE_NAME_CHARS) {
    return DEFAULT_IMAGE_NAME;
  }
  return name;
}

/** 单张图片体积硬上限（10 MB），与网关及压缩管线对齐。 */
export const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

export const imageBase64Bytes = (img: ImageAttachment) => img.data_base64.trim().length;
export const estimatedBase64Bytes = (rawBytes: number) =>
  rawBytes <= 0 ? 0 : Math.ceil(rawBytes / 3) * 4;

export function imageByteSize(img: ImageAttachment): number {
  const len = img.data_base64.length;
  if (len === 0) return 0;
  const pad = img.data_base64.endsWith("==") ? 2 : img.data_base64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((len * 3) / 4) - pad);
}

/** 混合剪贴板包含图片时保留纯文本撤销栈并同步回填文本与图片文件。 */
export function insertClipboardTextAndImages(opts: {
  clipboardData: DataTransfer;
  target: HTMLTextAreaElement;
  onText: (value: string) => void;
  onTextReplaced?: () => void;
  onFiles: (files: File[]) => void;
  preventDefault: () => void;
}): void {
  const files = extractClipboardFiles(opts.clipboardData);
  if (!files.some((f) => resolveImageMime(f).kind !== "ignore")) return;
  const plainText =
    typeof opts.clipboardData.getData === "function"
      ? opts.clipboardData.getData("text/plain")
      : "";
  opts.preventDefault();
  if (plainText) {
    insertPlainTextPreservingUndo(opts.target, plainText);
    opts.onText(opts.target.value);
    opts.onTextReplaced?.();
  }
  opts.onFiles(files);
}

/** 读取图片文件为 base64（不含 data: 前缀），对超大静态截图/照片自动无感压缩缩放以消除移动端发图卡顿。 */
export async function readImage(
  file: File,
  mimeOverride?: string,
): Promise<ImageAttachment | "oversize" | null> {
  if (file.size === 0) return null;
  const sourceMime = mimeOverride || file.type || "image/png";
  if (!canCompressImage(sourceMime) && file.size > MAX_IMAGE_BYTES) return "oversize";
  // 小图与 GIF 动图也执行轻量解码校验，拦截损坏或伪造后缀文件。
  if (!canCompressImage(sourceMime) || file.size <= COMPRESS_MIN_BYTES) {
    if (!(await verifyImageDecodable(file))) return null;
  }
  const compressed = await compressImageIfNeeded(file, sourceMime);
  if (!compressed) return null;
  const { blob, mime } = compressed;
  if (blob.size === 0) return null;
  // 在 Base64 编码前拦截超限原图/压缩回落图，避免产生 >100 MB 编码峰值。
  if (blob.size > MAX_IMAGE_BYTES) return "oversize";
  const url = await blobToDataUrl(blob);
  const comma = url.indexOf(",");
  if (comma < 0) return null;
  const data_base64 = url.slice(comma + 1);
  if (!data_base64) return null;
  return {
    name: sanitizeImageName(file.name),
    mime_type: mime,
    data_base64,
  };
}
