// 错误码到界面文案：Hub、连接层与原生壳只返回错误码，提示文案统一在这里编写。

import type { ErrorCode, ErrorPayload, Reply } from "../protocol";
import { toast } from "./store";

const TEXT: Record<ErrorCode, string> = {
  unauthorized: "本 Link 的凭证已失效，请重新配对",
  forbidden: "本 Link 没有权限执行此操作",
  protocol_mismatch: "Hub 与本 Link 版本不一致，请把两端更新到同一版本",
  unsupported: "当前 Hub 版本不支持该操作，请更新 Hub",
  pairing_code_invalid: "配对码无效或已被使用",
  pairing_code_expired: "配对码已过期，请重新生成",
  pairing_code_limit: "待使用的配对码太多，请稍后再生成",
  last_admin: "最后一个管理员 Link 不能降级或被踢下线",
  not_found: "内容不存在或已被删除",
  session_archived: "会话已归档",
  session_busy: "会话正在生成，请稍后再试",
  session_idle: "当前没有正在生成的回答",
  path_not_found: "目录或文件不存在",
  provider_unavailable: "Agent 暂时不可用",
  turn_failed: "本轮执行失败",
  agent_connection: "Agent 的 API 连接中断",
  agent_exited: "Agent 进程意外退出",
  invalid_input: "输入内容无效",
  storage: "Hub 数据读写失败",
  workspace: "Hub 工作区操作失败",
  file_access_denied: "文件预览受限",
  browser_connection: "网页连接失败",
  hub_not_found: "本 Link 没有保存该 Hub",
  disconnected: "Hub 未连接",
  timeout: "请求超时",
  transport: "无法连接 Hub",
  hub_key_mismatch: "Hub 公钥指纹与配对记录不匹配，请确认安全后重新配对",
  hub_store: "Hub 列表读写失败",
  local_hub_start_failed: "Hub 启动失败",
  unknown: "操作失败",
};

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
    Object.hasOwn(TEXT, value.code) &&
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
  return TEXT[toError(err).code];
}

/** 文案后附原始说明（对话流里的错误直接展示，不需要展开）。 */
export function errorLine(err: unknown): string {
  const error = toError(err);
  return error.detail ? `${TEXT[error.code]}：${error.detail}` : TEXT[error.code];
}

/** 弹出错误提示（独立错误视觉样式），有原始说明时可展开查看。 */
export function alertError(err: unknown) {
  const error = toError(err);
  toast(TEXT[error.code], "alert", error.detail, "error");
}

/** 同 `alertError`，但当前 Hub 的连接类错误静默（已体现在横幅与侧栏状态里）。 */
export function reportError(err: unknown) {
  if (!SILENT.has(toError(err).code)) alertError(err);
}
