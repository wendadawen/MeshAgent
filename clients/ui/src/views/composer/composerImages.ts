// 输入舱图片附件校验、读取、单次选择器防重入与按会话串行合并队列（从 Composer.tsx 拆出以保持体量精简）。

import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type DragEvent,
  type RefObject,
} from "react";
import { runWithConcurrency } from "../../lib/concurrency";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { toast, useMesh } from "../../state/store";
import type { ImageAttachment } from "../../state/types";
import {
  draftOf,
  FILE_MENTION_DRAG_MIME,
  insertToComposer,
  updateDraftImages,
} from "../../state/ui";
import { readImage, resolveImageMime } from "./ComposerParts";
import { canCompressImage } from "./imageCompress";

const MAX_IMAGES = 20;
const MAX_RAW_IMAGE_BYTES = 50 * 1024 * 1024;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES = 20 * 1024 * 1024;

function imageByteSize(img: ImageAttachment): number {
  const len = img.data_base64.length;
  if (len === 0) return 0;
  const pad = img.data_base64.endsWith("==") ? 2 : img.data_base64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((len * 3) / 4) - pad);
}

/** 计算图片内容指纹（MIME + base64 长度 + 首尾全量与中段采样的双哈希），用于粘贴/拖拽去重。 */
export function imageFingerprint(img: ImageAttachment): string {
  const data = img.data_base64;
  const len = data.length;
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b9;
  const mix = (idx: number) => {
    const code = data.charCodeAt(idx);
    h1 ^= code;
    h1 = Math.imul(h1, 0x01000193);
    h2 ^= code + idx;
    h2 = Math.imul(h2, 0x85ebca6b);
  };
  if (len <= 262_144) {
    for (let i = 0; i < len; i += 1) mix(i);
  } else {
    const edge = 256;
    for (let i = 0; i < edge; i += 1) mix(i);
    const step = Math.ceil((len - edge * 2) / 65_536);
    for (let i = edge; i < len - edge; i += step) mix(i);
    for (let i = len - edge; i < len; i += 1) mix(i);
  }
  return `${img.mime_type}:${len}:${(h1 >>> 0).toString(36)}:${(h2 >>> 0).toString(36)}`;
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

/** 处理混合剪贴板（富文本/文字 + 图片）：保留纯文本插入光标处并附加图片，防误吞文字。 */
function insertClipboardTextAndImages(opts: {
  clipboardData: DataTransfer;
  target: HTMLTextAreaElement;
  onText: (value: string) => void;
  onFiles: (files: File[]) => void;
  preventDefault: () => void;
}): void {
  const files = Array.from(opts.clipboardData.files);
  if (!files.some((f) => resolveImageMime(f).kind !== "ignore")) return;
  const plainText =
    typeof opts.clipboardData.getData === "function"
      ? opts.clipboardData.getData("text/plain")
      : "";
  opts.preventDefault();
  if (plainText) {
    const { target } = opts;
    const start = target.selectionStart ?? target.value.length;
    const end = target.selectionEnd ?? start;
    const nextVal = target.value.slice(0, start) + plainText + target.value.slice(end);
    target.value = nextVal;
    const nextCursor = start + plainText.length;
    target.setSelectionRange(nextCursor, nextCursor);
    opts.onText(nextVal);
  }
  opts.onFiles(files);
}

function addComposerImages(opts: {
  sessionId: string;
  files: File[];
  allowImages: boolean;
  modelName: string;
}): void {
  const { sessionId, files, allowImages, modelName } = opts;
  const epoch = currentHubEpoch();
  const originHubId = useMesh.getState().hubId;
  const queueKey = `${originHubId ?? ""}:${sessionId}`;
  enqueueImageAdd(queueKey, async () => {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== originHubId) return;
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
    let rawExceeded = false;
    let singleExceeded = false;
    const valid = supported.filter(({ file, info }) => {
      // 可压缩原图先仅按 50 MB 防解码 OOM 拦截，压缩后再按实际字节做 10 MB / 20 MB 精确校验；
      // 不可压缩格式（GIF 或无 createImageBitmap 环境）原图大小即最终大小，直接提前拦截省内存。
      if (canCompressImage(info.mime)) {
        if (file.size > MAX_RAW_IMAGE_BYTES) {
          rawExceeded = true;
          return false;
        }
        return true;
      }
      if (file.size > MAX_IMAGE_BYTES) {
        singleExceeded = true;
        return false;
      }
      return true;
    });
    if (rawExceeded) {
      toast("单张原图不能超过 50 MB", "alert");
    }
    if (singleExceeded) {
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
      if (!canCompressImage(item.info.mime)) {
        if (usedBytes + item.file.size > MAX_TOTAL_IMAGE_BYTES) {
          totalExceeded = true;
          continue;
        }
        usedBytes += item.file.size;
      }
      accepted.push(item);
    }
    if (totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
    if (accepted.length === 0) return;
    const read: Array<ImageAttachment | null> = new Array(accepted.length).fill(null);
    const indexed = accepted.map((item, idx) => ({ item, idx }));
    await runWithConcurrency(
      indexed,
      2,
      async ({ item, idx }) => {
        read[idx] = await readImage(item.file, item.info.mime);
      },
      () => isHubEpoch(epoch) && useMesh.getState().hubId === originHubId,
    );
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== originHubId) return;
    let postSingleExceeded = false;
    let failedCount = 0;
    const added = read.filter((x): x is ImageAttachment => {
      if (x === null) {
        failedCount += 1;
        return false;
      }
      if (imageByteSize(x) > MAX_IMAGE_BYTES) {
        postSingleExceeded = true;
        return false;
      }
      return true;
    });
    if (failedCount > 0) {
      toast("部分图片读取失败，请重试", "alert");
    }
    if (postSingleExceeded && !singleExceeded) {
      toast("单张图片不能超过 10 MB", "alert");
    }
    if (added.length === 0 || !isHubEpoch(epoch) || useMesh.getState().hubId !== originHubId) {
      return;
    }
    let latestOverflow = false;
    let duplicateCount = 0;
    updateDraftImages(sessionId, (currentImages) => {
      const seenFingerprints = new Set(currentImages.map(imageFingerprint));
      let latestBytes = currentImages.reduce((sum, img) => sum + imageByteSize(img), 0);
      const merged = [...currentImages];
      latestOverflow = false;
      duplicateCount = 0;
      for (const img of added) {
        const fp = imageFingerprint(img);
        if (seenFingerprints.has(fp)) {
          duplicateCount += 1;
          continue;
        }
        if (merged.length >= MAX_IMAGES) break;
        const size = imageByteSize(img);
        if (latestBytes + size > MAX_TOTAL_IMAGE_BYTES) {
          latestOverflow = true;
          continue;
        }
        seenFingerprints.add(fp);
        latestBytes += size;
        merged.push(img);
      }
      return merged.length !== currentImages.length ? merged : currentImages;
    });
    if (duplicateCount > 0) {
      toast(`已跳过 ${duplicateCount} 张重复图片`, "alert");
    }
    if (latestOverflow && !totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
  });
}

const PICKER_NO_BLUR_FALLBACK_MS = 800;
const PICKER_FOCUS_SETTLE_MS = 300;

/** 防止连续点击图片按钮把多次系统相册/文件选择器排进队列；选完、取消或切回前台后自动解锁不卡死。 */
export function useSingleImagePicker(
  inputRef: RefObject<HTMLInputElement | null>,
  onPickFiles: (files: File[]) => void,
) {
  const [picking, setPicking] = useState(false);
  const busyRef = useRef(false);
  const sawBackgroundRef = useRef(false);
  const noBlurTimerRef = useRef<number | null>(null);
  const settleTimerRef = useRef<number | null>(null);
  const cleanupRef = useRef<(() => void) | null>(null);
  const onPickRef = useRef(onPickFiles);
  onPickRef.current = onPickFiles;

  const release = useCallback(() => {
    if (noBlurTimerRef.current !== null) {
      window.clearTimeout(noBlurTimerRef.current);
      noBlurTimerRef.current = null;
    }
    if (settleTimerRef.current !== null) {
      window.clearTimeout(settleTimerRef.current);
      settleTimerRef.current = null;
    }
    cleanupRef.current?.();
    cleanupRef.current = null;
    sawBackgroundRef.current = false;
    if (busyRef.current) {
      busyRef.current = false;
      setPicking(false);
    }
  }, []);

  useEffect(() => release, [release]);

  const openPicker = useCallback(() => {
    const el = inputRef.current;
    if (busyRef.current || !el) return;
    busyRef.current = true;
    sawBackgroundRef.current = false;
    setPicking(true);

    const markBackground = () => {
      sawBackgroundRef.current = true;
      if (noBlurTimerRef.current !== null) {
        window.clearTimeout(noBlurTimerRef.current);
        noBlurTimerRef.current = null;
      }
      if (settleTimerRef.current !== null) {
        window.clearTimeout(settleTimerRef.current);
        settleTimerRef.current = null;
      }
    };
    const scheduleSettleRelease = () => {
      if (!sawBackgroundRef.current || !busyRef.current) return;
      if (settleTimerRef.current !== null) window.clearTimeout(settleTimerRef.current);
      settleTimerRef.current = window.setTimeout(release, PICKER_FOCUS_SETTLE_MS);
    };
    const onVisibility = () => {
      if (document.hidden) markBackground();
      else scheduleSettleRelease();
    };

    el.addEventListener("cancel", release, { once: true });
    window.addEventListener("blur", markBackground);
    window.addEventListener("focus", scheduleSettleRelease);
    document.addEventListener("visibilitychange", onVisibility);
    cleanupRef.current = () => {
      el.removeEventListener("cancel", release);
      window.removeEventListener("blur", markBackground);
      window.removeEventListener("focus", scheduleSettleRelease);
      document.removeEventListener("visibilitychange", onVisibility);
    };

    noBlurTimerRef.current = window.setTimeout(() => {
      if (!sawBackgroundRef.current) release();
    }, PICKER_NO_BLUR_FALLBACK_MS);

    el.click();
  }, [inputRef, release]);

  const onInputChange = useCallback(
    (e: ChangeEvent<HTMLInputElement>) => {
      release();
      const files = Array.from(e.target.files ?? []);
      e.target.value = "";
      if (files.length > 0) onPickRef.current(files);
    },
    [release],
  );

  return { picking, openPicker, onInputChange };
}

/** 统一管理输入舱图片选择、粘贴、拖拽导入与拖拽高亮复位，避免在 Composer 主组件堆叠事件细节。 */
export function useComposerAttachments(opts: {
  sid: string;
  hubId: string | null;
  archived: boolean;
  imagesOk: boolean;
  modelName: string;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  fileRef: RefObject<HTMLInputElement | null>;
  textRef: RefObject<string>;
  flushText: (sid: string, value: string, hubId: string | null) => void;
  commitLocalText: (value: string, immediate?: boolean) => void;
}) {
  const {
    sid,
    hubId,
    archived,
    imagesOk,
    modelName,
    inputRef,
    fileRef,
    textRef,
    flushText,
    commitLocalText,
  } = opts;
  const [dropping, setDropping] = useState(false);

  // 拖拽取消（如按 Escape 或切窗口）可能不触发目标元素的 dragleave/drop，全局监听确保高亮态复位。
  useEffect(() => {
    if (!dropping) return;
    const clearDrop = () => setDropping(false);
    window.addEventListener("dragend", clearDrop);
    window.addEventListener("drop", clearDrop);
    return () => {
      window.removeEventListener("dragend", clearDrop);
      window.removeEventListener("drop", clearDrop);
    };
  }, [dropping]);

  const addImages = (files: File[]) => {
    flushText(sid, inputRef.current?.value ?? textRef.current, hubId);
    addComposerImages({
      sessionId: sid,
      files,
      allowImages: imagesOk,
      modelName,
    });
  };
  const { picking, openPicker, onInputChange } = useSingleImagePicker(fileRef, addImages);

  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    if (archived) return;
    insertClipboardTextAndImages({
      clipboardData: e.clipboardData,
      target: inputRef.current ?? e.currentTarget,
      onText: (v) => commitLocalText(v, true),
      onFiles: addImages,
      preventDefault: () => e.preventDefault(),
    });
  };

  const onDragOver = (e: DragEvent) => {
    if (
      e.dataTransfer.types.includes("Files") ||
      e.dataTransfer.types.includes(FILE_MENTION_DRAG_MIME)
    ) {
      e.preventDefault();
      setDropping(true);
    }
  };

  const onDragLeave = (e: DragEvent) => {
    if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDropping(false);
  };

  const onDrop = (e: DragEvent) => {
    e.preventDefault();
    setDropping(false);
    if (archived) return;
    const draggedMention = e.dataTransfer.getData(FILE_MENTION_DRAG_MIME);
    if (draggedMention) {
      insertToComposer(sid, draggedMention);
      return;
    }
    addImages(Array.from(e.dataTransfer.files));
  };

  const removeImage = useCallback(
    (index: number) => {
      updateDraftImages(sid, (images) => images.filter((_, j) => j !== index));
    },
    [sid],
  );

  return {
    dropping,
    picking,
    openPicker,
    onInputChange,
    onPaste,
    onDragOver,
    onDragLeave,
    onDrop,
    removeImage,
  };
}
