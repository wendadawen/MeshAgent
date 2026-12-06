// 浏览器模拟桥的 Hub 侧：本 Link 保存的 Hub、同机 Hub 启停、首次配对、Link 管理与 Hub 设置。
// 初始状态模拟全新安装：本 Link 还没有 Hub，同机 Hub 正在等待首次配对。

import type {
  Command,
  ErrorCode,
  ErrorPayload,
  HubSettings,
  LinkInfo,
  LinkLevel,
  Reply,
  ServerInfo,
} from "../protocol";
import type { HubEntry, LocalHubStatus } from "./interface";

/** 模拟桥与真实通信桥一样，失败时以错误载荷拒绝。 */
export function mockError(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

export const MOCK_HUB_ID = "mock-hub";
const FIRST_CODE = "ma1-mock-first";
const LINK_NAME = "MacBook Pro";

export interface MockHub {
  running(): boolean;
  server(): ServerInfo;
  listHubs(): HubEntry[];
  pairHub(code: string): HubEntry;
  removeHub(hubId: string): void;
  localHubStatus(): LocalHubStatus;
  startLocalHub(): void;
  /** Hub 侧指令；不归 Hub 侧处理的返回 null。 */
  answer(command: Command): Reply | null;
}

export function createMockHub(onRunningChange: () => void): MockHub {
  let running = true;
  let saved: HubEntry[] = [];
  let links: LinkInfo[] = [];
  let selfId: string | null = null;
  let firstCodeUsed = false;
  let settings: HubSettings = { name: "MacBook Pro", idle_minutes: 15, enabled_models: {} };
  const entry = (): HubEntry => ({
    hubId: MOCK_HUB_ID,
    name: settings.name,
    lanUrls: ["ws://127.0.0.1:39771/ws"],
  });
  const self = () => links.find((link) => link.id === selfId) ?? null;
  const setRunning = (next: boolean) => {
    running = next;
    onRunningChange();
  };

  function pairHub(code: string): HubEntry {
    if (!running) throw mockError("transport", "无法连接 ws://127.0.0.1:39771/ws");
    const first = code === FIRST_CODE;
    if ((first && firstCodeUsed) || !code.startsWith("ma1-"))
      throw mockError("pairing_code_invalid");
    firstCodeUsed ||= first;
    const level: LinkLevel = first ? "admin" : "write";
    const now = Date.now();
    const link: LinkInfo = {
      id: crypto.randomUUID(),
      name: LINK_NAME,
      level,
      paired_at: now,
      last_seen_at: now,
    };
    links = [...links, link];
    selfId = link.id;
    saved = [...saved.filter((hub) => hub.hubId !== MOCK_HUB_ID), entry()];
    return entry();
  }

  function answer(command: Command): Reply | null {
    switch (command.type) {
      case "get_hub_settings":
        return { type: "hub_settings", ...settings };
      case "update_hub_settings":
        settings = {
          name: command.name?.trim() || settings.name,
          idle_minutes: command.idle_minutes ?? settings.idle_minutes,
          enabled_models: command.enabled_models ?? settings.enabled_models,
        };
        return { type: "hub_settings", ...settings };
      case "stop_hub":
        setRunning(false);
        return { type: "ok" };
      case "list_links":
        return { type: "links", links: [...links] };
      case "current_link": {
        const link = self();
        if (!link) throw mockError("unauthorized");
        return { type: "link", ...link };
      }
      case "rename_current_link":
        links = links.map((link) =>
          link.id === selfId ? { ...link, name: command.name.trim() } : link,
        );
        return answer({ type: "current_link" });
      case "create_pairing_code":
        return {
          type: "pairing_code",
          code: `ma1-${Math.random().toString(36).slice(2, 10)}`,
          expires_at: Math.floor(Date.now() / 1000) + 600,
        };
      case "revoke_link": {
        const admins = links.filter((link) => link.level === "admin");
        if (admins.length === 1 && admins[0]?.id === command.link_id) throw mockError("last_admin");
        links = links.filter((link) => link.id !== command.link_id);
        return { type: "ok" };
      }
      default:
        return null;
    }
  }

  return {
    running: () => running,
    server: () => ({
      node_id: MOCK_HUB_ID,
      name: settings.name,
      version: "0.1.0",
      platform: "macos",
    }),
    listHubs: () => [...saved],
    pairHub,
    removeHub: (hubId) => {
      saved = saved.filter((hub) => hub.hubId !== hubId);
    },
    localHubStatus: () => ({
      supported: true,
      running,
      pairingCode: running && !firstCodeUsed ? FIRST_CODE : null,
    }),
    startLocalHub: () => setRunning(true),
    answer,
  };
}
