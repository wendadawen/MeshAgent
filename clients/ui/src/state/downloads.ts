// 保存到当前 Link 的下载目录。Hub 文件始终按原始字节传输，预览仅用于显示。

import type { SaveFileInput } from "../bridge/interface";
import type { FileChunk } from "../protocol";
import { base64ToBytes, isCanonicalBase64 } from "../lib/bytes";
import { currentHubEpoch, invoke, isHubEpoch, saveNativeFile } from "./connection";
import { errorLine, fail, reportActionError } from "./errors";
import { expectReply, subscribeHubEpoch } from "./rpc";
import { dismissToast, toast, useMesh } from "./store";

const BASE64_CHUNK_CHARS = 512 * 1024;
const CHUNK_WAIT_MS = 30_000;
const activeDownloads = new Map<string, AbortController>();

async function saveChunks(
  input: SaveFileInput,
  signal?: AbortSignal,
  isCurrent?: () => boolean,
  isUserCanceled?: () => boolean,
): Promise<void> {
  const saved = await saveNativeFile(input);
  if (saved !== null) {
    // 原生文件已实际落盘：仅当用户主动取消时抑止提示，切 Hub 仍如实告知已保存。
    if (!isUserCanceled?.()) toast(`已保存到「下载」：${saved}`, "check");
    return;
  }
  if (signal?.aborted || (isCurrent && !isCurrent())) return;

  // 纯浏览器开发模式使用浏览器的本地下载。
  const parts: BlobPart[] = [];
  for await (const chunk of input.chunks) {
    if (signal?.aborted || (isCurrent && !isCurrent())) return;
    parts.push(base64ToBytes(chunk));
  }
  if (signal?.aborted || (isCurrent && !isCurrent())) return;
  const url = URL.createObjectURL(new Blob(parts, { type: input.mimeType }));
  const link = document.createElement("a");
  link.href = url;
  link.download = input.fileName;
  document.body.appendChild(link);
  link.click();
  link.remove();
  // 浏览器开始读取 Blob 可能晚于 click，延迟回收避免下载被掐断。
  window.setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

/** 保存已经在界面内存中的图片等小文件。 */
export async function downloadFile(input: {
  fileName: string;
  mimeType: string;
  base64: string;
}): Promise<void> {
  const { fileName, mimeType, base64 } = input;
  async function* chunks() {
    const clean = base64.replace(/\s+/g, "");
    for (let offset = 0; offset < clean.length; offset += BASE64_CHUNK_CHARS) {
      yield clean.slice(offset, offset + BASE64_CHUNK_CHARS);
    }
  }
  try {
    await saveChunks({ fileName, mimeType, chunks: chunks() });
  } catch (err) {
    reportActionError(err);
  }
}

function waitForChunk(
  sessionId: string,
  path: string,
  offset: number,
  revision: string | null,
  signal: AbortSignal,
): Promise<FileChunk> {
  return new Promise((resolve, reject) => {
    let settled = false;
    const finish = (fn: () => void) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      signal.removeEventListener("abort", onAbort);
      fn();
    };
    const onAbort = () => finish(() => reject(signal.reason));
    const timer = window.setTimeout(() => {
      finish(() => reject(fail("timeout", "读取文件分片超时")));
    }, CHUNK_WAIT_MS);
    if (signal.aborted) {
      finish(() => reject(signal.reason));
      return;
    }
    signal.addEventListener("abort", onAbort, { once: true });
    void invoke({
      type: "workspace_read_file_chunk",
      session_id: sessionId,
      path,
      offset,
      revision,
    })
      .then((reply) => expectReply(reply, "file_chunk"))
      .then((chunk) => finish(() => resolve(chunk)))
      .catch((err: unknown) => finish(() => reject(err)));
  });
}

export async function downloadWorkspaceFile(
  sessionId: string,
  path: string,
  fileName: string,
): Promise<void> {
  const epoch = currentHubEpoch();
  const startHubId = useMesh.getState().hubId;
  // 去重键不含 epoch，防止同 Hub 重连重试绕过去重并发落盘同一文件。
  const key = JSON.stringify([startHubId ?? "", sessionId, path]);
  if (activeDownloads.has(key)) return;
  const controller = new AbortController();
  const { signal } = controller;
  activeDownloads.set(key, controller);
  // 原生保存一旦启动，去重键必须等到旧 saveChunks 真正 settle 才在 finally 释放，防并发双写。
  let savingNative = false;
  const abortAndRelease = () => {
    if (!savingNative && activeDownloads.get(key) === controller) activeDownloads.delete(key);
    controller.abort();
  };
  const stopWatchingHub = useMesh.subscribe((state, prev) => {
    if (state.hubId !== prev.hubId) abortAndRelease();
  });
  const stopWatchingEpoch = subscribeHubEpoch(abortAndRelease);
  let userCanceled = false;
  const toastId = toast(
    `准备下载 ${fileName}`,
    "monitor",
    "",
    "info",
    {
      label: "取消下载",
      onClick: () => {
        userCanceled = true;
        controller.abort();
      },
    },
    true,
  );
  const isCurrentEpochAndHub = () => isHubEpoch(epoch) && useMesh.getState().hubId === startHubId;
  const isCurrent = () => isCurrentEpochAndHub() && !signal.aborted;
  const checkActive = () => {
    if (!isCurrentEpochAndHub()) controller.abort();
    signal.throwIfAborted();
  };
  const read = (offset: number, revision: string | null) => {
    checkActive();
    return waitForChunk(sessionId, path, offset, revision, signal);
  };

  try {
    const first = await read(0, null);
    const { file_name, mime_type, size, revision } = first;
    if (!Number.isSafeInteger(size) || size < 0 || !revision) {
      throw fail("workspace", "文件大小或版本无效");
    }
    async function* chunks() {
      let chunk = first;
      let offset = 0;
      let percent = -1;
      for (;;) {
        checkActive();
        const base64 = chunk.data_base64;
        const padding = base64.endsWith("==") ? 2 : base64.endsWith("=") ? 1 : 0;
        const count = (base64.length / 4) * 3 - padding;
        if (
          chunk.offset !== offset ||
          chunk.size !== size ||
          chunk.revision !== revision ||
          !isCanonicalBase64(base64) ||
          base64.length > BASE64_CHUNK_CHARS ||
          offset + count > size ||
          (count === 0 && offset !== size)
        ) {
          throw fail("workspace", "文件分片不完整，请重新下载");
        }
        if (count > 0) yield base64;
        checkActive();
        offset += count;
        const nextPercent = size === 0 ? 100 : Math.floor((offset / size) * 100);
        if (nextPercent !== percent) {
          percent = nextPercent;
          useMesh.setState((state) => ({
            toasts: state.toasts.map((item) =>
              item.id === toastId ? { ...item, text: `下载 ${file_name} · ${percent}%` } : item,
            ),
          }));
        }
        if (offset === size) return;
        chunk = await read(offset, revision);
      }
    }
    checkActive();
    savingNative = true;
    await saveChunks(
      { fileName: file_name, mimeType: mime_type, chunks: chunks(), signal },
      signal,
      isCurrent,
      () => userCanceled,
    );
  } catch (err) {
    if (!isCurrentEpochAndHub()) return;
    if (signal.aborted) {
      toast("已取消下载", "monitor");
    } else {
      toast("下载失败", "alert", errorLine(err), "error");
    }
  } finally {
    stopWatchingHub();
    stopWatchingEpoch();
    if (activeDownloads.get(key) === controller) activeDownloads.delete(key);
    dismissToast(toastId);
  }
}
