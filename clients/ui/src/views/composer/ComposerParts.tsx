// 输入舱的附属部分：待发图片与图片 MIME 解析。

import { memo } from "react";
import { ImageAttachments } from "../../components/controls";
import type { ImageAttachment } from "../../state/types";
import { compressImageIfNeeded } from "./imageCompress";

export const Attachments = memo(function Attachments(props: {
  images: ImageAttachment[];
  onRemove: (index: number) => void;
}) {
  return <ImageAttachments images={props.images} align="composer" onRemove={props.onRemove} />;
});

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

/** 读取图片文件为 base64（不含 data: 前缀），对超大静态截图/照片自动无感压缩缩放以消除移动端发图卡顿。 */
export async function readImage(
  file: File,
  mimeOverride?: string,
): Promise<ImageAttachment | null> {
  const sourceMime = mimeOverride || file.type || "image/png";
  const { blob, mime } = await compressImageIfNeeded(file, sourceMime);
  const url = await blobToDataUrl(blob);
  const comma = url.indexOf(",");
  if (comma < 0) return null;
  return {
    name: file.name || "粘贴的图片.png",
    mime_type: mime,
    data_base64: url.slice(comma + 1),
  };
}
