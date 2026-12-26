// 错误码到界面文案：统一复用 crates/protocol 自动生成的 ERROR_MESSAGES 单一真源。

import type { LocalHostErrorPayload } from "../bridge/interface";
import { ERROR_MESSAGES, type ErrorCode, type ErrorPayload, type Reply } from "../protocol";
import { toast, useMesh } from "./store";

/** 当前 Hub 的连接类错误（含 Hub 拒绝连接的原因）只体现在横幅与侧栏状态里，不弹提示。 */
const SILENT: ReadonlySet<ErrorCode> = new Set([
  "disconnected",
  "timeout",
  "transport",
  "protocol_mismatch",
  "unauthorized",
]);

function isErrorPayload(value: unknown): value is ErrorPayload {
  if (typeof value !== "object" || value === null || !("code" in value) || !("detail" in value))
    return false;
  return (
    typeof value.code === "string" &&
    Object.hasOwn(ERROR_MESSAGES, value.code) &&
    typeof value.detail === "string"
  );
}

function isLocalHostError(value: unknown): value is LocalHostErrorPayload {
  return (
    isErrorPayload(value) &&
    "localHost" in value &&
    (value as { localHost?: unknown }).localHost === true
  );
}

/** 构造一个可抛出的错误载荷（与通信桥拒绝时的形状一致）。 */
export function fail(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

/** Hub 返回了与指令不对应的结果。 */
export function unexpected(reply: Reply | null | undefined): ErrorPayload {
  const kind = reply && typeof reply === "object" && "type" in reply ? reply.type : String(reply);
  return fail("unknown", `意外的返回：${kind}`);
}

function formatUnknownErrorDetail(err: unknown): string {
  if (err instanceof Error) return err.message;
  if (typeof err === "string") return err;
  if (typeof err === "object" && err !== null) {
    const rec = err as Record<string, unknown>;
    const detail = typeof rec.detail === "string" ? rec.detail.trim() : "";
    const message = typeof rec.message === "string" ? rec.message.trim() : "";
    const code = typeof rec.code === "string" ? rec.code.trim() : "";
    if (detail)
      return code && !Object.hasOwn(ERROR_MESSAGES, code) ? `${detail} (${code})` : detail;
    if (message) return message;
    if (code) return code;
    try {
      const json = JSON.stringify(err);
      return !json || json === "{}" ? "" : json;
    } catch {
      return "未知错误";
    }
  }
  return err == null ? "" : String(err);
}

/** 把任意异常归一为错误载荷；保留已知协议错误码即使 detail 缺失或非字符串。 */
export function toError(err: unknown): ErrorPayload {
  if (isErrorPayload(err)) return err;
  if (
    typeof err === "object" &&
    err !== null &&
    "code" in err &&
    typeof err.code === "string" &&
    Object.hasOwn(ERROR_MESSAGES, err.code)
  ) {
    const rawDetail = "detail" in err ? err.detail : "";
    return fail(err.code as ErrorCode, typeof rawDetail === "string" ? rawDetail : "");
  }
  return fail("unknown", formatUnknownErrorDetail(err));
}

export function errorText(err: unknown): string {
  if (isLocalHostError(err) && typeof err.message === "string" && err.message.trim()) {
    return err.message.trim();
  }
  return ERROR_MESSAGES[toError(err).code] ?? ERROR_MESSAGES.unknown;
}

/** 文案后附原始说明（对话流里的错误直接展示，不需要展开）。 */
export function errorLine(err: unknown): string {
  const error = toError(err);
  const title = errorText(err);
  return error.detail ? `${title}：${error.detail}` : title;
}

/** 弹出错误提示（独立错误视觉样式），有原始说明时可展开查看。 */
export function alertError(err: unknown) {
  const error = toError(err);
  toast(errorText(err), "alert", error.detail, "error");
}

/** 同 `alertError`，但当前 Hub 的连接类错误静默（本地宿主桥接错误一律如实提示，不走 Hub 断线静默）。 */
export function reportError(err: unknown) {
  if (isLocalHostError(err) || !SILENT.has(toError(err).code)) alertError(err);
}

/** 显式用户操作失败提示：在线态横幅已隐藏时即使命中连接类 SILENT 错误码也须如实弹 Toast 反馈。 */
export function reportActionError(err: unknown) {
  if (useMesh.getState().connection.state === "connected") alertError(err);
  else reportError(err);
}
