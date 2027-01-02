// 共享 ClientBridge 测试夹具工厂：集中维护默认能力与强类型桩实现，避免各单测重复手搓假桥导致字段漂移。

import type {
  BridgeCapabilities,
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  UpdateConfig,
  UpdateState,
} from "../../src/bridge/interface";
import type {
  Command,
  HubSettings,
  LinkInfo,
  ProviderInfo,
  Reply,
  ServerInfo,
  Session,
} from "../../src/protocol";

export const DEFAULT_TEST_CAPS: BridgeCapabilities = {
  platform: "macos",
  canStartLocalHub: false,
  canNativeNotify: false,
  nativeBackgroundNotify: false,
  canManageBatteryOptimization: false,
  canAutoUpdate: false,
  canScanQr: false,
  hasHardwareKeyboard: true,
  canNativeBrowser: false,
};

export function testCaps(patch?: Partial<BridgeCapabilities>): BridgeCapabilities {
  return { ...DEFAULT_TEST_CAPS, ...patch };
}

export const DEFAULT_TEST_UPDATE_STATE: UpdateState = {
  status: "idle",
  current: "0.6.5",
};

export const DEFAULT_TEST_UPDATE_CONFIG: UpdateConfig = {
  mode: "direct",
  customUrl: "",
  autoCheck: false,
};

export function testHub(hubId: string, name: string, patch?: Partial<HubEntry>): HubEntry {
  return {
    hubId,
    name,
    lanUrls: [`ws://127.0.0.1:4000/ws?hub=${hubId}`],
    relayUrl: null,
    networkMode: "auto",
    ...patch,
  };
}

export function testServerInfo(
  hubId: string,
  name: string,
  patch?: Partial<ServerInfo>,
): ServerInfo {
  return {
    node_id: hubId,
    name,
    version: "0.6.5",
    platform: "macos",
    data_dir: "/tmp/meshagent-test",
    log_path: "/tmp/meshagent-test/server.log",
    ...patch,
  };
}

export function testConnectedState(
  hubId: string,
  name: string,
  patch?: Partial<Extract<HubConnectionState, { state: "connected" }>>,
): Extract<HubConnectionState, { state: "connected" }> {
  return {
    state: "connected",
    server: testServerInfo(hubId, name),
    link: null,
    latestSeq: 1,
    latencyMs: 3,
    via: "lan",
    ...patch,
  };
}

export function testLink(id: string, name: string, patch?: Partial<LinkInfo>): LinkInfo {
  return { id, name, last_seen_at: 1, ...patch };
}

export function testHubSettings(name: string, patch?: Partial<HubSettings>): HubSettings {
  return {
    name,
    idle_minutes: 15,
    delegated_models: {},
    max_running_children: 32,
    auto_compact: {},
    claude_cache_ttl: { main: "1h", subagent: "5m" },
    browser_mcp_enabled: true,
    model_prefs: { by_provider: {} },
    relay_url: null,
    ...patch,
  };
}

export interface DefaultReplyContext {
  name?: string;
  sessions?: Session[];
  providers?: ProviderInfo[];
  links?: LinkInfo[];
  settings?: Partial<HubSettings>;
}

/** 为测试桩提供最常见的初始化只读指令默认回包。 */
export function defaultHubReply(command: Command, ctx: DefaultReplyContext = {}): Reply {
  switch (command.type) {
    case "set_focus":
      return { type: "focused", seq: 0 };
    case "send_message":
    case "promote_queued_message":
      return { type: "message_accepted", queued: false };
    case "list_sessions":
      return { type: "sessions", sessions: ctx.sessions ?? [] };
    case "list_providers":
      return { type: "providers", providers: ctx.providers ?? [] };
    case "get_hub_settings":
      return { type: "hub_settings", ...testHubSettings(ctx.name ?? "Hub", ctx.settings) };
    case "list_links":
      return { type: "links", links: ctx.links ?? [] };
    case "list_external_mcps":
      return { type: "external_mcps", servers: [] };
    case "list_pending":
      return { type: "pending", approvals: [], questions: [] };
    case "get_collab_snapshot":
      return { type: "collab_snapshot", collab: [] };
    case "list_processes":
      return { type: "processes", processes: [] };
    case "probe_provider_quotas":
      return { type: "quotas", quotas: [] };
    default:
      return { type: "ok" };
  }
}

export type TestBridgeOverrides = Partial<Omit<ClientBridge, "capabilities">> & {
  capabilities?: Partial<BridgeCapabilities>;
  /** 可选基底桥（如 `createMockBridge()`），会在默认桩之后叠加，再被显式覆写覆盖。 */
  base?: ClientBridge;
};

/** 创建强类型测试用 `ClientBridge`，支持按需覆写能力位与任意方法并直接推送事件。 */
export function createTestBridge(overrides: TestBridgeOverrides = {}) {
  const { capabilities: capPatch, base, ...rest } = overrides;
  const listeners = new Set<(event: BridgeEvent) => void>();
  const noop = async () => undefined;
  const defaultHub = testHub("hub-test", "测试 Hub");

  const defaults: ClientBridge = {
    capabilities: DEFAULT_TEST_CAPS,
    listHubs: async () => [],
    pairHub: async () => defaultHub,
    removeHub: noop,
    updateHubNetwork: async () => defaultHub,
    connect: noop,
    disconnect: noop,
    getHubState: async () => ({ state: "disconnected", reason: null }),
    invoke: async (_hubId, command) => defaultHubReply(command),
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    onBackRequest: () => () => undefined,
    onHostResume: () => () => undefined,
    localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
    startLocalHub: noop,
    notify: noop,
    takePendingNotification: async () => null,
    syncNotifyPrefs: noop,
    isIgnoringBatteryOptimizations: async () => true,
    requestIgnoreBatteryOptimizations: noop,
    requestCamera: async () => true,
    openExternal: noop,
    getUpdateState: async () => DEFAULT_TEST_UPDATE_STATE,
    checkUpdate: async () => DEFAULT_TEST_UPDATE_STATE,
    installUpdate: noop,
    getUpdateConfig: async () => DEFAULT_TEST_UPDATE_CONFIG,
    setUpdateConfig: async (input) => ({ ...input }),
  };

  const bridge: ClientBridge = {
    ...defaults,
    ...base,
    subscribe: defaults.subscribe,
    ...rest,
    capabilities: {
      ...(base?.capabilities ?? DEFAULT_TEST_CAPS),
      ...capPatch,
    },
  };

  const emit = (event: BridgeEvent) => {
    for (const fn of listeners) fn(event);
  };

  return { bridge, emit, listeners };
}
