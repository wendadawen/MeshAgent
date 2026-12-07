// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Command, Reply } from "../protocol";
import {
  checkAndroidUpdate,
  createAndroidKeepAliveTracker,
  getAndroidDeviceModel,
  getAndroidUpdater,
  hasAndroidBatteryOptControl,
  isAndroidIgnoringBatteryOptimizations,
  openAndroidExternal,
  parseAndroidUpdateConfig,
  parseAndroidUpdateState,
  registerAndroidBackHandler,
  registerHostResume,
  requestAndroidCamera,
  requestAndroidIgnoreBatteryOptimizations,
  setAndroidUpdateConfig,
  subscribeAndroidUpdater,
} from "./androidNative";
import type {
  BridgeEvent,
  ClientBridge,
  HostPlatform,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
  LocalHubStatus,
  NotifySyncPrefs,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateState,
} from "./interface";

const BRIDGE_EVENT_NAME = "mesh://bridge-event";

function detectHostPlatform(): HostPlatform {
  const ua = navigator.userAgent;
  if (/android/i.test(ua)) return "android";
  if (/iphone|ipad|ipod/i.test(ua)) return "ios";
  if (/macintosh|mac os x/i.test(ua)) return "macos";
  if (/windows/i.test(ua)) return "windows";
  if (/linux/i.test(ua)) return "linux";
  return "web";
}

export function createTauriBridge(): ClientBridge {
  let listenerReady: Promise<void> = Promise.resolve();
  const androidUpdater = getAndroidUpdater();
  const platform = detectHostPlatform();
  const isMobile = platform === "android" || platform === "ios";
  const trackKeepAlive = createAndroidKeepAliveTracker();

  return {
    capabilities: {
      platform,
      canStartLocalHub: !isMobile,
      canNativeNotify: true,
      nativeBackgroundNotify: isMobile,
      canManageBatteryOptimization: hasAndroidBatteryOptControl(),
      canAutoUpdate: !isMobile || androidUpdater !== null,
      canScanQr: isMobile,
      hasHardwareKeyboard: !isMobile,
    },
    listHubs: () => invoke<HubEntry[]>("mesh_list_hubs"),
    pairHub: (code) => {
      const deviceName = getAndroidDeviceModel();
      return invoke<HubEntry>("mesh_pair_hub", deviceName ? { code, deviceName } : { code });
    },
    removeHub: (hubId) => invoke("mesh_remove_hub", { hubId }),
    updateHubNetwork: (hubId, patch: HubNetworkPatch) =>
      invoke<HubEntry>("mesh_update_hub_network", { hubId, patch }),
    async connect(hubId: string): Promise<void> {
      await listenerReady;
      await invoke("mesh_connect", { hubId });
    },
    disconnect: (hubId) => invoke("mesh_disconnect", { hubId }),
    getHubState: (hubId) => invoke<HubConnectionState>("mesh_hub_state", { hubId }),
    invoke: (hubId, command: Command) => invoke<Reply>("mesh_send_command", { hubId, command }),
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      let active = true;
      let unlisten: (() => void) | null = null;
      const offAndroidUpdate = androidUpdater
        ? subscribeAndroidUpdater((update) => {
            if (active) listener({ kind: "update_changed", update });
          })
        : null;
      const ready = listen<BridgeEvent>(BRIDGE_EVENT_NAME, (event) => {
        if (!active) return;
        trackKeepAlive(event.payload);
        listener(event.payload);
      }).then((fn) => {
        if (active) {
          unlisten = fn;
        } else {
          fn();
        }
      });
      listenerReady = ready;
      return () => {
        active = false;
        offAndroidUpdate?.();
        if (unlisten) {
          unlisten();
        }
      };
    },
    onBackRequest: (handler) => registerAndroidBackHandler(handler),
    onHostResume: (handler) => registerHostResume(handler),
    localHubStatus: () => invoke<LocalHubStatus>("mesh_local_hub_status"),
    startLocalHub: () => invoke("mesh_start_local_hub"),
    notify: (title, body) => (isMobile ? Promise.resolve() : invoke("mesh_notify", { title, body })),
    syncNotifyPrefs: (prefs: NotifySyncPrefs) =>
      invoke("mesh_sync_notify_prefs", {
        done: prefs.done,
        failed: prefs.failed,
        approval: prefs.approval,
      }),
    isIgnoringBatteryOptimizations: () => Promise.resolve(isAndroidIgnoringBatteryOptimizations()),
    requestIgnoreBatteryOptimizations: () => {
      requestAndroidIgnoreBatteryOptimizations();
      return Promise.resolve();
    },
    requestCamera: () => requestAndroidCamera(),
    openExternal: (url: string) =>
      openAndroidExternal(url) ? Promise.resolve() : invoke("mesh_open_external", { url }),
    getUpdateState: () =>
      androidUpdater
        ? Promise.resolve(parseAndroidUpdateState(androidUpdater.getStateJson()))
        : invoke<UpdateState>("mesh_update_state"),
    checkUpdate: () =>
      androidUpdater
        ? checkAndroidUpdate(androidUpdater)
        : invoke<UpdateState>("mesh_update_check"),
    installUpdate: () => {
      if (androidUpdater) {
        androidUpdater.install();
        return Promise.resolve();
      }
      return invoke("mesh_update_install");
    },
    getUpdateConfig: () =>
      androidUpdater
        ? Promise.resolve(parseAndroidUpdateConfig(androidUpdater.getConfigJson()))
        : invoke<UpdateConfig>("mesh_update_config"),
    setUpdateConfig: (input: SetUpdateConfigInput) =>
      androidUpdater
        ? Promise.resolve(setAndroidUpdateConfig(androidUpdater, input))
        : invoke<UpdateConfig>("mesh_set_update_config", { input }),
  };
}
