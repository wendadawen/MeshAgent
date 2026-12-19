// 浏览器模拟桥的 Hub 侧：本 Link 保存的 Hub、同机 Hub 启停、配对、Link 管理、Hub 设置与外置 MCP。

import type {
  Command,
  Event,
  EventEnvelope,
  ErrorCode,
  ErrorPayload,
  ExternalMcpServer,
  HubSettings,
  LinkInfo,
  Reply,
  ServerInfo,
} from "../protocol";
import type { HubEntry, HubNetworkPatch, LocalHubStatus } from "./interface";

/** 模拟桥与真实通信桥一致，失败时以错误载荷拒绝。 */
export function mockError(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

export const MOCK_HUB_ID = "mock-hub";
const FIRST_CODE = "ma1-mock-first";
const LINK_NAME = "MacBook Pro";
const RESERVED_MCP_TEAM = /^mesh_team($|[_-])/;
const RESERVED_MCP_BG = /^mesh_bg($|[_-])/;
const RESERVED_MCP_BROWSER = /^browser($|[_-])/;

function stripRelayUrl(raw: string): string | null {
  return raw.trim().split("?")[0]?.replace(/\/+$/, "") || null;
}

function cleanModels(
  raw: HubSettings["delegated_models"],
  keepEmpty = false,
): HubSettings["delegated_models"] {
  const entries = Object.entries(raw)
    .map(([k, ids]) => [k, [...new Set((ids ?? []).map((id) => id.trim()).filter(Boolean))]])
    .filter(([, ids]) => keepEmpty || (ids as string[]).length > 0);
  return Object.fromEntries(entries);
}

function cleanCompact(raw: HubSettings["auto_compact"]): HubSettings["auto_compact"] {
  const out: HubSettings["auto_compact"] = {};
  for (const key of Object.keys(raw) as (keyof typeof raw)[]) {
    const value = raw[key]?.trim();
    if (!value) continue;
    if (key === "mock") {
      out[key] = value;
      continue;
    }
    if (key === "agy") throw mockError("invalid_input", "该厂商不支持自定义自动压缩阈值");
    if (value.toLowerCase() === "off") {
      out[key] = "off";
      continue;
    }
    const percent = /^\+?(\d+)\s*%$/.exec(value);
    if (percent && Number(percent[1]) >= 1 && Number(percent[1]) <= 100) {
      out[key] = `${Number(percent[1])}%`;
      continue;
    }
    const number = value.replace(/[,_]/g, "");
    const scaled = /^([+]?([0-9]+\.?[0-9]*|\.[0-9]+)(?:e[+-]?\d+)?)\s*([km])$/i.exec(number);
    const tokens = scaled
      ? Math.round(Number(scaled[1]) * (scaled[3]?.toLowerCase() === "k" ? 1000 : 1e6))
      : /^\+?\d+$/.test(number)
        ? Number(number)
        : 0;
    if (tokens < (key === "claude" ? 100000 : 1000) || tokens > 100000000)
      throw mockError("invalid_input", "自动压缩策略无效");
    out[key] = String(tokens);
  }
  return out;
}

function cleanRelay(raw: string): string | null {
  const url = raw.trim();
  if (!url) return null;
  try {
    const parsed = new URL(url);
    const local = /^(?:localhost|127(?:\.\d+){3}|\[::1\])$/i.test(parsed.hostname);
    if (
      !/^wss?:\/\//.test(url) ||
      /[#\s]/.test(url) ||
      parsed.username ||
      parsed.password ||
      parsed.port === "0" ||
      (parsed.protocol === "ws:" && !local)
    )
      throw mockError("invalid_input");
    return stripRelayUrl(url);
  } catch {
    throw mockError("invalid_input", "中继地址无效");
  }
}

export interface MockHub {
  running(): boolean;
  server(): ServerInfo;
  currentLink(): LinkInfo | null;
  listHubs(): HubEntry[];
  pairHub(code: string): HubEntry;
  removeHub(hubId: string): void;
  updateHubNetwork(hubId: string, patch: HubNetworkPatch): HubEntry;
  localHubStatus(): LocalHubStatus;
  startLocalHub(): void;
  /** Hub 侧指令；不归 Hub 侧处理的返回 null。 */
  answer(command: Command): Reply | null;
}

export function createMockHub(
  onRunningChange: () => void,
  onInvalidate?: (scope: "mcps") => void,
): MockHub {
  let running = true;
  let saved: HubEntry[] = [];
  let links: LinkInfo[] = [];
  let externalMcps: ExternalMcpServer[] = [];
  let selfId: string | null = null;
  let firstCodeUsed = false;
  let settings: HubSettings = {
    name: LINK_NAME,
    idle_minutes: 15,
    delegated_models: {},
    relay_url: null,
    auto_compact: {},
    browser_mcp_enabled: true,
    model_prefs: { by_provider: {} },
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
    const link: LinkInfo = { id: crypto.randomUUID(), name: LINK_NAME, last_seen_at: Date.now() };
    links = [...links, link];
    selfId = link.id;
    saved = [...saved.filter((hub) => hub.hubId !== MOCK_HUB_ID), entry()];
    return entry();
  }

  function answer(command: Command): Reply | null {
    switch (command.type) {
      case "get_hub_settings":
        return { type: "hub_settings", ...settings };
      case "update_hub_settings": {
        const name = command.name?.trim() ?? settings.name;
        const minutes = command.idle_minutes ?? settings.idle_minutes;
        if (
          !name ||
          [...name].length > 32 ||
          !Number.isInteger(minutes) ||
          minutes < 0 ||
          minutes > 1440
        )
          throw mockError("invalid_input", "名称或休眠时长无效");
        settings = {
          name,
          idle_minutes: minutes,
          delegated_models:
            command.delegated_models != null
              ? cleanModels(command.delegated_models)
              : settings.delegated_models,
          relay_url: command.relay_url != null ? cleanRelay(command.relay_url) : settings.relay_url,
          auto_compact:
            command.auto_compact != null
              ? cleanCompact(command.auto_compact)
              : settings.auto_compact,
          browser_mcp_enabled: command.browser_mcp_enabled ?? settings.browser_mcp_enabled,
          model_prefs: {
            ...(settings.model_prefs ?? { by_provider: {} }),
            ...(command.hidden_models !== undefined
              ? { hidden_models: cleanModels(command.hidden_models) }
              : {}),
            ...(command.pinned_models !== undefined
              ? { pinned_models: cleanModels(command.pinned_models) }
              : {}),
          },
        };
        return { type: "hub_settings", ...settings };
      }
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
      case "rename_current_link": {
        links = links.map((l) => (l.id === selfId ? { ...l, name: command.name.trim() } : l));
        const link = self();
        if (!link) throw mockError("unauthorized");
        return { type: "link", ...link };
      }
      case "create_pairing_code":
        if (!self()) throw mockError("unauthorized");
        return {
          type: "pairing_code",
          code: `ma1-${Math.random().toString(36).slice(2, 10)}`,
          expires_at: Math.floor(Date.now() / 1000) + 600,
        };
      case "revoke_link": {
        if (!self()) throw mockError("unauthorized");
        if (command.link_id === selfId)
          throw mockError("invalid_input", "不能踢掉当前正在使用的 Link");
        if (!links.some((l) => l.id === command.link_id))
          throw mockError("not_found", command.link_id);
        links = links.filter((l) => l.id !== command.link_id);
        return { type: "ok" };
      }
      case "list_external_mcps":
        return { type: "external_mcps", servers: externalMcps };
      case "save_external_mcp": {
        const clean = command.server.name.trim();
        const lower = clean.toLowerCase();
        if (!clean) throw mockError("invalid_input", "MCP 名称不能为空");
        if (RESERVED_MCP_TEAM.test(lower))
          throw mockError("invalid_input", "mesh_team 为内置总控保留名称");
        if (RESERVED_MCP_BG.test(lower))
          throw mockError("invalid_input", "mesh_bg 为内置后台任务保留名称");
        if (RESERVED_MCP_BROWSER.test(lower))
          throw mockError("invalid_input", "browser 为内置浏览器保留名称");
        externalMcps = [
          ...externalMcps.filter((m) => m.name !== clean),
          { ...command.server, name: clean },
        ].sort((a, b) => a.name.localeCompare(b.name));
        onInvalidate?.("mcps");
        return { type: "external_mcps", servers: externalMcps };
      }
      case "delete_external_mcp": {
        if (!externalMcps.some((m) => m.name === command.name)) throw mockError("not_found");
        externalMcps = externalMcps.filter((m) => m.name !== command.name);
        onInvalidate?.("mcps");
        return { type: "external_mcps", servers: externalMcps };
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
      version: "0.8.0",
      platform: "macos",
      data_dir: "/Users/me/.meshagent/v4",
      log_path: "/Users/me/.meshagent/v4/server.log",
    }),
    currentLink: self,
    listHubs: () => [...saved],
    pairHub,
    removeHub: (hubId) => {
      saved = saved.filter((hub) => hub.hubId !== hubId);
    },
    updateHubNetwork: (hubId, patch) => {
      const target = saved.find((hub) => hub.hubId === hubId);
      if (!target) throw mockError("hub_not_found");
      const relayUrl =
        patch.relayUrl !== undefined ? stripRelayUrl(patch.relayUrl ?? "") : target.relayUrl;
      const next: HubEntry = {
        ...target,
        networkMode: patch.networkMode ?? target.networkMode,
        relayUrl,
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

/** 与 Hub 一样，只返回仍需真人处理的请求，不读取模拟历史。 */
export function mockPending(
  runs: ReadonlyMap<string, { pending?: Event }>,
  archived: (id: string) => boolean,
): Reply {
  const reply: Extract<Reply, { type: "pending" }> = {
    type: "pending",
    approvals: [],
    questions: [],
  };
  for (const [id, { pending }] of runs) {
    if (archived(id)) continue;
    if (pending?.type === "approval_requested") reply.approvals.push(pending.request);
    if (pending?.type === "question_requested" && !pending.request.awaiting_parent)
      reply.questions.push(pending.request);
  }
  return reply;
}

/** 同一 get_session 请求依靠游标区分首屏详情与轻量历史页。 */
export function mockHistoryPage(
  history: EventEnvelope[],
  sessionId: string,
  before: number | null,
  limit: number,
) {
  const matched = history.filter(
    (e) => e.session_id === sessionId && (before === null || e.seq < before),
  );
  return {
    events: matched.length > limit ? matched.slice(-limit) : matched,
    has_more: matched.length > limit,
  };
}
