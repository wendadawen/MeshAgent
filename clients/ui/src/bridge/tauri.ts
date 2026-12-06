// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Command, Reply } from "../protocol";
import {
  checkAndroidUpdate,
  getAndroidUpdater,
  openAndroidExternal,
  parseAndroidUpdateConfig,
  parseAndroidUpdateState,
  requestAndroidCamera,
  setAndroidUpdateConfig,
  subscribeAndroidUpdater,
  syncAndroidKeepAlive,
} from "./androidNative";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
  LocalHubStatus,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateState,
} from "./interface";

const BRIDGE_EVENT_NAME = "mesh://bridge-event";
const IS_MOBILE = /android|iphone|ipad|ipod/i.test(navigator.userAgent);

export function createTauriBridge(): ClientBridge {
  let listenerReady: Promise<void> = Promise.resolve();
  const androidUpdater = getAndroidUpdater();
  const connectedHubs = new Map<string, string>();

  return {
    capabilities: {
      canStartLocalHub: !IS_MOBILE,
      canNativeNotify: true,
      canAutoUpdate: !IS_MOBILE || androidUpdater !== null,
      canScanQr: IS_MOBILE,
    },
    listHubs: () => invoke<HubEntry[]>("mesh_list_hubs"),
    pairHub: (code) => invoke<HubEntry>("mesh_pair_hub", { code }),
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
        const payload = event.payload;
        if (payload.kind === "state_changed") {
          if (payload.connection.state === "connected") {
            connectedHubs.set(payload.hubId, payload.connection.server.name);
            syncAndroidKeepAlive(connectedHubs);
          } else if (payload.connection.state === "disconnected") {
            connectedHubs.delete(payload.hubId);
            syncAndroidKeepAlive(connectedHubs);
          }
        }
        listener(payload);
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
    localHubStatus: () => invoke<LocalHubStatus>("mesh_local_hub_status"),
    startLocalHub: () => invoke("mesh_start_local_hub"),
    notify: (title, body) => invoke("mesh_notify", { title, body }),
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
