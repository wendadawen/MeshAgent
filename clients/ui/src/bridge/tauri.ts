// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector 与 crates/updater）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Command, Reply } from "../protocol";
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
  registerHostResume,
  type BridgeEvent,
  type ClientBridge,
  type HostPlatform,
  type HtmlPreviewHandle,
  type HubConnectionState,
  type HubEntry,
  type HubNetworkPatch,
  type LocalHubStatus,
  type NotifySyncPrefs,
  type NotifyTarget,
  type SaveFileInput,
  type SetUpdateConfigInput,
  type UpdateConfig,
  type UpdateState,
} from "./interface";

function detectHostPlatform(): HostPlatform {
  const ua = navigator.userAgent;
  if (/android/i.test(ua)) return "android";
  if (/iphone|ipad|ipod/i.test(ua)) return "ios";
  if (/macintosh|mac os x/i.test(ua)) return "macos";
  if (/windows/i.test(ua)) return "windows";
  if (/linux/i.test(ua)) return "linux";
  return "web";
}

async function saveDesktopFile(input: SaveFileInput): Promise<string> {
  const token = await invoke<number>("mesh_begin_save_file", { fileName: input.fileName });
  try {
    for await (const base64 of input.chunks) {
      await invoke("mesh_write_save_file_chunk", { token, base64 });
    }
    return await invoke<string>("mesh_finish_save_file", { token });
  } catch (err) {
    await invoke("mesh_abort_save_file", { token }).catch(() => undefined);
    throw err;
  }
}

export function createTauriBridge(): ClientBridge {
  let listenerReady: Promise<void> = Promise.resolve();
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

  let reconcileSeq = 0;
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
    const mutatedDuringReconcile =
      hubStateRevs.size !== startRevs.size ||
      [...hubStateRevs.entries()].some(([id, rev]) => startRevs.get(id) !== rev);
    if (!mutatedDuringReconcile) {
      const valid = snapshots.flatMap((item) => (item ? [[item[0], item[1]] as const] : []));
      if (valid.length === hubs.length) {
        keepAlive.syncSnapshot(valid);
        return;
      }
    }
    for (const item of snapshots) {
      if (item && (hubStateRevs.get(item[0]) ?? 0) === item[2]) keepAlive.onState(item[0], item[1]);
    }
  };
  void reconcileKeepAlive();

  const dropHubKeepAlive = async (
    hubId: string,
    rpc: () => Promise<unknown>,
    clearOp: boolean,
  ): Promise<void> => {
    const op = bumpHubOp(hubId);
    bumpHubStateRev(hubId);
    keepAlive.removeHub(hubId);
    try {
      await rpc();
    } finally {
      if (hubOps.get(hubId) === op) {
        if (keepAlive.hasHub(hubId)) keepAlive.removeHub(hubId);
        if (clearOp) hubOps.delete(hubId);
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
    },
    listHubs: () => invoke<HubEntry[]>("mesh_list_hubs"),
    async pairHub(code: string): Promise<HubEntry> {
      const deviceName = await getAndroidDeviceModel();
      return invoke<HubEntry>("mesh_pair_hub", deviceName ? { code, deviceName } : { code });
    },
    removeHub: (hubId: string) =>
      dropHubKeepAlive(hubId, () => invoke("mesh_remove_hub", { hubId }), true),
    updateHubNetwork: (hubId, patch: HubNetworkPatch) =>
      invoke<HubEntry>("mesh_update_hub_network", { hubId, patch }),
    async connect(hubId: string): Promise<void> {
      const op = bumpHubOp(hubId);
      bumpHubStateRev(hubId);
      await listenerReady;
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
    invoke: (hubId, command: Command) => invoke<Reply>("mesh_send_command", { hubId, command }),
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      let active = true;
      let unlisten: (() => void) | null = null;
      const ready = listen<BridgeEvent>(BRIDGE_EVENT_CHANNEL, (event) => {
        if (!active) return;
        if (event.payload.kind === "stream_lagged") {
          void reconcileKeepAlive();
        } else if (event.payload.kind === "state_changed") {
          bumpHubStateRev(event.payload.hubId);
          keepAlive.onState(event.payload.hubId, event.payload.connection);
        }
        listener(event.payload);
      })
        .then((fn) => {
          if (active) {
            unlisten = fn;
          } else {
            fn();
          }
        })
        .catch((err) => {
          // 监听注册失败后复位 Promise，避免后续 connect() 永远卡在已拒绝的 listenerReady 上。
          if (listenerReady === ready) listenerReady = Promise.resolve();
          throw err;
        });
      listenerReady = ready;
      return () => {
        active = false;
        if (unlisten) {
          unlisten();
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
        ? Promise.reject({ code: "unsupported", detail: "移动端不支持启动本机 Hub" })
        : invoke("mesh_start_local_hub"),
    notify: (title, body, target) =>
      isMobile
        ? Promise.resolve()
        : invoke("mesh_notify", target ? { title, body, target } : { title, body }),
    async takePendingNotification(): Promise<NotifyTarget | null> {
      await listenerReady;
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
    requestIgnoreBatteryOptimizations: () => {
      requestAndroidIgnoreBatteryOptimizations();
      return Promise.resolve();
    },
    requestCamera: () => requestAndroidCamera(),
    async openExternal(url: string): Promise<void> {
      if (hasAndroidBridge()) {
        if (!(await openAndroidExternal(url))) {
          throw { code: "unsupported", detail: "无法打开外部链接" };
        }
        return;
      }
      if (isMobile) {
        window.open(url, "_blank", "noopener,noreferrer");
        return;
      }
      await invoke("mesh_open_external", { url });
    },
    ...(isMobile
      ? hasAndroidBridge()
        ? { saveFile: saveAndroidFile }
        : {}
      : {
          openLocalPath: (path: string) => invoke("mesh_open_local_path", { path }),
          openWorkspaceEditor: (hubId, sessionId, editor, relativePath) =>
            invoke("mesh_open_workspace_editor", { hubId, sessionId, editor, relativePath }),
          saveFile: saveDesktopFile,
        }),
    ...(hasAndroidBridge()
      ? {
          writeClipboard: (text: string) => copyAndroidText(text),
          setSystemTheme: (dark: boolean) => setAndroidSystemTheme(dark),
        }
      : {}),
    registerHtmlPreview: (html: string) =>
      invoke<HtmlPreviewHandle>("mesh_register_html_preview", { html }),
    revokeHtmlPreview: (id: string) => invoke<void>("mesh_revoke_html_preview", { id }),
    getUpdateState: () => invoke<UpdateState>("mesh_update_state"),
    async checkUpdate(): Promise<UpdateState> {
      await listenerReady;
      return invoke<UpdateState>("mesh_update_check");
    },
    async installUpdate(): Promise<string | void> {
      const localApk = await invoke<string | null>("mesh_update_install");
      if (typeof localApk === "string" && localApk.trim()) {
        const notice = await installAndroidLocalApk(localApk);
        if (notice) return notice;
      }
    },
    getUpdateConfig: () => invoke<UpdateConfig>("mesh_update_config"),
    setUpdateConfig: (input: SetUpdateConfigInput) =>
      invoke<UpdateConfig>("mesh_set_update_config", { input }),
  };
}
