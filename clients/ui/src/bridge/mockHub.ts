// 浏览器模拟桥的 Hub 侧：本 Link 保存的 Hub、同机 Hub 启停、配对、Link 管理与 Hub 设置。

import type {
  Command,
  ErrorCode,
  ErrorPayload,
  Event,
  EventEnvelope,
  ExternalMcpServer,
  HubSettings,
  LinkInfo,
  Reply,
  ServerInfo,
} from "../protocol";
import type { HubEntry, HubNetworkPatch, LocalHubStatus } from "./interface";
import { MOCK_DATA_DIR, MOCK_LOG_PATH } from "./mockData";

export function mockError(code: ErrorCode, detail = ""): ErrorPayload {
  return { code, detail };
}

export const MOCK_HUB_ID = "mock-hub";
const FIRST_CODE = "ma1-mock-first";
const LINK_NAME = "MacBook Pro";

const stripRelayUrl = (raw: string): string | null =>
  raw.trim().split("?")[0]?.replace(/\/+$/, "") || null;

function cleanModels(raw: HubSettings["delegated_models"]): HubSettings["delegated_models"] {
  return Object.fromEntries(
    Object.entries(raw)
      .map(([k, ids]) => [k, [...new Set((ids ?? []).map((id) => id.trim()).filter(Boolean))]])
      .filter(([, ids]) => (ids as string[]).length > 0),
  );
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
    const num = value.replace(/[,_]/g, "");
    const scaled = /^([+]?([0-9]+\.?[0-9]*|\.[0-9]+)(?:e[+-]?\d+)?)\s*([km])$/i.exec(num);
    const tokens = scaled
      ? Math.round(Number(scaled[1]) * (scaled[3]?.toLowerCase() === "k" ? 1000 : 1e6))
      : /^\+?\d+$/.test(num)
        ? Number(num)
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

interface MockHub {
  running(): boolean;
  server(): ServerInfo;
  currentLink(): LinkInfo | null;
  listHubs(): HubEntry[];
  pairHub(code: string): HubEntry;
  removeHub(hubId: string): void;
  updateHubNetwork(hubId: string, patch: HubNetworkPatch): HubEntry;
  localHubStatus(): LocalHubStatus;
  startLocalHub(): void;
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
  const pairingCodes = new Set<string>();
  let selfId: string | null = null;
  let firstCodeUsed = false;
  let settings: HubSettings = {
    name: LINK_NAME,
    idle_minutes: 15,
    delegated_models: {},
    max_running_children: 32,
    relay_url: null,
    auto_compact: {},
    claude_cache_ttl: { main: "1h", subagent: "5m" },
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
  const self = () => links.find((l) => l.id === selfId) ?? null;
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
    saved = [...saved.filter((h) => h.hubId !== MOCK_HUB_ID), entry()];
    return entry();
  }

  function answer(command: Command): Reply | null {
    switch (command.type) {
      case "get_hub_settings":
        return { type: "hub_settings", ...settings };
      case "update_hub_settings": {
        const name = command.name?.trim() ?? settings.name;
        const minutes = command.idle_minutes ?? settings.idle_minutes;
        const maxChildren = command.max_running_children ?? settings.max_running_children;
        if (
          !name ||
          [...name].length > 32 ||
          !Number.isInteger(minutes) ||
          minutes < 0 ||
          minutes > 1440 ||
          !Number.isInteger(maxChildren) ||
          maxChildren < 1 ||
          maxChildren > 256
        )
          throw mockError("invalid_input", "名称、休眠时长或子代理并发上限无效");
        settings = {
          name,
          idle_minutes: minutes,
          delegated_models:
            command.delegated_models != null
              ? cleanModels(command.delegated_models)
              : settings.delegated_models,
          max_running_children: maxChildren,
          relay_url: command.relay_url != null ? cleanRelay(command.relay_url) : settings.relay_url,
          auto_compact:
            command.auto_compact != null
              ? cleanCompact(command.auto_compact)
              : settings.auto_compact,
          claude_cache_ttl: command.claude_cache_ttl ?? settings.claude_cache_ttl,
          browser_mcp_enabled: command.browser_mcp_enabled ?? settings.browser_mcp_enabled,
          model_prefs: {
            ...(settings.model_prefs ?? { by_provider: {} }),
            ...(command.hidden_models != null
              ? { hidden_models: cleanModels(command.hidden_models) }
              : {}),
            ...(command.pinned_models != null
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
      case "create_pairing_code": {
        if (!self()) throw mockError("unauthorized");
        const code = `ma1-${Math.random().toString(36).slice(2, 10)}`;
        pairingCodes.add(code);
        return {
          type: "pairing_code",
          code,
          expires_at: Math.floor(Date.now() / 1000) + 600,
        };
      }
      case "redeem_pairing_code": {
        const code = command.code.trim();
        if (!code || !pairingCodes.delete(code)) throw mockError("pairing_code_invalid");
        return { type: "paired", token: `tok-${Math.random().toString(36).slice(2, 14)}` };
      }
      case "revoke_link": {
        if (!self()) throw mockError("unauthorized");
        if (command.link_id === selfId) throw mockError("forbidden", "不能撤销当前正在使用的 Link");
        if (!links.some((l) => l.id === command.link_id))
          throw mockError("not_found", command.link_id);
        links = links.filter((l) => l.id !== command.link_id);
        return { type: "ok" };
      }
      case "list_external_mcps":
        return { type: "external_mcps", servers: externalMcps };
      case "save_external_mcp": {
        const clean = command.server.name.trim();
        if (!clean) throw mockError("invalid_input");
        externalMcps = [
          ...externalMcps.filter((m) => m.name !== clean && m.name !== command.previous_name),
          { ...command.server, name: clean },
        ];
        onInvalidate?.("mcps");
        return { type: "external_mcps", servers: externalMcps };
      }
      case "delete_external_mcp":
        externalMcps = externalMcps.filter((m) => m.name !== command.name);
        onInvalidate?.("mcps");
        return { type: "external_mcps", servers: externalMcps };
      default:
        return null;
    }
  }

  return {
    running: () => running,
    server: () => ({
      node_id: MOCK_HUB_ID,
      name: settings.name,
      version: "0.0.0-mock",
      platform: "macos",
      data_dir: MOCK_DATA_DIR,
      log_path: MOCK_LOG_PATH,
    }),
    currentLink: self,
    listHubs: () => [...saved],
    pairHub,
    removeHub: (hubId) => {
      saved = saved.filter((h) => h.hubId !== hubId);
    },
    updateHubNetwork: (hubId, patch) => {
      const target = saved.find((h) => h.hubId === hubId);
      if (!target) throw mockError("hub_not_found");
      if (
        patch.networkMode !== undefined &&
        patch.networkMode !== "auto" &&
        patch.networkMode !== "lan_only" &&
        patch.networkMode !== "relay_only"
      ) {
        throw mockError("invalid_input", "网络模式无效");
      }
      const nextRelay =
        patch.relayUrl !== undefined ? cleanRelay(patch.relayUrl ?? "") : target.relayUrl;
      const next: HubEntry = {
        ...target,
        networkMode: patch.networkMode ?? target.networkMode,
        relayUrl: nextRelay,
      };
      saved = saved.map((h) => (h.hubId === hubId ? next : h));
      if (next.networkMode !== target.networkMode || next.relayUrl !== target.relayUrl) {
        onRunningChange();
      }
      return next;
    },
    localHubStatus: () => ({
      supported: true,
      running,
      nodeId: MOCK_HUB_ID,
      pairingCode: running && !firstCodeUsed ? FIRST_CODE : null,
    }),
    startLocalHub: () => setRunning(true),
    answer,
  };
}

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

export function mockHistoryPage(
  history: EventEnvelope[],
  sessionId: string,
  before: number | null,
  limit: number,
) {
  if (!Number.isFinite(limit) || limit <= 0) {
    return { events: [], has_more: false };
  }
  const safeLimit = Math.floor(limit);
  const matched = history.filter(
    (e) => e.session_id === sessionId && (before === null || e.seq < before),
  );
  return {
    events: matched.length > safeLimit ? matched.slice(-safeLimit) : matched,
    has_more: matched.length > safeLimit,
  };
}
