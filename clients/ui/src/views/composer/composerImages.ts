// 输入舱图片附件校验、读取、单次选择器防重入与按会话串行合并队列（从 Composer.tsx 拆出以保持体量精简）。

import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type RefObject,
} from "react";
import { create } from "zustand";
import { runWithConcurrency } from "../../lib/utils";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { toast, useMesh } from "../../state/store";
import type { ImageAttachment } from "../../state/types";
import {
  draftOf,
  FILE_MENTION_DRAG_MIME,
  insertToComposer,
  updateDraftImages,
} from "../../state/ui";
import {
  estimatedBase64Bytes,
  imageBase64Bytes,
  imageByteSize,
  insertClipboardTextAndImages,
  MAX_IMAGE_BYTES,
  readImage,
  resolveImageMime,
} from "./ComposerParts";
import { canCompressImage, COMPRESS_MIN_BYTES } from "./imageCompress";

const MAX_IMAGES = 16; // 与 session_validate.rs 对齐
const MAX_RAW_IMAGE_BYTES = 50 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BASE64_BYTES = 16 * 1024 * 1024;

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

/** 一个会话正在处理的图片：逐批串行，处理好的放进草稿；已点发送的则跟着那条消息走。 */
interface ImageIntake {
  done: Promise<void>;
  /** 点发送时从草稿取走的图片，之后处理好的继续补在后面。 */
  taken: ImageAttachment[] | null;
}

const intakes = new Map<string, ImageIntake>();
/** 各会话输入框里还在处理的张数，用来显示占位。 */
const useProcessing = create<Record<string, number>>()(() => ({}));
const intakeKey = (sessionId: string) => `${useMesh.getState().hubId ?? ""}:${sessionId}`;

function enqueueImages(key: string, count: number, task: (intake: ImageIntake) => Promise<void>) {
  const intake = intakes.get(key) ?? { done: Promise.resolve(), taken: null };
  intakes.set(key, intake);
  useProcessing.setState((s) => ({ [key]: (s[key] ?? 0) + count }));
  const done = intake.done
    .then(() => task(intake))
    .catch(() => undefined)
    .then(() => {
      if (intakes.get(key) !== intake) return;
      useProcessing.setState((s) => ({ [key]: (s[key] ?? 0) - count }));
      if (intake.done === done) intakes.delete(key);
    });
  intake.done = done;
}

export const useProcessingImages = (hubId: string | null, sessionId: string): number =>
  useProcessing((s) => s[`${hubId ?? ""}:${sessionId}`] ?? 0);

export const hasProcessingImages = (sessionId: string) => intakes.has(intakeKey(sessionId));

/** 点发送时图片还没处理完：连同草稿里已有的一起交给这条消息，之后新选的图不再混进来。 */
export function takeProcessingImages(sessionId: string): Promise<ImageAttachment[]> | null {
  const key = intakeKey(sessionId);
  const intake = intakes.get(key);
  if (!intake) return null;
  const taken = draftOf(sessionId).images;
  intake.taken = taken;
  intakes.delete(key);
  useProcessing.setState({ [key]: 0 });
  return intake.done.then(() => intake.taken ?? taken);
}

function isSessionArchived(sessionId: string): boolean {
  return useMesh.getState().sessions.some((s) => s.id === sessionId && s.archived);
}

function addComposerImages(opts: {
  sessionId: string;
  files: File[];
  allowImages: boolean;
  getAllowImages: () => boolean;
  modelName: string;
}): void {
  const { sessionId, files, allowImages, getAllowImages, modelName } = opts;
  const epoch = currentHubEpoch();
  const originHubId = useMesh.getState().hubId;
  const notify = (msg: string) => toast(msg, "alert");
  const count = files.filter((f) => resolveImageMime(f).kind === "ok").length;
  enqueueImages(intakeKey(sessionId), allowImages ? count : 0, async (intake) => {
    const stillValid = () =>
      isHubEpoch(epoch) &&
      useMesh.getState().hubId === originHubId &&
      !isSessionArchived(sessionId);
    if (!stillValid()) return;
    const resolved = files.map((f) => ({ file: f, info: resolveImageMime(f) }));
    const supported = resolved.filter(
      (x): x is { file: File; info: { kind: "ok"; mime: string } } =>
        x.info.kind === "ok" && Boolean(x.info.mime),
    );
    if (resolved.some((x) => x.info.kind === "unsupported")) {
      notify("暂不支持该图片格式，仅支持 PNG/JPG/WebP/GIF");
    }
    if (supported.length === 0) return;
    if (!allowImages || !getAllowImages()) {
      notify(`${modelName} 不支持图片`);
      return;
    }
    let emptyCount = 0;
    let rawExceeded = false;
    let singleExceeded = false;
    const valid = supported.filter(({ file, info }) => {
      if (file.size === 0) {
        emptyCount += 1;
        return false;
      }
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
    if (emptyCount > 0) notify("图片文件为空，无法添加");
    if (rawExceeded) notify("单张原图不能超过 50 MB");
    if (singleExceeded) notify("单张图片不能超过 10 MB");
    if (valid.length === 0) return;
    const existingImages = intake.taken ?? draftOf(sessionId).images;
    if (existingImages.length >= MAX_IMAGES) {
      notify(`一次最多 ${MAX_IMAGES} 张图片`);
      return;
    }
    const remainingSlots = MAX_IMAGES - existingImages.length;
    const seen = new Set(existingImages.map(imageFingerprint));
    const added: ImageAttachment[] = [];
    const existingBytes = existingImages.reduce((sum, img) => sum + imageBase64Bytes(img), 0);
    let preBytes = existingBytes;
    let usedBytes = existingBytes;
    let totalExceeded = false;
    let postSingleExceeded = false;
    let failedCount = 0;
    let duplicateCount = 0;
    let countOverflow = false;
    const seenIncompMeta = new Set<string>();
    const candidates: typeof valid = [];
    for (const item of valid) {
      // GIF 与同名同尺寸的不可压缩重复图推迟到指纹去重后再判 16 MiB Base64 上限，避免重复图误报超限。
      if (!canCompressImage(item.info.mime) && item.info.mime !== "image/gif") {
        const metaKey = `${item.info.mime}:${item.file.size}:${item.file.name}:${item.file.lastModified}`;
        if (!seenIncompMeta.has(metaKey)) {
          const estB64 = estimatedBase64Bytes(item.file.size);
          if (preBytes + estB64 > MAX_TOTAL_IMAGE_BASE64_BYTES) {
            totalExceeded = true;
            continue;
          }
          seenIncompMeta.add(metaKey);
          preBytes += estB64;
        }
      }
      candidates.push(item);
    }
    let totalExceededToasted = false;
    if (totalExceeded) {
      totalExceededToasted = true;
      notify("图片总大小不能超过 16 MB（编码后）");
    }
    if (candidates.length === 0) return;

    // 大图（>350 KB）按并发 1 串行读取与解码防位图/Base64 峰值 OOM；小图维持并发 2。
    const isLarge = (item: (typeof candidates)[number]) => item.file.size > COMPRESS_MIN_BYTES;
    for (let cursor = 0; cursor < candidates.length;) {
      if (!stillValid()) return;
      if (!getAllowImages()) {
        notify("已切换至不支持图片的模型，已取消添加图片");
        return;
      }
      if (added.length >= remainingSlots) {
        countOverflow = true;
        break;
      }
      const step =
        isLarge(candidates[cursor]!) ||
        (candidates[cursor + 1] !== undefined && isLarge(candidates[cursor + 1]!))
          ? 1
          : 2;
      const wave = candidates.slice(cursor, cursor + step);
      cursor += wave.length;
      const waveResults: Array<ImageAttachment | "oversize" | null> = new Array(wave.length).fill(
        null,
      );
      await runWithConcurrency(
        wave.map((item, idx) => ({ item, idx })),
        wave.length,
        async ({ item, idx }) => {
          waveResults[idx] = await readImage(item.file, item.info.mime);
        },
        stillValid,
      );
      if (!stillValid()) return;
      for (const img of waveResults) {
        if (img === "oversize") {
          postSingleExceeded = true;
          continue;
        }
        if (img === null || imageByteSize(img) === 0) {
          failedCount += 1;
          continue;
        }
        const size = imageByteSize(img);
        if (size > MAX_IMAGE_BYTES) {
          postSingleExceeded = true;
          continue;
        }
        const fp = imageFingerprint(img);
        if (seen.has(fp)) {
          duplicateCount += 1;
          continue;
        }
        if (added.length >= remainingSlots) {
          countOverflow = true;
          continue;
        }
        const b64Bytes = imageBase64Bytes(img);
        if (usedBytes + b64Bytes > MAX_TOTAL_IMAGE_BASE64_BYTES) {
          totalExceeded = true;
          continue;
        }
        seen.add(fp);
        usedBytes += b64Bytes;
        added.push(img);
      }
    }
    if (!stillValid()) return;
    if (!getAllowImages()) {
      notify("已切换至不支持图片的模型，已取消添加图片");
      return;
    }
    if (failedCount > 0) notify("部分图片读取失败或已损坏，请重试");
    if (postSingleExceeded && !singleExceeded) notify("单张图片不能超过 10 MB");
    if (added.length === 0) {
      if (duplicateCount > 0) notify(`已跳过 ${duplicateCount} 张重复图片`);
      if (countOverflow) notify(`一次最多 ${MAX_IMAGES} 张图片`);
      if (totalExceeded && !totalExceededToasted) notify("图片总大小不能超过 16 MB（编码后）");
      return;
    }
    let latestOverflow = false;
    let latestDup = 0;
    let latestCountOverflow = false;
    const merge = (currentImages: ImageAttachment[]) => {
      const seenFingerprints = new Set(currentImages.map(imageFingerprint));
      let latestBytes = currentImages.reduce((sum, img) => sum + imageBase64Bytes(img), 0);
      const merged = [...currentImages];
      latestOverflow = false;
      latestDup = 0;
      latestCountOverflow = false;
      for (const img of added) {
        const fp = imageFingerprint(img);
        if (seenFingerprints.has(fp)) {
          latestDup += 1;
          continue;
        }
        if (merged.length >= MAX_IMAGES) {
          latestCountOverflow = true;
          continue;
        }
        const b64Bytes = imageBase64Bytes(img);
        if (latestBytes + b64Bytes > MAX_TOTAL_IMAGE_BASE64_BYTES) {
          latestOverflow = true;
          continue;
        }
        seenFingerprints.add(fp);
        latestBytes += b64Bytes;
        merged.push(img);
      }
      return merged.length !== currentImages.length ? merged : currentImages;
    };
    if (intake.taken) intake.taken = merge(intake.taken);
    else updateDraftImages(sessionId, merge);
    const totalDup = duplicateCount + latestDup;
    if (totalDup > 0) notify(`已跳过 ${totalDup} 张重复图片`);
    if (countOverflow || latestCountOverflow) notify(`一次最多 ${MAX_IMAGES} 张图片`);
    if ((totalExceeded || latestOverflow) && !totalExceededToasted) {
      notify("图片总大小不能超过 16 MB（编码后）");
    }
  });
}

const PICKER_NO_BLUR_FALLBACK_MS = 800;
const PICKER_FOCUS_SETTLE_MS = 300;

/** 防止连续点击图片按钮把多次系统相册/文件选择器排进队列；选完、取消或切回前台后自动解锁不卡死。 */
export function useSingleImagePicker(
  inputRef: RefObject<HTMLInputElement | null>,
  onPickFiles: (files: File[]) => void,
  scope?: { sid: string; hubId: string | null; archived: boolean },
) {
  const [picking, setPicking] = useState(false);
  const busyRef = useRef(false);
  const sawBackgroundRef = useRef(false);
  const noBlurTimerRef = useRef<number | null>(null);
  const settleTimerRef = useRef<number | null>(null);
  const cleanupRef = useRef<(() => void) | null>(null);
  const originRef = useRef<{ sid: string; hubId: string | null; epoch: number } | null>(null);
  const invalidatedRef = useRef(false);
  const onPickRef = useRef(onPickFiles);
  onPickRef.current = onPickFiles;
  const scopeRef = useRef(scope);
  scopeRef.current = scope;

  const release = useCallback((clearOrigin = true) => {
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
    if (clearOrigin) originRef.current = null;
    if (busyRef.current) {
      busyRef.current = false;
      setPicking(false);
    }
  }, []);

  useEffect(() => () => release(true), [release]);

  useEffect(() => {
    if (busyRef.current || originRef.current !== null) invalidatedRef.current = true;
    release(true);
    if (inputRef.current) inputRef.current.value = "";
  }, [scope?.sid, scope?.hubId, scope?.archived, inputRef, release]);

  const openPicker = useCallback(() => {
    const el = inputRef.current;
    if (busyRef.current || !el || scopeRef.current?.archived) return;
    invalidatedRef.current = false;
    busyRef.current = true;
    sawBackgroundRef.current = false;
    if (scopeRef.current) {
      originRef.current = {
        sid: scopeRef.current.sid,
        hubId: scopeRef.current.hubId,
        epoch: currentHubEpoch(),
      };
    }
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
    const unlockUi = () => release(false);
    const onCancel = () => release(true);
    const scheduleSettleRelease = () => {
      if (!sawBackgroundRef.current || !busyRef.current) return;
      if (settleTimerRef.current !== null) window.clearTimeout(settleTimerRef.current);
      settleTimerRef.current = window.setTimeout(unlockUi, PICKER_FOCUS_SETTLE_MS);
    };
    const onVisibility = () => {
      if (document.hidden) markBackground();
      else scheduleSettleRelease();
    };

    el.addEventListener("cancel", onCancel, { once: true });
    window.addEventListener("blur", markBackground);
    window.addEventListener("focus", scheduleSettleRelease);
    document.addEventListener("visibilitychange", onVisibility);
    cleanupRef.current = () => {
      el.removeEventListener("cancel", onCancel);
      window.removeEventListener("blur", markBackground);
      window.removeEventListener("focus", scheduleSettleRelease);
      document.removeEventListener("visibilitychange", onVisibility);
    };

    noBlurTimerRef.current = window.setTimeout(() => {
      if (!sawBackgroundRef.current) unlockUi();
    }, PICKER_NO_BLUR_FALLBACK_MS);

    el.click();
  }, [inputRef, release]);

  const onInputChange = useCallback(
    (e: ChangeEvent<HTMLInputElement>) => {
      const origin = originRef.current;
      const cur = scopeRef.current;
      const wasInvalidated = invalidatedRef.current;
      invalidatedRef.current = false;
      release(true);
      const files = Array.from(e.target.files ?? []);
      e.target.value = "";
      if (wasInvalidated || files.length === 0 || cur?.archived) return;
      if (origin && cur) {
        if (
          origin.sid !== cur.sid ||
          origin.hubId !== cur.hubId ||
          !isHubEpoch(origin.epoch) ||
          isSessionArchived(origin.sid)
        ) {
          return;
        }
      }
      onPickRef.current(files);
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
  onTextReplaced?: () => void;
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
    onTextReplaced,
  } = opts;
  const [dropping, setDropping] = useState(false);
  const imagesOkRef = useRef(imagesOk);
  imagesOkRef.current = imagesOk;

  // 拖拽取消（如按 Escape 或失焦切窗口）可能不触发目标元素的 dragleave/drop，全局监听确保高亮态复位。
  useEffect(() => {
    if (!dropping) return;
    const clearDrop = () => setDropping(false);
    const onKeyDown = (e: globalThis.KeyboardEvent) => {
      if (e.key === "Escape") clearDrop();
    };
    window.addEventListener("dragend", clearDrop);
    window.addEventListener("drop", clearDrop);
    window.addEventListener("blur", clearDrop);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("dragend", clearDrop);
      window.removeEventListener("drop", clearDrop);
      window.removeEventListener("blur", clearDrop);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [dropping]);

  useEffect(() => {
    if (archived) setDropping(false);
  }, [archived, sid]);

  const addImages = (files: File[]) => {
    if (archived) return;
    flushText(sid, inputRef.current?.value ?? textRef.current, hubId);
    addComposerImages({
      sessionId: sid,
      files,
      allowImages: imagesOk,
      getAllowImages: () => imagesOkRef.current,
      modelName,
    });
  };
  const { picking, openPicker, onInputChange } = useSingleImagePicker(fileRef, addImages, {
    sid,
    hubId,
    archived,
  });

  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    if (archived) return;
    insertClipboardTextAndImages({
      clipboardData: e.clipboardData,
      target: inputRef.current ?? e.currentTarget,
      onText: (v) => commitLocalText(v, true),
      onTextReplaced,
      onFiles: addImages,
      preventDefault: () => e.preventDefault(),
    });
  };

  /** 拖到对话区任意位置都算，不用瞄准输入框。 */
  const zoneOf = () => inputRef.current?.closest("[data-drop-zone]") ?? null;

  const onDragOver = (e: globalThis.DragEvent) => {
    if (archived) return;
    const types = e.dataTransfer?.types;
    if (types?.includes("Files") || types?.includes(FILE_MENTION_DRAG_MIME)) {
      e.preventDefault();
      setDropping(true);
    }
  };

  const onDragLeave = (e: globalThis.DragEvent) => {
    if (!(e.relatedTarget instanceof Node && zoneOf()?.contains(e.relatedTarget))) {
      setDropping(false);
    }
  };

  const onDrop = (e: globalThis.DragEvent) => {
    e.preventDefault();
    setDropping(false);
    if (archived || !e.dataTransfer) return;
    const draggedMention = e.dataTransfer.getData(FILE_MENTION_DRAG_MIME);
    if (draggedMention) {
      insertToComposer(sid, draggedMention);
      return;
    }
    const items = e.dataTransfer.items ? Array.from(e.dataTransfer.items) : [];
    const files: File[] = [];
    if (items.length > 0 && items.some((it) => typeof it.webkitGetAsEntry === "function")) {
      for (const it of items) {
        if (it.kind !== "file") continue;
        if (it.webkitGetAsEntry?.()?.isDirectory) continue;
        const f = it.getAsFile();
        if (f) files.push(f);
      }
    } else {
      files.push(...Array.from(e.dataTransfer.files));
    }
    if (files.length > 0) addImages(files);
  };

  const dropRef = useRef({ onDragOver, onDragLeave, onDrop });
  dropRef.current = { onDragOver, onDragLeave, onDrop };
  useEffect(() => {
    const zone = zoneOf();
    if (!(zone instanceof HTMLElement)) return;
    const over = (e: globalThis.DragEvent) => dropRef.current.onDragOver(e);
    const leave = (e: globalThis.DragEvent) => dropRef.current.onDragLeave(e);
    const drop = (e: globalThis.DragEvent) => dropRef.current.onDrop(e);
    zone.addEventListener("dragover", over);
    zone.addEventListener("dragleave", leave);
    zone.addEventListener("drop", drop);
    return () => {
      zone.removeEventListener("dragover", over);
      zone.removeEventListener("dragleave", leave);
      zone.removeEventListener("drop", drop);
    };
  }, [inputRef]);

  const removeImage = useCallback(
    (index: number) => {
      if (archived) return;
      updateDraftImages(sid, (images) => images.filter((_, j) => j !== index));
    },
    [sid, archived],
  );

  return {
    dropping,
    picking,
    openPicker,
    onInputChange,
    onPaste,
    removeImage,
  };
}
