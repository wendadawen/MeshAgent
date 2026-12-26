// 错误码到界面文案：统一复用 crates/protocol 自动生成的 ERROR_MESSAGES 单一真源。

import type { LocalHostErrorPayload } from "../bridge/interface";
import { sliceUtf16Safe } from "../lib/format";
import { ERROR_MESSAGES, type ErrorCode, type ErrorPayload, type Reply } from "../protocol";
import { toast, useMesh } from "./store";

const MAX_ERROR_DETAIL_CHARS = 2000;

/** 当前 Hub 的连接类错误（含 Hub 拒绝连接的原因）只体现在横幅与侧栏状态里，不弹提示。 */
const SILENT: ReadonlySet<ErrorCode> = new Set([
  "disconnected",
  "timeout",
  "transport",
  "protocol_mismatch",
  "unauthorized",
]);

function readProp(target: object, key: string): unknown {
  try {
    return (target as Record<string, unknown>)[key];
  } catch {
    return undefined;
  }
}

function readStringProp(target: object, key: string): string | null {
  const val = readProp(target, key);
  return typeof val === "string" ? val : null;
}

function truncateDetail(text: string): string {
  return text.length > MAX_ERROR_DETAIL_CHARS
    ? `${sliceUtf16Safe(text, MAX_ERROR_DETAIL_CHARS)}…`
    : text;
}

function isKnownErrorCode(code: string | null): code is ErrorCode {
  return code !== null && Object.hasOwn(ERROR_MESSAGES, code);
}

function isErrorPayload(value: unknown): value is ErrorPayload {
  if (typeof value !== "object" || value === null) return false;
  const code = readStringProp(value, "code");
  const detail = readProp(value, "detail");
  return isKnownErrorCode(code) && typeof detail === "string";
}

function isLocalHostError(value: unknown): value is LocalHostErrorPayload {
  return typeof value === "object" && value !== null && readProp(value, "localHost") === true;
}

/** 构造一个可抛出的错误载荷（与通信桥拒绝时的形状一致）。 */
export function fail(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

/** Hub 返回了与指令不对应的结果。 */
export function unexpected(reply: Reply | null | undefined): ErrorPayload {
  const kind =
    reply && typeof reply === "object"
      ? (readStringProp(reply, "type") ?? "unknown")
      : String(reply);
  return fail("unknown", `意外的返回：${kind}`);
}

function formatUnknownErrorDetail(err: unknown): string {
  if (typeof err === "string") return truncateDetail(err);
  if (typeof err === "object" && err !== null) {
    try {
      if (err instanceof Error) {
        const msg = readStringProp(err, "message");
        if (msg !== null) return truncateDetail(msg);
        return truncateDetail(readStringProp(err, "name") ?? "");
      }
    } catch {
      // instanceof / Symbol.hasInstance 可能抛错，继续走通用对象分支
    }
    const detail = readStringProp(err, "detail")?.trim() ?? "";
    const message = readStringProp(err, "message")?.trim() ?? "";
    const code = readStringProp(err, "code")?.trim() ?? "";
    if (detail) {
      return truncateDetail(
        code && !Object.hasOwn(ERROR_MESSAGES, code) ? `${detail} (${code})` : detail,
      );
    }
    if (message) return truncateDetail(message);
    if (code) return truncateDetail(code);
    try {
      const json = JSON.stringify(err);
      return !json || json === "{}" ? "" : truncateDetail(json);
    } catch {
      return "未知错误";
    }
  }
  return err == null ? "" : truncateDetail(String(err));
}

/** 把任意异常归一为错误载荷；保留已知协议错误码即使 detail 缺失或非字符串，并防护抛错 getter 与超长详情。 */
export function toError(err: unknown): ErrorPayload {
  if (isErrorPayload(err)) {
    const truncated = truncateDetail(err.detail);
    return truncated === err.detail ? err : fail(err.code, truncated);
  }
  if (typeof err === "object" && err !== null) {
    const code = readStringProp(err, "code");
    if (isKnownErrorCode(code)) {
      const rawDetail = readStringProp(err, "detail") ?? "";
      return fail(code, truncateDetail(rawDetail));
    }
  }
  return fail("unknown", formatUnknownErrorDetail(err));
}

export function errorText(err: unknown): string {
  if (isLocalHostError(err)) {
    const msg = readStringProp(err, "message")?.trim();
    if (msg) return truncateDetail(msg);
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
