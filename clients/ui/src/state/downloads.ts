// 保存到当前 Link 的下载目录。Hub 文件始终按原始字节传输，预览仅用于显示。

import type { SaveFileInput } from "../bridge/interface";
import type { Command, FileChunk, WebDownloadInfo } from "../protocol";
import { currentHubEpoch, invoke, isHubEpoch, saveNativeFile } from "./connection";
import { errorLine, fail, reportError, unexpected } from "./errors";
import { dismissToast, toast, useMesh } from "./store";

const BASE64_CHUNK_CHARS = 512 * 1024;
const activeDownloads = new Map<string, AbortController>();

function base64ToBytes(base64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

async function saveChunks(input: SaveFileInput): Promise<void> {
  const saved = await saveNativeFile(input);
  if (saved !== null) {
    toast(`已保存到「下载」：${saved}`, "check");
    return;
  }

  // 纯浏览器开发模式使用浏览器的本地下载。
  const parts: BlobPart[] = [];
  for await (const chunk of input.chunks) parts.push(base64ToBytes(chunk));
  const url = URL.createObjectURL(new Blob(parts, { type: input.mimeType }));
  const link = document.createElement("a");
  link.href = url;
  link.download = input.fileName;
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/** 保存已经在界面内存中的图片等小文件。 */
export async function downloadFile(input: {
  fileName: string;
  mimeType: string;
  base64?: string;
  text?: string;
}): Promise<void> {
  const { fileName, mimeType, base64, text } = input;
  async function* chunks() {
    if (base64 !== undefined) {
      const clean = base64.replace(/\s+/g, "");
      for (let offset = 0; offset < clean.length; offset += BASE64_CHUNK_CHARS) {
        yield clean.slice(offset, offset + BASE64_CHUNK_CHARS);
      }
      return;
    }
    const bytes = new TextEncoder().encode(text ?? "");
    const step = 24 * 1024;
    for (let offset = 0; offset < bytes.length; offset += step) {
      yield btoa(String.fromCharCode(...bytes.subarray(offset, offset + step)));
    }
  }
  try {
    await saveChunks({ fileName, mimeType, chunks: chunks() });
  } catch (err) {
    reportError(err);
  }
}

type ChunkCommand = Extract<Command, { type: "workspace_read_file_chunk" | "web_download_read" }>;
type DownloadSource =
  | Omit<Extract<ChunkCommand, { type: "workspace_read_file_chunk" }>, "offset" | "revision">
  | Omit<Extract<ChunkCommand, { type: "web_download_read" }>, "offset" | "revision">;

function waitForChunk(command: ChunkCommand, signal: AbortSignal): Promise<FileChunk> {
  return new Promise((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    signal.addEventListener("abort", onAbort, { once: true });
    void invoke(command)
      .then((reply) => {
        if (reply.type !== "file_chunk") throw unexpected(reply);
        resolve(reply);
      })
      .catch(reject)
      .finally(() => signal.removeEventListener("abort", onAbort));
  });
}

async function downloadFromHub(source: DownloadSource, title: string): Promise<void> {
  const epoch = currentHubEpoch();
  const key = JSON.stringify([epoch, source]);
  if (activeDownloads.has(key)) return;
  const controller = new AbortController();
  const { signal } = controller;
  activeDownloads.set(key, controller);
  const stopWatching = useMesh.subscribe((state, prev) => {
    if (state.hubId !== prev.hubId) controller.abort();
  });
  const toastId = toast(`准备下载 ${title}`, "monitor", "", "info", {
    label: "取消下载",
    onClick: () => controller.abort(),
  });
  const checkActive = () => {
    if (!isHubEpoch(epoch)) controller.abort();
    signal.throwIfAborted();
  };
  const read = (offset: number, revision: string | null) => {
    checkActive();
    return waitForChunk({ ...source, offset, revision }, signal);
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
          base64.length % 4 !== 0 ||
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
    await saveChunks({ fileName: file_name, mimeType: mime_type, chunks: chunks() });
  } catch (err) {
    if (signal.aborted) {
      toast("已取消下载", "monitor");
    } else {
      toast("下载失败", "alert", errorLine(err), "error");
    }
  } finally {
    stopWatching();
    activeDownloads.delete(key);
    dismissToast(toastId);
  }
}

export function downloadWorkspaceFile(sessionId: string, path: string, fileName: string) {
  return downloadFromHub(
    { type: "workspace_read_file_chunk", session_id: sessionId, path },
    fileName,
  );
}

export function downloadWebFile(sessionId: string, download: WebDownloadInfo) {
  return downloadFromHub(
    { type: "web_download_read", session_id: sessionId, download_id: download.id },
    download.file_name,
  );
}
