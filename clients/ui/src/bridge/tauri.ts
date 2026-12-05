// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Command, Reply } from "../protocol";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubTarget,
  LocalDaemonStatus,
} from "./interface";

const BRIDGE_EVENT_NAME = "mesh://bridge-event";

export function createTauriBridge(): ClientBridge {
  let listenerReady: Promise<void> = Promise.resolve();

  return {
    capabilities: {
      canManageLocalDaemon: true,
      canNativeNotify: true,
    },
    async connect(target: HubTarget): Promise<void> {
      await listenerReady;
      await invoke("mesh_connect", { target });
    },
    async disconnect(hubId: string): Promise<void> {
      await invoke("mesh_disconnect", { hubId });
    },
    async getHubState(hubId: string): Promise<HubConnectionState> {
      return invoke<HubConnectionState>("mesh_hub_state", { hubId });
    },
    async invoke(hubId: string, command: Command): Promise<Reply> {
      return invoke<Reply>("mesh_send_command", { hubId, command });
    },
    subscribe(listener: (event: BridgeEvent) => void): () => void {
      let active = true;
      let unlisten: (() => void) | null = null;
      const ready = listen<BridgeEvent>(BRIDGE_EVENT_NAME, (event) => {
        if (active) {
          listener(event.payload);
        }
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
        if (unlisten) {
          unlisten();
        }
      };
    },
    async localDaemonStatus(): Promise<LocalDaemonStatus> {
      return invoke<LocalDaemonStatus>("mesh_local_daemon_status");
    },
    async startLocalDaemon(): Promise<HubTarget> {
      return invoke<HubTarget>("mesh_start_local_daemon");
    },
    async stopLocalDaemon(): Promise<void> {
      await invoke("mesh_stop_local_daemon");
    },
  };
}
