// Electron 桌面端原生通信桥：对接 preload 暴露的 window.__MESH_ELECTRON__ 并挂载原生 Chromium 浏览器控制面。

import { ERROR_MESSAGES, type Command, type ErrorCode, type Reply } from "../protocol";
import {
  localHostError,
  registerHostResume,
  type BridgeEvent,
  type ClientBridge,
  type DesktopBrowserBridge,
  type HostResumeInfo,
  type HtmlPreviewHandle,
  type HubConnectionState,
  type HubEntry,
  type HubNetworkDiagnostics,
  type HubNetworkPatch,
  type LocalHostErrorPayload,
  type LocalHubStatus,
  type NotifySyncPrefs,
  type NotifyTarget,
  type SaveFileInput,
  type SetUpdateConfigInput,
  type UpdateConfig,
  type UpdateState,
} from "./interface";

interface ElectronHostApi {
  readonly platform: "macos" | "windows" | "linux";
  invoke(method: string, params?: Record<string, unknown>): Promise<unknown>;
  onBridgeEvent(listener: (event: unknown) => void): () => void;
  onHostResume(listener: (info?: HostResumeInfo) => void): () => void;
  window: {
    isFullScreen(): Promise<boolean>;
    onFullScreenChange(listener: (fullscreen: boolean) => void): () => void;
  };
  browser: DesktopBrowserBridge;
}

declare global {
  interface Window {
    __MESH_ELECTRON__?: ElectronHostApi;
  }
}

const VALID_ERROR_CODES = new Set<string>(Object.keys(ERROR_MESSAGES));

/** 将本地宿主 Electron IPC 抛出的错误标准化为 localHostError，与 tauri.ts 口径一致。 */
function wrapLocalHostError(err: unknown, fallbackMessage: string): LocalHostErrorPayload {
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

function invokeLocal<T>(promise: Promise<T>, fallbackMessage: string): Promise<T> {
  return promise.catch((err: unknown) => {
    throw wrapLocalHostError(err, fallbackMessage);
  });
}

function isBridgeEvent(value: unknown): value is BridgeEvent {
  return typeof value === "object" && value !== null && "kind" in value;
}

let hostResumeRefs = 0;
let offHostResumeIpc: (() => void) | null = null;
const dispatchHostResume = (info?: HostResumeInfo) => {
  window.dispatchEvent(
    info?.nativeWoke
      ? new CustomEvent("mesh-host-resume", { detail: { nativeWoke: true } })
      : new Event("mesh-host-resume"),
  );
};

export function createElectronBridge(): ClientBridge {
  const host = window.__MESH_ELECTRON__;
  if (!host) {
    throw localHostError("未检测到 Electron 宿主桥", "宿主环境未就绪");
  }

  const call = <T>(method: string, params?: Record<string, unknown>): Promise<T> =>
    host.invoke(method, params) as Promise<T>;

  const callLocal = <T>(
    method: string,
    params: Record<string, unknown> | undefined,
    fallbackMessage: string,
  ): Promise<T> => invokeLocal(call<T>(method, params), fallbackMessage);

  const saveDesktopFile = async (input: SaveFileInput): Promise<string> => {
    const { signal } = input;
    signal?.throwIfAborted();
    const token = await callLocal<number>(
      "mesh_begin_save_file",
      { fileName: input.fileName },
      "保存文件失败",
    );
    try {
      signal?.throwIfAborted();
      for await (const base64 of input.chunks) {
        signal?.throwIfAborted();
        await callLocal("mesh_write_save_file_chunk", { token, base64 }, "保存文件失败");
        signal?.throwIfAborted();
      }
      signal?.throwIfAborted();
      const saved = await callLocal<string>("mesh_finish_save_file", { token }, "保存文件失败");
      return saved;
    } catch (err) {
      await call("mesh_abort_save_file", { token }).catch(() => undefined);
      if (signal?.aborted) throw err;
      throw wrapLocalHostError(err, "保存文件失败");
    }
  };

  return {
    capabilities: {
      platform: host.platform,
      canStartLocalHub: true,
      canNativeNotify: true,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: host.platform === "macos",
      canScanQr: false,
      hasHardwareKeyboard: true,
      canNativeBrowser: true,
    },
    browser: host.browser,
    listHubs: () => call<HubEntry[]>("mesh_list_hubs"),
    pairHub: (code: string) => call<HubEntry>("mesh_pair_hub", { code }),
    pairLocalHub: () => callLocal<HubEntry>("mesh_pair_local_hub", undefined, "连接本机 Hub 失败"),
    removeHub: (hubId: string) => call<void>("mesh_remove_hub", { hubId }),
    updateHubNetwork: (hubId: string, patch: HubNetworkPatch) =>
      callLocal<HubEntry>("mesh_update_hub_network", { hubId, patch }, "更新 Hub 网络配置失败"),
    connect: (hubId: string) => call<void>("mesh_connect", { hubId }),
    disconnect: (hubId: string) => call<void>("mesh_disconnect", { hubId }),
    getHubState: (hubId: string) => call<HubConnectionState>("mesh_hub_state", { hubId }),
    diagnoseHubNetwork: (hubId: string) =>
      callLocal<HubNetworkDiagnostics>("mesh_diagnose_hub_network", { hubId }, "网络连接诊断失败"),
    invoke: (hubId: string, command: Command) =>
      call<Reply>("mesh_send_command", { hubId, command }),
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      return host.onBridgeEvent((raw) => {
        if (!isBridgeEvent(raw)) return;
        try {
          listener(raw);
        } catch (err) {
          console.error("[MeshAgent] 桥接事件监听器异常", err);
        }
      });
    },
    onBackRequest: () => () => undefined,
    onHostResume(handler: (info?: HostResumeInfo) => void): () => void {
      if (hostResumeRefs === 0) {
        offHostResumeIpc = host.onHostResume(dispatchHostResume);
      }
      hostResumeRefs += 1;
      const offDom = registerHostResume(handler);
      let disposed = false;
      return () => {
        if (disposed) return;
        disposed = true;
        offDom();
        hostResumeRefs = Math.max(0, hostResumeRefs - 1);
        if (hostResumeRefs === 0 && offHostResumeIpc) {
          const off = offHostResumeIpc;
          offHostResumeIpc = null;
          off();
        }
      };
    },
    isFullScreen: () => host.window.isFullScreen(),
    onFullScreenChange: (listener: (fullscreen: boolean) => void) =>
      host.window.onFullScreenChange(listener),
    localHubStatus: () => call<LocalHubStatus>("mesh_local_hub_status"),
    startLocalHub: () => callLocal<void>("mesh_start_local_hub", undefined, "无法启动本机 Hub"),
    notify: (title: string, body: string, target?: NotifyTarget) =>
      call<void>("mesh_notify", target ? { title, body, target } : { title, body }),
    takePendingNotification: () => call<NotifyTarget | null>("mesh_take_pending_notification"),
    syncNotifyPrefs: (_prefs: NotifySyncPrefs) => Promise.resolve(),
    dismissSessionNotifications: (hubId: string, sessionId: string) =>
      call<void>("mesh_dismiss_session_notifications", { hubId, sessionId }),
    isIgnoringBatteryOptimizations: () => Promise.resolve(true),
    requestIgnoreBatteryOptimizations: () => Promise.resolve(),
    requestCamera: () => Promise.resolve(true),
    openExternal: (url: string) =>
      callLocal<void>("mesh_open_external", { url }, "无法打开外部链接"),
    openLocalPath: (path: string) =>
      callLocal<void>("mesh_open_local_path", { path }, "无法打开本地路径"),
    openWorkspaceEditor: (hubId: string, sessionId: string, filePath?: string, line?: number) =>
      callLocal<void>(
        "mesh_open_workspace_editor",
        {
          hubId,
          sessionId,
          filePath,
          ...(typeof line === "number" && Number.isInteger(line) && line > 0 && line <= 0xffff_ffff
            ? { line }
            : {}),
        },
        "无法打开编辑器",
      ),
    saveFile: saveDesktopFile,
    registerHtmlPreview: (html: string) =>
      callLocal<HtmlPreviewHandle>("mesh_register_html_preview", { html }, "创建本地预览失败"),
    revokeHtmlPreview: (id: string) => call<void>("mesh_revoke_html_preview", { id }),
    getUpdateState: () =>
      callLocal<UpdateState>("mesh_update_state", undefined, "读取更新状态失败"),
    checkUpdate: () => callLocal<UpdateState>("mesh_update_check", undefined, "检查更新失败"),
    installUpdate: (options) =>
      callLocal<string | void>(
        "mesh_update_install",
        options ? { ...options } : undefined,
        "下载安装更新失败",
      ),
    cancelDeferredUpdate: () =>
      callLocal<void>("mesh_update_cancel_deferred", undefined, "取消预约更新失败"),
    getUpdateConfig: () =>
      callLocal<UpdateConfig>("mesh_update_config", undefined, "读取更新配置失败"),
    setUpdateConfig: (input: SetUpdateConfigInput) =>
      callLocal<UpdateConfig>("mesh_set_update_config", { input }, "保存更新配置失败"),
  };
}
