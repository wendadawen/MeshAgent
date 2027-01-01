// Tauri 移动端原生通信桥（Android / iOS 共用，桌面端已统一迁移至 Electron 桥）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { parseSafeHttpUrl } from "../lib/format";
import type { Command, Reply } from "../protocol";
import {
  androidNotificationsEnabled,
  openAndroidNotificationSettings,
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
  type NotifySyncPrefs,
  type NotifyTarget,
  type SetUpdateConfigInput,
  type UpdateConfig,
  type UpdateState,
} from "./interface";
import { invokeLocal, wrapLocalHostError } from "./localHost";

function detectMobilePlatform(): HostPlatform {
  if (hasAndroidBridge()) return "android";
  const ua = navigator.userAgent;
  if (/android/i.test(ua)) return "android";
  return "ios";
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

  const platform = detectMobilePlatform();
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
      canStartLocalHub: false,
      canNativeNotify: true,
      nativeBackgroundNotify: true,
      canManageBatteryOptimization: hasAndroidBridge(),
      canAutoUpdate: hasAndroidBridge(),
      canScanQr: true,
      hasHardwareKeyboard: false,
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
    localHubStatus: () => Promise.resolve({ supported: false, running: false, pairingCode: null }),
    startLocalHub: () =>
      Promise.reject(localHostError("移动端不支持启动本机 Hub", "无法启动本机 Hub")),
    notify: () => Promise.resolve(),
    async takePendingNotification(): Promise<NotifyTarget | null> {
      await awaitListenerReady();
      return invoke<NotifyTarget | null>("mesh_take_pending_notification");
    },
    syncNotifyPrefs: (prefs: NotifySyncPrefs) =>
      invoke("mesh_sync_notify_prefs", {
        done: prefs.done,
        failed: prefs.failed,
        approval: prefs.approval,
      }),
    syncActiveSession: (target) =>
      invoke("mesh_set_active_session", {
        hubId: target?.hubId ?? null,
        sessionId: target?.sessionId ?? null,
      }),
    dismissSessionNotifications: (hubId, sessionId) =>
      invoke("mesh_dismiss_session_notifications", { hubId, sessionId }),
    notificationsEnabled: androidNotificationsEnabled,
    openNotificationSettings: openAndroidNotificationSettings,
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
    },
    ...(hasAndroidBridge()
      ? {
          saveFile: saveAndroidFile,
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
