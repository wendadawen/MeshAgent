// Tauri 原生通信桥（Mac / Windows / Android / iOS 共用，通过强类型 IPC 委托给 crates/connector）。

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Command, Reply } from "../protocol";
import type {
  BridgeEvent,
  ClientBridge,
  HostConnectionState,
  HostTarget,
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
    async connect(target: HostTarget): Promise<void> {
      await listenerReady;
      await invoke("mesh_connect", { target });
    },
    async disconnect(hostId: string): Promise<void> {
      await invoke("mesh_disconnect", { hostId });
    },
    async getHostState(hostId: string): Promise<HostConnectionState> {
      return invoke<HostConnectionState>("mesh_host_state", { hostId });
    },
    async invoke(hostId: string, command: Command): Promise<Reply> {
      return invoke<Reply>("mesh_send_command", { hostId, command });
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
    async startLocalDaemon(): Promise<HostTarget> {
      return invoke<HostTarget>("mesh_start_local_daemon");
    },
    async stopLocalDaemon(): Promise<void> {
      await invoke("mesh_stop_local_daemon");
    },
  };
}
