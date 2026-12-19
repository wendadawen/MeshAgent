// 错误码到界面文案：统一复用 crates/protocol 自动生成的 ERROR_MESSAGES 单一真源。

import { ERROR_MESSAGES, type ErrorCode, type ErrorPayload, type Reply } from "../protocol";
import { toast } from "./store";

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

/** 构造一个可抛出的错误载荷（与通信桥拒绝时的形状一致）。 */
export function fail(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

/** Hub 返回了与指令不对应的结果。 */
export function unexpected(reply: Reply): ErrorPayload {
  return fail("unknown", `意外的返回：${reply.type}`);
}

/** 把任意异常归一为错误载荷；非协议错误按不认识的错误处理，原始信息放进 detail。 */
export function toError(err: unknown): ErrorPayload {
  if (isErrorPayload(err)) return err;
  return fail("unknown", err instanceof Error ? err.message : String(err));
}

export function errorText(err: unknown): string {
  return ERROR_MESSAGES[toError(err).code];
}

/** 文案后附原始说明（对话流里的错误直接展示，不需要展开）。 */
export function errorLine(err: unknown): string {
  const error = toError(err);
  return error.detail
    ? `${ERROR_MESSAGES[error.code]}：${error.detail}`
    : ERROR_MESSAGES[error.code];
}

/** 弹出错误提示（独立错误视觉样式），有原始说明时可展开查看。 */
export function alertError(err: unknown) {
  const error = toError(err);
  toast(ERROR_MESSAGES[error.code], "alert", error.detail, "error");
}

/** 同 `alertError`，但当前 Hub 的连接类错误静默（已体现在横幅与侧栏状态里）。 */
export function reportError(err: unknown) {
  if (!SILENT.has(toError(err).code)) alertError(err);
}
