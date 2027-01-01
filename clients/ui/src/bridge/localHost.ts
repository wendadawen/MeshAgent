// 本地宿主 IPC 公共辅助（Electron 与 Tauri 桥共用）：统一标准化 localHostError，防止被 Hub SILENT 吞错或误报 Hub 故障。

import { ERROR_MESSAGES, type ErrorCode } from "../protocol";
import { localHostError, type LocalHostErrorPayload } from "./interface";

const VALID_ERROR_CODES = new Set<string>(Object.keys(ERROR_MESSAGES));

export function wrapLocalHostError(err: unknown, fallbackMessage: string): LocalHostErrorPayload {
  if (err instanceof Error) {
    return localHostError(err.message, fallbackMessage, "unknown");
  }
  if (typeof err === "object" && err !== null) {
    const rec = err as Record<string, unknown>;
    if (
      rec.localHost === true &&
      typeof rec.code === "string" &&
      VALID_ERROR_CODES.has(rec.code) &&
      typeof rec.detail === "string"
    ) {
      return rec as unknown as LocalHostErrorPayload;
    }
    const rawCode =
      typeof rec.code === "string" && VALID_ERROR_CODES.has(rec.code)
        ? (rec.code as ErrorCode)
        : "unknown";
    const detail =
      typeof rec.detail === "string" && rec.detail.trim()
        ? rec.detail
        : typeof rec.message === "string" && rec.message.trim()
          ? rec.message
          : "";
    return localHostError(detail, fallbackMessage, rawCode);
  }
  const detail = typeof err === "string" ? err : String(err ?? "");
  return localHostError(detail, fallbackMessage, "unknown");
}

export function invokeLocal<T>(promise: Promise<T>, fallbackMessage: string): Promise<T> {
  return promise.catch((err: unknown) => {
    throw wrapLocalHostError(err, fallbackMessage);
  });
}
