// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector 与 crates/updater）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { parseSafeHttpUrl } from "../lib/format";
import { ERROR_MESSAGES, type Command, type ErrorCode, type Reply } from "../protocol";
import {
  copyAndroidText,
  createAndroidKeepAliveTracker,
  getAndroidDeviceModel,
  hasAndroidBridge,
  installAndroidLocalApk,
  isAndroidIgnoringBatteryOptimizations,
  openAndroidExternal,
  registerAndroidBackHandler,
  requestAndroidCamera,
  requestAndroidIgnoreBatteryOptimizations,
  saveAndroidFile,
  setAndroidSystemTheme,
} from "./androidNative";
import {
  BRIDGE_EVENT_CHANNEL,
  localHostError,
  registerHostResume,
  type BridgeEvent,
  type ClientBridge,
  type HostPlatform,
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

function detectHostPlatform(): HostPlatform {
  if (hasAndroidBridge()) return "android";
  const ua = navigator.userAgent;
  if (/android/i.test(ua)) return "android";
  if (/iphone|ipad|ipod/i.test(ua)) return "ios";
  if (/macintosh|mac os x/i.test(ua)) {
    if (typeof navigator.maxTouchPoints === "number" && navigator.maxTouchPoints > 1) {
      return "ios";
    }
    return "macos";
  }
  if (/windows/i.test(ua)) return "windows";
  if (/linux/i.test(ua)) return "linux";
  return "web";
}

const VALID_ERROR_CODES = new Set<string>(Object.keys(ERROR_MESSAGES));

/** 将纯本地宿主 Tauri 命令抛出的错误统一包装为 localHostError，防止被 Hub SILENT 吞错或误报 Hub 故障。 */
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

async function saveDesktopFile(input: SaveFileInput): Promise<string> {
  const { signal } = input;
  signal?.throwIfAborted();
  const token = await invokeLocal(
    invoke<number>("mesh_begin_save_file", { fileName: input.fileName }),
    "保存文件失败",
  );
  try {
    signal?.throwIfAborted();
    for await (const base64 of input.chunks) {
      signal?.throwIfAborted();
      await invokeLocal(invoke("mesh_write_save_file_chunk", { token, base64 }), "保存文件失败");
      signal?.throwIfAborted();
    }
    signal?.throwIfAborted();
    const saved = await invokeLocal(
      invoke<string>("mesh_finish_save_file", { token }),
      "保存文件失败",
    );
    return saved;
  } catch (err) {
    await invoke("mesh_abort_save_file", { token }).catch(() => undefined);
    if (signal?.aborted) throw err;
    throw wrapLocalHostError(err, "保存文件失败");
  }
}

export function createTauriBridge(): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  let sharedUnlisten: (() => void) | null = null;
  let sharedListenPromise: Promise<void> | null = null;
  let lastListenError: LocalHostErrorPayload | null = null;
  let listenGen = 0;
  let reconcileSeq = 0;
  let initialKeepAliveReconciled = false;
  const ensureSharedListener = () => {
    if (sharedListenPromise || sharedUnlisten) return;
    const gen = ++listenGen;
    lastListenError = null;
    const ready = listen<BridgeEvent>(BRIDGE_EVENT_CHANNEL, (event) => {
      if (gen !== listenGen || listeners.size === 0) return;
      if (event.payload.kind === "stream_lagged") {
        void reconcileKeepAlive();
      } else if (event.payload.kind === "state_changed") {
        bumpHubStateRev(event.payload.hubId);
        keepAlive.onState(event.payload.hubId, event.payload.connection);
      }
      for (const fn of [...listeners]) {
        if (!listeners.has(fn)) continue;
        try {
          fn(event.payload);
        } catch (err) {
          console.error("[MeshAgent] 桥接事件监听器异常", err);
        }
      }
    })
      .then((unlistenFn) => {
        if (gen === listenGen && listeners.size > 0) {
          sharedUnlisten = unlistenFn;
          sharedListenPromise = null;
          lastListenError = null;
          if (!initialKeepAliveReconciled) {
            void reconcileKeepAlive();
          }
        } else {
          if (gen === listenGen) sharedListenPromise = null;
          unlistenFn();
        }
      })
      .catch((err) => {
        // 监听注册失败时记录错误，阻断本次就绪放行并允许下次 awaitListenerReady 主动重试。
        if (gen === listenGen) {
          sharedListenPromise = null;
          lastListenError = wrapLocalHostError(err, "订阅客户端事件失败");
        }
        console.error("[MeshAgent] 桥接事件监听注册失败", err);
      });
    sharedListenPromise = ready;
  };
  const awaitListenerReady = async (): Promise<void> => {
    if (listeners.size > 0 && !sharedUnlisten && !sharedListenPromise) {
      ensureSharedListener();
    }
    while (sharedListenPromise) {
      const pending = sharedListenPromise;
      await pending;
      if (pending === sharedListenPromise) break;
    }
    if (lastListenError && listeners.size > 0 && !sharedUnlisten) {
      throw lastListenError;
    }
  };
  const platform = detectHostPlatform();
  const isMobile = platform === "android" || platform === "ios";
  const keepAlive = createAndroidKeepAliveTracker();
  const hubOps = new Map<string, number>();
  const hubStateRevs = new Map<string, number>();
  let opSeq = 0;
  const bumpHubOp = (hubId: string) => {
    const next = ++opSeq;
    hubOps.set(hubId, next);
    return next;
  };
  const bumpHubStateRev = (hubId: string) => {
    const next = (hubStateRevs.get(hubId) ?? 0) + 1;
    hubStateRevs.set(hubId, next);
    return next;
  };
  const isHubConnectionState = (value: unknown): value is HubConnectionState =>
    typeof value === "object" && value !== null && "state" in value;

  const reconcileKeepAlive = async (): Promise<void> => {
    if (!hasAndroidBridge()) return;
    const seq = ++reconcileSeq;
    const startRevs = new Map(hubStateRevs);
    let hubs: HubEntry[];
    try {
      const raw = await invoke<HubEntry[]>("mesh_list_hubs");
      if (!Array.isArray(raw)) return;
      hubs = raw;
    } catch {
      return;
    }
    if (seq !== reconcileSeq) return;
    initialKeepAliveReconciled = true;
    const snapshots = await Promise.all(
      hubs.map(async (entry): Promise<readonly [string, HubConnectionState, number] | null> => {
        const revBefore = hubStateRevs.get(entry.hubId) ?? 0;
        try {
          const state = await invoke<HubConnectionState>("mesh_hub_state", { hubId: entry.hubId });
          if (!isHubConnectionState(state)) return null;
          if ((hubStateRevs.get(entry.hubId) ?? 0) !== revBefore) return null;
          return [entry.hubId, state, revBefore] as const;
        } catch {
          return null;
        }
      }),
    );
    if (seq !== reconcileSeq) return;
    const knownHubIds = new Set(hubs.map((entry) => entry.hubId));
    const skipEvictIds = new Set<string>();
    for (const [id, rev] of hubStateRevs) {
      if (startRevs.get(id) !== rev) skipEvictIds.add(id);
    }
    for (const [id, rev] of startRevs) {
      if ((hubStateRevs.get(id) ?? 0) !== rev) skipEvictIds.add(id);
    }
    const updates = snapshots.flatMap((item) =>
      item && (hubStateRevs.get(item[0]) ?? 0) === item[2] ? [[item[0], item[1]] as const] : [],
    );
    keepAlive.reconcile(updates, knownHubIds, skipEvictIds);
  };

  const dropHubKeepAlive = async (
    hubId: string,
    rpc: () => Promise<unknown>,
    clearOp: boolean,
  ): Promise<void> => {
    const op = bumpHubOp(hubId);
    try {
      await rpc();
      if (hubOps.get(hubId) === op) {
        bumpHubStateRev(hubId);
        keepAlive.removeHub(hubId);
      }
    } finally {
      if (hubOps.get(hubId) === op && clearOp) {
        hubOps.delete(hubId);
      }
    }
  };

  return {
    capabilities: {
      platform,
      canStartLocalHub: !isMobile,
      canNativeNotify: true,
      nativeBackgroundNotify: isMobile,
      canManageBatteryOptimization: hasAndroidBridge(),
      canAutoUpdate: !isMobile || hasAndroidBridge(),
      canScanQr: isMobile,
      hasHardwareKeyboard: !isMobile,
      canNativeBrowser: false,
    },
    listHubs: () => invoke<HubEntry[]>("mesh_list_hubs"),
    async pairHub(code: string): Promise<HubEntry> {
      const deviceName = await getAndroidDeviceModel();
      return invoke<HubEntry>("mesh_pair_hub", deviceName ? { code, deviceName } : { code });
    },
    removeHub: (hubId: string) =>
      dropHubKeepAlive(hubId, () => invoke("mesh_remove_hub", { hubId }), true),
    updateHubNetwork: (hubId, patch: HubNetworkPatch) =>
      invokeLocal(
        invoke<HubEntry>("mesh_update_hub_network", { hubId, patch }),
        "更新 Hub 网络配置失败",
      ),
    async connect(hubId: string): Promise<void> {
      const op = bumpHubOp(hubId);
      bumpHubStateRev(hubId);
      await awaitListenerReady();
      if (hubOps.get(hubId) !== op) return;
      await invoke("mesh_connect", { hubId });
    },
    disconnect: (hubId: string) =>
      dropHubKeepAlive(hubId, () => invoke("mesh_disconnect", { hubId }), false),
    async getHubState(hubId: string): Promise<HubConnectionState> {
      const rev = hubStateRevs.get(hubId) ?? 0;
      const state = await invoke<HubConnectionState>("mesh_hub_state", { hubId });
      if (isHubConnectionState(state) && (hubStateRevs.get(hubId) ?? 0) === rev) {
        keepAlive.onState(hubId, state);
      }
      return state;
    },
    diagnoseHubNetwork: (hubId: string) =>
      invokeLocal(
        invoke<HubNetworkDiagnostics>("mesh_diagnose_hub_network", { hubId }),
        "网络连接诊断失败",
      ),
    invoke: (hubId, command: Command) => invoke<Reply>("mesh_send_command", { hubId, command }),
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      listeners.add(listener);
      ensureSharedListener();
      let unsubscribed = false;
      return () => {
        if (unsubscribed) return;
        unsubscribed = true;
        listeners.delete(listener);
        if (listeners.size === 0) {
          listenGen += 1;
          reconcileSeq += 1;
          initialKeepAliveReconciled = false;
          sharedListenPromise = null;
          lastListenError = null;
          const fn = sharedUnlisten;
          sharedUnlisten = null;
          fn?.();
        }
      };
    },
    onBackRequest: (handler) => registerAndroidBackHandler(handler),
    onHostResume: (handler) => registerHostResume(handler),
    localHubStatus: () =>
      isMobile
        ? Promise.resolve({ supported: false, running: false, pairingCode: null })
        : invoke<LocalHubStatus>("mesh_local_hub_status"),
    startLocalHub: () =>
      isMobile
        ? Promise.reject(localHostError("移动端不支持启动本机 Hub", "无法启动本机 Hub"))
        : invokeLocal(invoke("mesh_start_local_hub"), "无法启动本机 Hub"),
    notify: (title, body, target) =>
      isMobile
        ? Promise.resolve()
        : invoke("mesh_notify", target ? { title, body, target } : { title, body }),
    async takePendingNotification(): Promise<NotifyTarget | null> {
      await awaitListenerReady();
      return invoke<NotifyTarget | null>("mesh_take_pending_notification");
    },
    syncNotifyPrefs: (prefs: NotifySyncPrefs) =>
      isMobile
        ? invoke("mesh_sync_notify_prefs", {
            done: prefs.done,
            failed: prefs.failed,
            approval: prefs.approval,
          })
        : Promise.resolve(),
    syncActiveSession: (target) =>
      isMobile
        ? invoke("mesh_set_active_session", {
            hubId: target?.hubId ?? null,
            sessionId: target?.sessionId ?? null,
          })
        : Promise.resolve(),
    dismissSessionNotifications: (hubId, sessionId) =>
      invoke("mesh_dismiss_session_notifications", { hubId, sessionId }),
    isIgnoringBatteryOptimizations: () => isAndroidIgnoringBatteryOptimizations(),
    async requestIgnoreBatteryOptimizations(): Promise<void> {
      if (!(await requestAndroidIgnoreBatteryOptimizations())) {
        throw localHostError("系统未能打开电池优化设置页", "无法打开电池优化设置");
      }
    },
    requestCamera: () => requestAndroidCamera(),
    async openExternal(url: string): Promise<void> {
      if (hasAndroidBridge()) {
        if (!(await openAndroidExternal(url))) {
          throw localHostError(
            "系统未能打开外部链接，请检查是否已安装可用浏览器",
            "无法打开外部链接",
          );
        }
        return;
      }
      if (isMobile) {
        const parsed = parseSafeHttpUrl(url);
        if (!parsed) {
          throw localHostError(
            "仅支持打开安全的 HTTP(S) 外部链接",
            "无法打开外部链接",
            "invalid_input",
          );
        }
        // HTML 规范要求带 noopener,noreferrer 的 window.open 成功时同样返回 null，不可据此误报被拦截。
        window.open(parsed.href, "_blank", "noopener,noreferrer");
        return;
      }
      await invokeLocal(invoke("mesh_open_external", { url }), "无法打开外部链接");
    },
    ...(isMobile
      ? hasAndroidBridge()
        ? { saveFile: saveAndroidFile }
        : {}
      : {
          openLocalPath: (path: string) =>
            invokeLocal(invoke("mesh_open_local_path", { path }), "无法打开本地路径"),
          openWorkspaceEditor: (hubId, sessionId, filePath, line) =>
            invokeLocal(
              invoke("mesh_open_workspace_editor", {
                hubId,
                sessionId,
                filePath,
                ...(typeof line === "number" &&
                Number.isInteger(line) &&
                line > 0 &&
                line <= 0xffff_ffff
                  ? { line }
                  : {}),
              }),
              "无法打开编辑器",
            ),
          saveFile: saveDesktopFile,
        }),
    ...(hasAndroidBridge()
      ? {
          writeClipboard: (text: string) => copyAndroidText(text),
          setSystemTheme: (dark: boolean) => setAndroidSystemTheme(dark),
        }
      : {}),
    registerHtmlPreview: (html: string) =>
      invokeLocal(
        invoke<HtmlPreviewHandle>("mesh_register_html_preview", { html }),
        "创建本地预览失败",
      ),
    revokeHtmlPreview: (id: string) => invoke<void>("mesh_revoke_html_preview", { id }),
    getUpdateState: () => invokeLocal(invoke<UpdateState>("mesh_update_state"), "读取更新状态失败"),
    async checkUpdate(): Promise<UpdateState> {
      await awaitListenerReady();
      return invokeLocal(invoke<UpdateState>("mesh_update_check"), "检查更新失败");
    },
    async installUpdate(): Promise<string | void> {
      const localApk = await invokeLocal(
        invoke<string | null>("mesh_update_install"),
        "下载安装更新失败",
      );
      if (typeof localApk === "string" && localApk.trim()) {
        const notice = await installAndroidLocalApk(localApk);
        if (notice) return notice;
      }
    },
    getUpdateConfig: () =>
      invokeLocal(invoke<UpdateConfig>("mesh_update_config"), "读取更新配置失败"),
    setUpdateConfig: (input: SetUpdateConfigInput) =>
      invokeLocal(invoke<UpdateConfig>("mesh_set_update_config", { input }), "保存更新配置失败"),
  };
}
