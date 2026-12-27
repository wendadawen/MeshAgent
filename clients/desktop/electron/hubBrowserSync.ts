// 自动将 Electron 内置浏览器的回环 CDP 代理端口与 Bearer 令牌注册到已连接的同机 Hub。

import type { DesktopCoreClient } from "./coreClient.js";
import type { HostEvent } from "./types.js";

interface HubEntryLike {
  hubId: string;
}

interface HubStateLike {
  state?: string;
}

export class HubBrowserSync {
  private readonly core: DesktopCoreClient;
  private readonly port: number;
  private readonly token: string;
  private registeredHubId: string | null = null;
  private syncing = false;
  private rerun = false;

  constructor(core: DesktopCoreClient, port: number, token: string) {
    this.core = core;
    this.port = port;
    this.token = token;
  }

  handleCoreEvent(event: HostEvent): void {
    if (event.event !== "bridge") return;
    const payload = event.payload;
    if (payload.kind !== "state_changed") return;
    const hubId = typeof payload.hubId === "string" ? payload.hubId : null;
    const conn = payload.connection as HubStateLike | undefined;
    if (!hubId) return;
    if (conn?.state === "connected") {
      this.scheduleSync();
    } else if (hubId === this.registeredHubId) {
      this.registeredHubId = null;
    }
  }

  scheduleSync(): void {
    if (this.syncing) {
      this.rerun = true;
      return;
    }
    void this.syncLoop();
  }

  private async syncLoop(): Promise<void> {
    this.syncing = true;
    try {
      do {
        this.rerun = false;
        await this.syncOnce();
      } while (this.rerun);
    } finally {
      this.syncing = false;
    }
  }

  private async syncOnce(): Promise<void> {
    const localNodeId = await this.core
      .invoke<string | null>("mesh_local_hub_node_id")
      .catch(() => null);
    if (!localNodeId) return;

    const hubs = await this.core
      .invoke<HubEntryLike[]>("mesh_list_hubs")
      .catch(() => []);
    if (!hubs.some((hub) => hub.hubId === localNodeId)) return;

    const state = await this.core
      .invoke<HubStateLike>("mesh_hub_state", { hubId: localNodeId })
      .catch(() => null);
    if (state?.state !== "connected") return;

    await this.core
      .invoke("mesh_send_command", {
        hubId: localNodeId,
        command: {
          type: "register_desktop_browser",
          port: this.port,
          token: this.token,
        },
      })
      .then(() => {
        this.registeredHubId = localNodeId;
      })
      .catch(() => undefined);
  }

  async unregister(): Promise<void> {
    const hubId = this.registeredHubId;
    this.registeredHubId = null;
    if (!hubId) return;
    await this.core
      .invoke("mesh_send_command", {
        hubId,
        command: {
          type: "register_desktop_browser",
          port: 0,
          token: null,
        },
      })
      .catch(() => undefined);
  }
}
