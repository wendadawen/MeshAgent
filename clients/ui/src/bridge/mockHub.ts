// 浏览器模拟桥的 Hub 侧：本 Link 保存的 Hub、同机 Hub 启停、首次配对、Link 管理与 Hub 设置。
// 初始状态模拟全新安装：本 Link 还没有 Hub，同机 Hub 正在等待首次配对。

import type {
  AccountProfile,
  Command,
  ErrorCode,
  ErrorPayload,
  HubSettings,
  LinkInfo,
  LinkLevel,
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

export interface MockHub {
  running(): boolean;
  server(): ServerInfo;
  listHubs(): HubEntry[];
  pairHub(code: string): HubEntry;
  removeHub(hubId: string): void;
  updateHubNetwork(hubId: string, patch: HubNetworkPatch): HubEntry;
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
  let accounts: AccountProfile[] = [];
  let settings: HubSettings = {
    name: "MacBook Pro",
    idle_minutes: 15,
    enabled_models: {},
    relay_url: null,
    proxies: [],
    auto_compact: {},
  };
  const entry = (): HubEntry => ({
    hubId: MOCK_HUB_ID,
    name: settings.name,
    lanUrls: ["ws://127.0.0.1:39771/ws"],
    relayUrl: settings.relay_url,
    lanFirst: true,
    useRelay: true,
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
          relay_url:
            command.relay_url !== null ? command.relay_url.trim() || null : settings.relay_url,
          proxies: command.proxies ?? settings.proxies,
          auto_compact: command.auto_compact ?? settings.auto_compact,
        };
        return { type: "hub_settings", ...settings };
      case "list_accounts":
        return { type: "accounts", accounts: [...accounts] };
      case "save_account": {
        const id = command.profile.id.trim() || crypto.randomUUID();
        const savedAcct: AccountProfile = {
          ...command.profile,
          id,
          has_api_key:
            command.api_key !== null
              ? command.api_key.trim().length > 0
              : command.profile.has_api_key,
        };
        accounts = [...accounts.filter((a) => a.id !== id), savedAcct];
        return { type: "account", ...savedAcct };
      }
      case "delete_account":
        accounts = accounts.filter((a) => a.id !== command.account_id);
        return { type: "ok" };
      case "probe_account_quotas":
        return {
          type: "quotas",
          quotas: [
            {
              account_id: null,
              provider: command.provider ?? "claude",
              label: "本机登录",
              logged_in: true,
              plan_label: "官方本机登录",
              buckets: [
                {
                  label: "近 5 小时",
                  source: "local_stats",
                  remaining_percent: null,
                  resets_at: null,
                  input_tokens: 12_400,
                  output_tokens: 1_850,
                  cache_read_tokens: 9_600,
                  cache_creation_tokens: 1_200,
                  has_token_usage: true,
                  turns: 4,
                },
                {
                  label: "近 7 天",
                  source: "local_stats",
                  remaining_percent: null,
                  resets_at: null,
                  input_tokens: 86_200,
                  output_tokens: 9_300,
                  cache_read_tokens: 64_100,
                  cache_creation_tokens: 4_800,
                  has_token_usage: true,
                  turns: 22,
                },
              ],
            },
          ],
        };
      case "test_proxy":
        return {
          type: "proxy_check",
          ok: true,
          exit_country: "US",
          latency_ms: 42,
          detail: "",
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
        lanFirst: patch.lanFirst ?? target.lanFirst,
        useRelay: patch.useRelay ?? target.useRelay,
        relayUrl: patch.relayUrl !== undefined ? patch.relayUrl.trim() || null : target.relayUrl,
      };
      saved = saved.map((hub) => (hub.hubId === hubId ? next : hub));
      return next;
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
