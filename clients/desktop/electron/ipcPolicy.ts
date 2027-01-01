// Electron 主窗口来源校验与 IPC 桌面核心 RPC 方法白名单（纯策略模块，零运行时 Electron 依赖，对齐 clients/ui/src/bridge/electron.ts）。

import type { BrowserWindow, IpcMainEvent, IpcMainInvokeEvent } from "electron";

export const APP_SCHEME = "meshagent";

/** 仅允许渲染进程经 `mesh:core-invoke` 调用的前端公开 RPC 方法（显式排除宿主内部回调）。 */
export const ALLOWED_CORE_RPC_METHODS: ReadonlySet<string> = new Set([
  "mesh_list_hubs",
  "mesh_pair_hub",
  "mesh_pair_local_hub",
  "mesh_remove_hub",
  "mesh_update_hub_network",
  "mesh_connect",
  "mesh_disconnect",
  "mesh_hub_state",
  "mesh_diagnose_hub_network",
  "mesh_send_command",
  "mesh_local_hub_status",
  "mesh_start_local_hub",
  "mesh_notify",
  "mesh_dismiss_session_notifications",
  "mesh_take_pending_notification",
  "mesh_open_external",
  "mesh_open_local_path",
  "mesh_open_workspace_editor",
  "mesh_register_html_preview",
  "mesh_revoke_html_preview",
  "mesh_begin_save_file",
  "mesh_write_save_file_chunk",
  "mesh_finish_save_file",
  "mesh_abort_save_file",
  "mesh_update_state",
  "mesh_update_check",
  "mesh_update_install",
  "mesh_update_cancel_deferred",
  "mesh_update_config",
  "mesh_set_update_config",
]);

export function hasCtrlOrOuterWs(raw: string): boolean {
  if (!raw || raw !== raw.trim()) return true;
  for (let i = 0; i < raw.length; i += 1) {
    const c = raw.charCodeAt(i);
    if (c <= 0x20 || c === 0x7f) return true;
  }
  return false;
}

/** 校验主窗口顶层导航目标（严格禁止跳转到 meshpreview:// 或任意外部来源）。 */
export function isAllowedMainUrl(raw: string, devUrl: string | null): boolean {
  if (!raw || hasCtrlOrOuterWs(raw)) return false;
  if (raw === "about:blank") return true;
  try {
    const parsed = new URL(raw);
    if (parsed.username || parsed.password) return false;
    if (
      parsed.protocol === `${APP_SCHEME}:` &&
      parsed.hostname === "app" &&
      !parsed.port
    ) {
      return true;
    }
    if (devUrl) {
      const devParsed = new URL(devUrl);
      if (parsed.origin === devParsed.origin) return true;
    }
  } catch {
    return false;
  }
  return false;
}

/** 严格校验 IPC 调用方必须为主窗口顶层主框架且来源匹配主应用协议（或开发态 devUrl）。 */
export function isTrustedMainIpcSender(
  event: IpcMainInvokeEvent | IpcMainEvent,
  mainWindow: BrowserWindow | null,
  devUrl: string | null,
): boolean {
  if (!mainWindow || mainWindow.isDestroyed()) return false;
  const wc = mainWindow.webContents;
  if (wc.isDestroyed() || event.sender !== wc) return false;
  const senderFrame = event.senderFrame;
  if (!senderFrame || senderFrame !== wc.mainFrame) return false;
  if (!senderFrame.url || senderFrame.url === "about:blank") return false;
  return isAllowedMainUrl(senderFrame.url, devUrl);
}

export function isAllowedCoreRpcMethod(method: unknown): method is string {
  return typeof method === "string" && ALLOWED_CORE_RPC_METHODS.has(method);
}
