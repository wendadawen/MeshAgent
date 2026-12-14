// 输入舱图片附件校验、读取与按会话串行合并队列（从 Composer.tsx 拆出以保持体量精简）。

import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { toast, useMesh } from "../../state/store";
import type { ImageAttachment } from "../../state/types";
import { draftOf, setDraft } from "../../state/ui";
import { readImage, resolveImageMime } from "./ComposerParts";

export const MAX_IMAGES = 20;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES = 20 * 1024 * 1024;

function imageByteSize(img: ImageAttachment): number {
  const len = img.data_base64.length;
  if (len === 0) return 0;
  const pad = img.data_base64.endsWith("==") ? 2 : img.data_base64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((len * 3) / 4) - pad);
}

/** 同一会话的粘贴/选图串行合并，后一批基于队列中已写入的最新草稿校验张数与总大小。 */
const imageAddQueue = new Map<string, Promise<void>>();

function enqueueImageAdd(sessionId: string, task: () => Promise<void>): void {
  const prev = imageAddQueue.get(sessionId);
  const run = prev ? prev.then(task, task) : task();
  const settled = run.then(
    () => undefined,
    () => undefined,
  );
  imageAddQueue.set(sessionId, settled);
  void settled.finally(() => {
    if (imageAddQueue.get(sessionId) === settled) imageAddQueue.delete(sessionId);
  });
}

export function addComposerImages(opts: {
  sessionId: string;
  files: File[];
  allowImages: boolean;
  modelName: string;
}): void {
  const { sessionId, files, allowImages, modelName } = opts;
  const epoch = currentHubEpoch();
  const originHubId = useMesh.getState().hubId;
  enqueueImageAdd(sessionId, async () => {
    const resolved = files.map((f) => ({ file: f, info: resolveImageMime(f) }));
    const supported = resolved.filter(
      (x): x is { file: File; info: { kind: "ok"; mime: string } } =>
        x.info.kind === "ok" && Boolean(x.info.mime),
    );
    const hasUnsupported = resolved.some((x) => x.info.kind === "unsupported");
    if (hasUnsupported) {
      toast("暂不支持该图片格式，仅支持 PNG/JPG/WebP/GIF", "alert");
    }
    if (supported.length === 0) return;
    if (!allowImages) {
      toast(`${modelName} 不支持图片`, "alert");
      return;
    }
    const valid = supported.filter((x) => x.file.size <= MAX_IMAGE_BYTES);
    if (valid.length < supported.length) {
      toast("单张图片不能超过 10 MB", "alert");
    }
    if (valid.length === 0) return;
    const existingImages = draftOf(sessionId).images;
    const currentCount = existingImages.length;
    if (currentCount + valid.length > MAX_IMAGES) {
      toast(`一次最多 ${MAX_IMAGES} 张图片`, "alert");
    }
    const withinCount = valid.slice(0, Math.max(0, MAX_IMAGES - currentCount));
    let usedBytes = existingImages.reduce((sum, img) => sum + imageByteSize(img), 0);
    const accepted: typeof withinCount = [];
    let totalExceeded = false;
    for (const item of withinCount) {
      if (usedBytes + item.file.size > MAX_TOTAL_IMAGE_BYTES) {
        totalExceeded = true;
        continue;
      }
      usedBytes += item.file.size;
      accepted.push(item);
    }
    if (totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
    if (accepted.length === 0) return;
    const read = await Promise.all(accepted.map(({ file: f, info }) => readImage(f, info.mime)));
    const added = read.filter((x): x is ImageAttachment => x !== null);
    if (added.length === 0 || !isHubEpoch(epoch) || useMesh.getState().hubId !== originHubId) {
      return;
    }
    const latest = draftOf(sessionId);
    let latestBytes = latest.images.reduce((sum, img) => sum + imageByteSize(img), 0);
    const merged = [...latest.images];
    let latestOverflow = false;
    for (const img of added) {
      if (merged.length >= MAX_IMAGES) break;
      const size = imageByteSize(img);
      if (latestBytes + size > MAX_TOTAL_IMAGE_BYTES) {
        latestOverflow = true;
        continue;
      }
      latestBytes += size;
      merged.push(img);
    }
    if (latestOverflow && !totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
    setDraft(sessionId, { ...latest, images: merged });
  });
}
