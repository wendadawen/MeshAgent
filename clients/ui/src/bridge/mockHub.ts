// 浏览器模拟桥的 Hub 侧：本 Link 保存的 Hub、同机 Hub 启停、首次配对、Link 管理与 Hub 设置。
// 初始状态模拟全新安装：本 Link 还没有 Hub，同机 Hub 正在等待首次配对。

import type {
  Command,
  ErrorCode,
  ErrorPayload,
  HubSettings,
  LinkInfo,
  LinkLevel,
  ProviderKind,
  Reply,
  ServerInfo,
} from "../protocol";
import type { HubEntry, HubNetworkPatch, LocalHubStatus } from "./interface";

/** 模拟桥与真实通信桥一样，失败时以错误载荷拒绝。 */
export function mockError(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

export const MOCK_HUB_ID = "mock-hub";
const FIRST_CODE = "ma1-mock-first";
const LINK_NAME = "MacBook Pro";

function cleanDelegatedModels(
  raw: HubSettings["delegated_models"],
): HubSettings["delegated_models"] {
  const out: HubSettings["delegated_models"] = {};
  for (const key of Object.keys(raw) as ProviderKind[]) {
    const ids = raw[key];
    if (!ids) continue;
    const deduped: string[] = [];
    for (const id of ids) {
      const trimmed = id.trim();
      if (trimmed && !deduped.includes(trimmed)) deduped.push(trimmed);
    }
    if (deduped.length > 0) out[key] = deduped;
  }
  return out;
}

export interface MockHub {
  running(): boolean;
  server(): ServerInfo;
  listHubs(): HubEntry[];
  pairHub(code: string): HubEntry;
  removeHub(hubId: string): void;
  updateHubNetwork(hubId: string, patch: HubNetworkPatch): HubEntry;
  localHubStatus(): LocalHubStatus;
  startLocalHub(): void;
  setLocalHubAutoStart(enabled: boolean): LocalHubStatus;
  /** Hub 侧指令；不归 Hub 侧处理的返回 null。 */
  answer(command: Command): Reply | null;
}

export function createMockHub(onRunningChange: () => void): MockHub {
  let running = true;
  let autoStartEnabled = false;
  let saved: HubEntry[] = [];
  let links: LinkInfo[] = [];
  let selfId: string | null = null;
  let firstCodeUsed = false;
  let settings: HubSettings = {
    name: "MacBook Pro",
    idle_minutes: 15,
    enabled_models: {},
    delegated_models: {},
    relay_url: null,
    auto_compact: {},
  };
  const entry = (): HubEntry => ({
    hubId: MOCK_HUB_ID,
    name: settings.name,
    lanUrls: ["ws://127.0.0.1:39771/ws"],
    relayUrl: settings.relay_url,
    networkMode: "auto",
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
          delegated_models:
            command.delegated_models != null
              ? cleanDelegatedModels(command.delegated_models)
              : settings.delegated_models,
          relay_url:
            command.relay_url !== null ? command.relay_url.trim() || null : settings.relay_url,
          auto_compact: command.auto_compact ?? settings.auto_compact,
        };
        return { type: "hub_settings", ...settings };
      case "probe_provider_quotas":
        return {
          type: "quotas",
          quotas: [
            {
              provider: command.provider ?? "claude",
              logged_in: true,
              plan_label: "Pro",
              buckets: [],
            },
          ],
        };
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
      case "update_link_level": {
        const target = links.find((link) => link.id === command.link_id);
        if (!target) throw mockError("not_found");
        const admins = links.filter((link) => link.level === "admin");
        if (target.level === "admin" && command.level !== "admin" && admins.length <= 1) {
          throw mockError("last_admin");
        }
        const updated: LinkInfo = { ...target, level: command.level };
        links = links.map((link) => (link.id === command.link_id ? updated : link));
        return { type: "link", ...updated };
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
      data_dir: "/Users/me/.meshagent",
      log_path: "/Users/me/.meshagent/server.log",
    }),
    listHubs: () => [...saved],
    pairHub,
    removeHub: (hubId) => {
      saved = saved.filter((hub) => hub.hubId !== hubId);
    },
    updateHubNetwork: (hubId, patch) => {
      const target = saved.find((hub) => hub.hubId === hubId);
      if (!target) throw mockError("hub_not_found");
      const next: HubEntry = {
        ...target,
        networkMode: patch.networkMode ?? target.networkMode,
        relayUrl: patch.relayUrl !== undefined ? patch.relayUrl.trim() || null : target.relayUrl,
      };
      saved = saved.map((hub) => (hub.hubId === hubId ? next : hub));
      return next;
    },
    localHubStatus: () => ({
      supported: true,
      running,
      pairingCode: running && !firstCodeUsed ? FIRST_CODE : null,
      autoStartSupported: true,
      autoStartEnabled,
    }),
    startLocalHub: () => setRunning(true),
    setLocalHubAutoStart: (enabled) => {
      autoStartEnabled = Boolean(enabled);
      return {
        supported: true,
        running,
        pairingCode: running && !firstCodeUsed ? FIRST_CODE : null,
        autoStartSupported: true,
        autoStartEnabled,
      };
    },
    answer,
  };
}
