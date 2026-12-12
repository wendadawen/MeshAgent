import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { ClientBridge, HubConnectionState, HubEntry } from "../src/bridge/interface";
import { mockError } from "../src/bridge/mockHub";
import type { Command, HubSettings, ProviderInfo, ProviderKind, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { VENDOR_NAME } from "../src/state/format";
import { switchHub, updateHubSettings } from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { Delegation } from "../src/views/settings/Delegation";
import { HubServicePage } from "../src/views/settings/HubPages";

afterEach(cleanup);

interface HubFixture {
  entry: HubEntry;
  settings: HubSettings;
  providers: ProviderInfo[];
}

function makeModel(id: string, label: string) {
  return {
    id,
    label,
    supports_image: true,
    effort: { levels: [], default_level: null },
    fast: { supported: false },
    thinking: { supported: false },
    context_tiers: [],
    context_limit: 200_000,
  };
}

function makeProvider(
  kind: ProviderKind,
  available: boolean,
  models: Array<[string, string]>,
): ProviderInfo {
  return {
    kind,
    label: VENDOR_NAME[kind],
    available,
    version: available ? "1.0.0" : null,
    protocol: "acp",
    default_model: models[0]?.[0] ?? null,
    models: models.map(([id, label]) => makeModel(id, label)),
    auto_compact: { mode: "cloud_managed" },
  };
}

function makeSettings(overrides: Partial<HubSettings> = {}): HubSettings {
  return {
    name: "Mac Studio",
    idle_minutes: 30,
    enabled_models: { codex: ["gpt-5.4"] },
    delegated_models: {},
    relay_url: "wss://relay.example.com",
    auto_compact: { claude: "85%" },
    ...overrides,
  };
}

function createControlledBridge(
  fixtures: Record<string, HubFixture>,
  hooks?: {
    onInvoke?: (hubId: string, command: Command) => Promise<Reply> | Reply | undefined;
  },
) {
  const listeners = new Set<
    (event: Parameters<Parameters<ClientBridge["subscribe"]>[0]>[0]) => void
  >();
  const states = new Map<string, HubConnectionState>();
  const updates: Array<{
    hubId: string;
    command: Extract<Command, { type: "update_hub_settings" }>;
  }> = [];

  const emitState = (hubId: string, connection: HubConnectionState) => {
    states.set(hubId, connection);
    for (const fn of listeners) fn({ kind: "state_changed", hubId, connection });
  };

  const bridge: ClientBridge = {
    capabilities: {
      platform: "macos",
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    },
    listHubs: async () => Object.values(fixtures).map((f) => f.entry),
    pairHub: async () => {
      throw mockError("unsupported");
    },
    removeHub: async () => undefined,
    updateHubNetwork: async (hubId, patch) => {
      const f = fixtures[hubId]!;
      f.entry = {
        ...f.entry,
        ...(patch.networkMode !== undefined ? { networkMode: patch.networkMode } : {}),
        ...(patch.relayUrl !== undefined ? { relayUrl: patch.relayUrl || null } : {}),
      };
      return f.entry;
    },
    connect: async (hubId) => {
      const f = fixtures[hubId]!;
      emitState(hubId, {
        state: "connected",
        via: "lan",
        latestSeq: 1,
        server: {
          hub_id: hubId,
          name: f.settings.name,
          version: "0.5.31",
          protocol_version: 4,
          platform: "macos",
          data_dir: "/tmp/mesh",
          log_path: "/tmp/mesh/server.log",
        },
      });
    },
    disconnect: async (hubId) => {
      emitState(hubId, { state: "disconnected", reason: null });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    invoke: async (hubId, command) => {
      const intercepted = await hooks?.onInvoke?.(hubId, command);
      if (intercepted) return intercepted;
      const f = fixtures[hubId]!;
      switch (command.type) {
        case "get_hub_settings":
          return { type: "hub_settings", ...f.settings };
        case "update_hub_settings": {
          updates.push({ hubId, command });
          f.settings = {
            name: command.name ?? f.settings.name,
            idle_minutes: command.idle_minutes ?? f.settings.idle_minutes,
            enabled_models: command.enabled_models ?? f.settings.enabled_models,
            delegated_models:
              command.delegated_models !== undefined
                ? command.delegated_models
                : f.settings.delegated_models,
            relay_url:
              command.relay_url !== null ? command.relay_url || null : f.settings.relay_url,
            auto_compact: command.auto_compact ?? f.settings.auto_compact,
          };
          return { type: "hub_settings", ...f.settings };
        }
        case "list_providers":
          return { type: "providers", providers: f.providers };
        case "list_sessions":
          return { type: "sessions", sessions: [] };
        case "current_link":
          return {
            type: "link",
            id: "link-admin",
            name: "Mac",
            level: "admin",
            paired_at: 1,
            last_seen_at: 1,
          };
        case "list_links":
          return { type: "links", links: [] };
        case "list_external_mcps":
          return { type: "external_mcps", servers: [] };
        case "list_processes":
          return { type: "processes", processes: [] };
        case "probe_provider_quotas":
          return { type: "quotas", quotas: [] };
        default:
          return { type: "ok" };
      }
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
    startLocalHub: async () => undefined,
    openExternal: async () => undefined,
    notify: () => undefined,
    syncNotifyPrefs: async () => undefined,
    onBackRequest: () => () => undefined,
    onHostResume: () => () => undefined,
    isIgnoringBatteryOptimizations: async () => true,
    requestIgnoreBatteryOptimizations: async () => undefined,
    requestCamera: async () => true,
    checkUpdate: async () => undefined,
    downloadUpdate: async () => undefined,
    installUpdate: async () => undefined,
    getUpdateState: async () => ({ status: "idle" }),
  };
  return { bridge, updates };
}

it("默认不授权且与 enabled_models 独立；授权、改其他设置、撤销到空均保持契约", async () => {
  const hubA: HubFixture = {
    entry: {
      hubId: "hub-a",
      name: "Mac Studio",
      lanUrls: ["ws://127.0.0.1:39771/ws"],
      relayUrl: "wss://relay.example.com",
      networkMode: "auto",
    },
    settings: makeSettings(),
    providers: [
      makeProvider("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
      makeProvider("claude", true, [["claude-sonnet-4-6", "Claude Sonnet 4.6"]]),
    ],
  };
  const { bridge, updates } = createControlledBridge({ "hub-a": hubA });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    render(<HubServicePage />);

    // 默认空授权：即使 enabled_models 已有 codex/gpt-5.4，也不会自动勾选。
    await screen.findByText("协作允许模型（已选 0）");
    const gptBox = screen.getByRole("checkbox", { name: "GPT-5.4" });
    expect(gptBox.getAttribute("aria-checked")).toBe("false");
    expect(screen.queryByLabelText("已授权模型")).toBeNull();
    expect(screen.queryByText(/并发|编组/)).toBeNull();

    // 用户亲自勾选后仅提交 delegated_models，保留其他设置。
    fireEvent.click(gptBox);
    await screen.findByText("协作允许模型（已选 1）");
    expect(gptBox.getAttribute("aria-checked")).toBe("true");
    const firstCmd = updates[0]?.command;
    expect(firstCmd?.delegated_models).toEqual({ codex: ["gpt-5.4"] });
    expect(firstCmd?.enabled_models).toBeNull();
    expect(firstCmd?.idle_minutes).toBeNull();
    expect(firstCmd?.relay_url).toBeNull();
    expect("auto_compact" in (firstCmd ?? {})).toBe(false);
    expect(hubA.settings.enabled_models).toEqual({ codex: ["gpt-5.4"] });
    expect(hubA.settings.auto_compact).toEqual({ claude: "85%" });
    expect(hubA.settings.idle_minutes).toBe(30);

    // 更新其他 Hub 设置时省略 delegated_models，绝不覆盖已有派工授权。
    await updateHubSettings({ idleMinutes: 60 });
    expect("delegated_models" in (updates[1]?.command ?? {})).toBe(false);
    expect(hubA.settings.idle_minutes).toBe(60);
    expect(hubA.settings.delegated_models).toEqual({ codex: ["gpt-5.4"] });

    // 撤销到空必须显式发送 {}，不扩大权限。
    fireEvent.click(screen.getByRole("button", { name: "撤销 Codex GPT-5.4" }));
    await screen.findByText("协作允许模型（已选 0）");
    expect(updates[2]?.command.delegated_models).toEqual({});
    expect(screen.getByRole("checkbox", { name: "GPT-5.4" }).getAttribute("aria-checked")).toBe(
      "false",
    );
  } finally {
    stop();
  }
});

it("保留并允许撤销失效、未安装与未探测模型；探测失败不静默丢授权", async () => {
  let failProbe = false;
  const hubA: HubFixture = {
    entry: {
      hubId: "hub-a",
      name: "Mac Studio",
      lanUrls: ["ws://127.0.0.1:39771/ws"],
      relayUrl: null,
      networkMode: "auto",
    },
    settings: makeSettings({
      delegated_models: {
        codex: ["gpt-5.4", "legacy-removed"],
        cursor: ["sonnet-4"],
        claude: ["claude-sonnet-4-6"],
      },
    }),
    providers: [
      makeProvider("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
      makeProvider("cursor", false, []),
    ],
  };
  const { bridge, updates } = createControlledBridge(
    { "hub-a": hubA },
    {
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "list_providers" && failProbe) {
          return Promise.reject(mockError("transport", "probe failed"));
        }
        return undefined;
      },
    },
  );
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    render(<HubServicePage />);

    await screen.findByText("协作允许模型（已选 4）");
    const chipList = screen.getByLabelText("已授权模型");
    expect(within(chipList).getByText("已失效")).toBeTruthy();
    expect(within(chipList).getByText("未安装")).toBeTruthy();
    expect(within(chipList).getByText("未检测到")).toBeTruthy();

    // 新增其他模型时绝不丢弃失效、未安装或未探测到的已有授权。
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await screen.findByText("协作允许模型（已选 5）");
    expect(hubA.settings.delegated_models).toEqual({
      codex: ["gpt-5.4", "legacy-removed", "o3"],
      cursor: ["sonnet-4"],
      claude: ["claude-sonnet-4-6"],
    });

    // 厂商探测失败刷新后不静默丢授权，也不发出写请求。
    const beforeRefreshWrites = updates.length;
    failProbe = true;
    fireEvent.click(screen.getAllByRole("button", { name: "刷新" })[0]!);
    await waitFor(() => expect(screen.getByText("协作允许模型（已选 5）")).toBeTruthy());
    expect(updates.length).toBe(beforeRefreshWrites);

    // 逐项撤销失效、未安装、未探测模型。
    fireEvent.click(screen.getByRole("button", { name: "撤销 Codex legacy-removed" }));
    await screen.findByText("协作允许模型（已选 4）");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Cursor sonnet-4" }));
    await screen.findByText("协作允许模型（已选 3）");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Claude Code claude-sonnet-4-6" }));
    await screen.findByText("协作允许模型（已选 2）");
    expect(hubA.settings.delegated_models).toEqual({ codex: ["gpt-5.4", "o3"] });
  } finally {
    stop();
  }
});

it("首屏读取失败禁止盲写，保存网络失败保持 Hub 已确认状态", async () => {
  let failLoad = true;
  let failSave = false;
  const hubA: HubFixture = {
    entry: {
      hubId: "hub-a",
      name: "Mac Studio",
      lanUrls: ["ws://127.0.0.1:39771/ws"],
      relayUrl: null,
      networkMode: "auto",
    },
    settings: makeSettings({ delegated_models: { codex: ["gpt-5.4"] } }),
    providers: [
      makeProvider("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
    ],
  };
  const { bridge, updates } = createControlledBridge(
    { "hub-a": hubA },
    {
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "get_hub_settings" && failLoad) {
          return Promise.reject(mockError("timeout", "settings timeout"));
        }
        if (cmd.type === "update_hub_settings" && failSave) {
          return Promise.reject(mockError("timeout", "write timeout"));
        }
        return undefined;
      },
    },
  );
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    render(<HubServicePage />);

    const errBanner = await screen.findByRole("alert");
    expect(errBanner.textContent).toContain("读取协作授权失败");
    expect(screen.queryByRole("checkbox")).toBeNull();

    // 重试成功后再允许编辑。
    failLoad = false;
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await screen.findByText("协作允许模型（已选 1）");

    // 写入网络失败不篡改界面勾选状态。
    failSave = true;
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    const saveAlert = await screen.findByRole("alert");
    expect(saveAlert.textContent).toContain("保存协作授权失败");
    expect(screen.getByRole("checkbox", { name: "o3" }).getAttribute("aria-checked")).toBe("false");
    expect(screen.getByRole("checkbox", { name: "GPT-5.4" }).getAttribute("aria-checked")).toBe(
      "true",
    );
    expect(updates.length).toBe(0);
  } finally {
    stop();
  }
});

it("切换 Hub 时作废在途旧请求，不串显也不串写到新主机", async () => {
  let resolveSlowSave: ((reply: Reply) => void) | null = null;
  const hubA: HubFixture = {
    entry: {
      hubId: "hub-a",
      name: "Hub A",
      lanUrls: ["ws://127.0.0.1:39771/ws"],
      relayUrl: null,
      networkMode: "auto",
    },
    settings: makeSettings({ name: "Hub A", delegated_models: { codex: ["gpt-5.4"] } }),
    providers: [
      makeProvider("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
    ],
  };
  const hubB: HubFixture = {
    entry: {
      hubId: "hub-b",
      name: "Hub B",
      lanUrls: ["ws://127.0.0.1:39772/ws"],
      relayUrl: null,
      networkMode: "auto",
    },
    settings: makeSettings({ name: "Hub B", delegated_models: { claude: ["claude-sonnet-4-6"] } }),
    providers: [makeProvider("claude", true, [["claude-sonnet-4-6", "Claude Sonnet 4.6"]])],
  };

  const { bridge, updates } = createControlledBridge(
    { "hub-a": hubA, "hub-b": hubB },
    {
      onInvoke: (hubId, cmd) => {
        if (hubId === "hub-a" && cmd.type === "update_hub_settings") {
          return new Promise<Reply>((resolve) => {
            resolveSlowSave = resolve;
          });
        }
        return undefined;
      },
    },
  );
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    render(<HubServicePage />);

    await screen.findByText("协作允许模型（已选 1）");
    expect(screen.getByRole("button", { name: "撤销 Codex GPT-5.4" })).toBeTruthy();

    // 在 Hub A 发起写请求但暂未返回。
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await waitFor(() => expect(resolveSlowSave).not.toBeNull());

    // 切换到 Hub B。
    await switchHub("hub-b");
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "撤销 Claude Code Claude Sonnet 4.6" }),
      ).toBeTruthy(),
    );
    expect(screen.queryByRole("button", { name: "撤销 Codex GPT-5.4" })).toBeNull();

    // Hub A 的迟到回包到达，不得覆盖 Hub B 的展示或状态。
    resolveSlowSave!({
      type: "hub_settings",
      ...hubA.settings,
      delegated_models: { codex: ["gpt-5.4", "o3"] },
    });
    await Promise.resolve();
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "撤销 Claude Code Claude Sonnet 4.6" }),
      ).toBeTruthy(),
    );
    expect(screen.queryByRole("button", { name: "撤销 Codex GPT-5.4" })).toBeNull();
    expect(updates.filter((u) => u.hubId === "hub-b")).toHaveLength(0);
    expect(hubB.settings.delegated_models).toEqual({ claude: ["claude-sonnet-4-6"] });
  } finally {
    stop();
  }
});

it("Delegation 纯 props 组件：非管理员只读，管理员可清空授权", () => {
  const onClear = vi.fn();
  const providers = [makeProvider("codex", true, [["gpt-5.4", "GPT-5.4"]])];
  const baseProps = {
    providers,
    vendorNames: VENDOR_NAME,
    delegatedModels: { codex: ["gpt-5.4"] },
    online: true,
    ready: true,
    loading: false,
    saving: false,
    refreshing: false,
    loadError: null,
    saveError: null,
    onToggle: vi.fn(),
    onClear,
    onRefresh: vi.fn(),
    onRetry: vi.fn(),
  };

  const { rerender } = render(<Delegation {...baseProps} canEdit={false} />);
  expect((screen.getByRole("checkbox", { name: "GPT-5.4" }) as HTMLButtonElement).disabled).toBe(
    true,
  );
  expect((screen.getByRole("button", { name: "清空授权" }) as HTMLButtonElement).disabled).toBe(
    true,
  );

  rerender(<Delegation {...baseProps} canEdit />);
  fireEvent.click(screen.getByRole("button", { name: "清空授权" }));
  expect(onClear).toHaveBeenCalledTimes(1);
});
