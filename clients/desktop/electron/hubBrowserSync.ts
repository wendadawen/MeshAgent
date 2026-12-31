// 自动将 Electron 内置浏览器的回环 CDP 代理端口与 Bearer 令牌注册到已连接的同机 Hub，
// 并实时刷新 Hub 监听端口到内置浏览器 SSRF 黑名单。

import type { BlockedPortRegistry } from "./browserSecurity.js";
import type { DesktopCoreClient } from "./coreClient.js";
import type { HostEvent } from "./types.js";

const UNREGISTER_TIMEOUT_MS = 1000;

interface HubEntryLike {
  hubId: string;
}

interface HubStateLike {
  state?: string;
  connGen?: number;
}

export class HubBrowserSync {
  private readonly core: DesktopCoreClient;
  private readonly port: number;
  private readonly token: string;
  private readonly blockedPorts?: BlockedPortRegistry;
  private registeredHubId: string | null = null;
  private registeredConnKey: string | null = null;
  private syncing = false;
  private rerun = false;

  constructor(
    core: DesktopCoreClient,
    port: number,
    token: string,
    blockedPorts?: BlockedPortRegistry,
  ) {
    this.core = core;
    this.port = port;
    this.token = token;
    this.blockedPorts = blockedPorts;
  }

  handleCoreEvent(event: HostEvent): void {
    if (event.event !== "bridge") return;
    const payload = event.payload;
    if (payload.kind !== "state_changed") return;
    const hubId = typeof payload.hubId === "string" ? payload.hubId : null;
    const conn = payload.connection as HubStateLike | undefined;
    if (!hubId) return;
    if (conn?.state === "connected") {
      if (
        typeof conn.connGen === "number" &&
        this.registeredConnKey === `${hubId}:${conn.connGen}`
      ) {
        return;
      }
      this.scheduleSync();
    } else if (hubId === this.registeredHubId) {
      this.registeredHubId = null;
      this.registeredConnKey = null;
    }
  }

  scheduleSync(): void {
    this.blockedPorts?.refreshHubPort();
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
    this.blockedPorts?.refreshHubPort();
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
    const connKey =
      typeof state.connGen === "number" ? `${localNodeId}:${state.connGen}` : null;
    if (connKey !== null && this.registeredConnKey === connKey) return;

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
        this.registeredConnKey = connKey;
      })
      .catch(() => undefined);
  }

  async unregister(): Promise<void> {
    const hubId = this.registeredHubId;
    this.registeredHubId = null;
    this.registeredConnKey = null;
    if (!hubId) return;
    let timer: NodeJS.Timeout | null = null;
    try {
      await Promise.race([
        this.core
          .invoke(
            "mesh_send_command",
            {
              hubId,
              command: {
                type: "register_desktop_browser",
                port: 0,
                token: null,
              },
            },
            UNREGISTER_TIMEOUT_MS,
          )
          .catch(() => undefined),
        new Promise<void>((resolve) => {
          timer = setTimeout(resolve, UNREGISTER_TIMEOUT_MS);
        }),
      ]);
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  }
}
