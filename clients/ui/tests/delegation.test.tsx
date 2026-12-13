import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { ClientBridge, HubConnectionState, HubEntry } from "../src/bridge/interface";
import { mockError } from "../src/bridge/mockHub";
import type {
  Command,
  EventEnvelope,
  HubSettings,
  ProviderInfo,
  ProviderKind,
  Reply,
} from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { VENDOR_NAME } from "../src/state/format";
import { switchHub, updateHubSettings } from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { AgentsPage } from "../src/views/settings/AgentPages";
import { Delegation } from "../src/views/settings/Delegation";
import { HubServicePage } from "../src/views/settings/HubPages";

afterEach(() => {
  cleanup();
  useMesh.setState({
    hubId: null,
    idleMinutes: null,
    delegatedModels: {},
    providers: [],
    currentLink: null,
    connection: { state: "disconnected", reason: null },
  });
});

interface Fixture {
  entry: HubEntry;
  settings: HubSettings;
  providers: ProviderInfo[];
}

const prov = (
  kind: ProviderKind,
  available: boolean,
  models: [string, string][],
): ProviderInfo => ({
  kind,
  label: VENDOR_NAME[kind],
  available,
  version: available ? "1.0.0" : null,
  protocol: "acp",
  default_model: models[0]?.[0] ?? null,
  models: models.map(([id, label]) => ({
    id,
    label,
    supports_image: true,
    effort: { levels: [], default_level: null },
    fast: { supported: false },
    thinking: { supported: false },
    context_tiers: [],
    context_limit: 200_000,
  })),
  auto_compact: { mode: "cloud_managed" },
});

const fixture = (
  hubId: string,
  settings: Partial<HubSettings>,
  providers: ProviderInfo[],
): Fixture => ({
  entry: {
    hubId,
    name: settings.name ?? hubId,
    lanUrls: ["ws://127.0.0.1:39771/ws"],
    relayUrl: null,
    networkMode: "auto",
  },
  settings: {
    name: settings.name ?? hubId,
    idle_minutes: 30,
    enabled_models: { codex: ["gpt-5.4"] },
    delegated_models: {},
    relay_url: "wss://relay.example.com",
    auto_compact: { claude: "85%" },
    ...settings,
  },
  providers,
});

function makeBridge(
  hubs: Record<string, Fixture>,
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined,
) {
  type Listener = Parameters<ClientBridge["subscribe"]>[0];
  const listeners = new Set<Listener>();
  const states = new Map<string, HubConnectionState>();
  const updates: { hubId: string; cmd: Extract<Command, { type: "update_hub_settings" }> }[] = [];
  const emit = (ev: Parameters<Listener>[0]) => listeners.forEach((fn) => fn(ev));
  const noop = async () => undefined;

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
    listHubs: async () => Object.values(hubs).map((h) => h.entry),
    pairHub: async () => {
      throw mockError("unsupported");
    },
    removeHub: noop,
    updateHubNetwork: async (hubId, patch) => {
      hubs[hubId]!.entry = {
        ...hubs[hubId]!.entry,
        relayUrl: patch.relayUrl ?? hubs[hubId]!.entry.relayUrl,
      };
      return hubs[hubId]!.entry;
    },
    connect: async (hubId) => {
      const conn: HubConnectionState = {
        state: "connected",
        via: "lan",
        latestSeq: 1,
        server: {
          hub_id: hubId,
          name: hubs[hubId]!.settings.name,
          version: "0.5.31",
          protocol_version: 4,
          platform: "macos",
          data_dir: "/tmp/mesh",
          log_path: "/tmp/mesh/server.log",
        },
      };
      states.set(hubId, conn);
      emit({ kind: "state_changed", hubId, connection: conn });
    },
    disconnect: async (hubId) => {
      const conn: HubConnectionState = { state: "disconnected", reason: null };
      states.set(hubId, conn);
      emit({ kind: "state_changed", hubId, connection: conn });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    invoke: async (hubId, cmd) => {
      const hit = await onInvoke?.(hubId, cmd);
      if (hit) return hit;
      const h = hubs[hubId]!;
      switch (cmd.type) {
        case "get_hub_settings":
          return { type: "hub_settings", ...h.settings };
        case "update_hub_settings":
          updates.push({ hubId, cmd });
          h.settings = {
            name: cmd.name ?? h.settings.name,
            idle_minutes: cmd.idle_minutes ?? h.settings.idle_minutes,
            enabled_models: cmd.enabled_models ?? h.settings.enabled_models,
            delegated_models: cmd.delegated_models ?? h.settings.delegated_models,
            relay_url: cmd.relay_url !== null ? cmd.relay_url || null : h.settings.relay_url,
            auto_compact: cmd.auto_compact ?? h.settings.auto_compact,
          };
          return { type: "hub_settings", ...h.settings };
        case "list_providers":
          return { type: "providers", providers: h.providers };
        case "list_sessions":
          return { type: "sessions", sessions: [] };
        case "current_link":
          return {
            type: "link",
            id: "l1",
            name: "Mac",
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
    subscribe: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
    startLocalHub: noop,
    openExternal: noop,
    notify: () => undefined,
    syncNotifyPrefs: noop,
    onBackRequest: () => () => undefined,
    onHostResume: () => () => undefined,
    isIgnoringBatteryOptimizations: async () => true,
    requestIgnoreBatteryOptimizations: noop,
    requestCamera: async () => true,
    checkUpdate: noop,
    downloadUpdate: noop,
    installUpdate: noop,
    getUpdateState: async () => ({ status: "idle" }),
  };

  const pushEvent = (hubId: string, envelope: EventEnvelope) =>
    emit({ kind: "event", hubId, envelope });
  return { bridge, updates, pushEvent };
}

it("默认不授权且与 enabled_models 独立；改其他设置不丢授权；撤到空发 {} 并同步他端撤权", async () => {
  const hubA = fixture("hub-a", {}, [
    prov("codex", true, [
      ["gpt-5.4", "GPT-5.4"],
      ["o3", "o3"],
    ]),
  ]);
  const { bridge, updates, pushEvent } = makeBridge({ "hub-a": hubA });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(30));
    const hubView = render(<HubServicePage />);
    expect(screen.queryByText(/协作允许模型/)).toBeNull();
    hubView.unmount();

    render(<AgentsPage onOpen={() => {}} />);

    expect(screen.getByText("协作允许模型（已选 0）")).toBeTruthy();
    expect(screen.queryByText(/与“模型显示”独立/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "查看说明" }));
    expect(screen.getByText(/与“模型显示”独立/)).toBeTruthy();
    const gpt = screen.getByRole("checkbox", { name: "GPT-5.4" });
    expect(gpt.getAttribute("aria-checked")).toBe("false");

    // 勾选授权仅写 delegated_models，保留其他设置。
    fireEvent.click(gpt);
    await screen.findByText("协作允许模型（已选 1）");
    expect(updates[0]?.cmd).toMatchObject({
      delegated_models: { codex: ["gpt-5.4"] },
      enabled_models: null,
      idle_minutes: null,
      relay_url: null,
    });
    expect("auto_compact" in (updates[0]?.cmd ?? {})).toBe(false);
    expect(hubA.settings.auto_compact).toEqual({ claude: "85%" });

    // 修改其他设置不带 delegated_models，不丢派工授权。
    await updateHubSettings({ idleMinutes: 60 });
    expect("delegated_models" in (updates[1]?.cmd ?? {})).toBe(false);
    expect(hubA.settings.delegated_models).toEqual({ codex: ["gpt-5.4"] });

    // 另一台设备撤销授权并通过 hub_invalidated(settings) 广播后自动同步。
    hubA.settings.delegated_models = { codex: ["o3"] };
    pushEvent("hub-a", {
      seq: 2,
      ts: 2,
      session_id: null,
      event: { type: "hub_invalidated", scope: "settings" },
    });
    await waitFor(() =>
      expect(screen.getByRole("checkbox", { name: "o3" }).getAttribute("aria-checked")).toBe(
        "true",
      ),
    );
    expect(screen.getByRole("checkbox", { name: "GPT-5.4" }).getAttribute("aria-checked")).toBe(
      "false",
    );

    // 撤销到空显式提交 {}，绝不扩大权限。
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await screen.findByText("协作允许模型（已选 0）");
    expect(updates[2]?.cmd.delegated_models).toEqual({});
  } finally {
    stop();
  }
});

it("展示并允许撤销失效、未安装与未探测模型，探测失败不静默丢授权", async () => {
  const hubA = fixture(
    "hub-a",
    { delegated_models: { codex: ["gpt-5.4", "legacy-1"], cursor: ["sonnet-4"], claude: ["c-4"] } },
    [
      prov("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
      prov("cursor", false, []),
    ],
  );
  const { bridge } = makeBridge({ "hub-a": hubA });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(30));
    render(<AgentsPage onOpen={() => {}} />);

    expect(screen.getByText("协作允许模型（已选 4）")).toBeTruthy();
    expect(screen.getByText("已失效")).toBeTruthy();
    expect(screen.getAllByText("未安装").length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText("未检测到")).toBeTruthy();

    // 勾选新模型时保留失效/未安装/未探测授权。
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await screen.findByText("协作允许模型（已选 5）");
    expect(hubA.settings.delegated_models).toEqual({
      codex: ["gpt-5.4", "legacy-1", "o3"],
      cursor: ["sonnet-4"],
      claude: ["c-4"],
    });

    // 逐个撤销失效、未安装、未探测项。
    fireEvent.click(screen.getByRole("button", { name: "撤销 Codex legacy-1" }));
    await screen.findByText("协作允许模型（已选 4）");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Cursor sonnet-4" }));
    await screen.findByText("协作允许模型（已选 3）");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Claude Code c-4" }));
    await screen.findByText("协作允许模型（已选 2）");
    expect(hubA.settings.delegated_models).toEqual({ codex: ["gpt-5.4", "o3"] });
  } finally {
    stop();
  }
});

it("设置读取失败禁止盲写，保存网络失败保持 Hub 已确认状态", async () => {
  let failGet = true;
  let failSave = false;
  const hubA = fixture("hub-a", { delegated_models: { codex: ["gpt-5.4"] } }, [
    prov("codex", true, [
      ["gpt-5.4", "GPT-5.4"],
      ["o3", "o3"],
    ]),
  ]);
  const { bridge, updates } = makeBridge({ "hub-a": hubA }, (_id, cmd) => {
    if (cmd.type === "get_hub_settings" && failGet) return Promise.reject(mockError("timeout"));
    if (cmd.type === "update_hub_settings" && failSave) return Promise.reject(mockError("timeout"));
    return undefined;
  });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    render(<AgentsPage onOpen={() => {}} />);
    expect(screen.getByText("等待同步 Hub 设置…")).toBeTruthy();
    expect(screen.queryByRole("checkbox")).toBeNull();

    // 恢复同步后，写入失败不篡改勾选态。
    failGet = false;
    useMesh.setState({ idleMinutes: 30, delegatedModels: { codex: ["gpt-5.4"] } });
    await screen.findByText("协作允许模型（已选 1）");
    failSave = true;
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await waitFor(() =>
      expect((screen.getByRole("checkbox", { name: "o3" }) as HTMLButtonElement).disabled).toBe(
        false,
      ),
    );
    expect(screen.getByRole("checkbox", { name: "o3" }).getAttribute("aria-checked")).toBe("false");
    expect(updates).toHaveLength(0);
  } finally {
    stop();
  }
});

it("切换 Hub 清空旧设置并作废在途旧写回包，不串显不串写", async () => {
  let resolveSlow: ((r: Reply) => void) | null = null;
  const hubA = fixture("hub-a", { delegated_models: { codex: ["gpt-5.4"] } }, [
    prov("codex", true, [
      ["gpt-5.4", "GPT-5.4"],
      ["o3", "o3"],
    ]),
  ]);
  const hubB = fixture("hub-b", { delegated_models: { claude: ["c-4"] } }, [
    prov("claude", true, [["c-4", "Claude 4"]]),
  ]);
  const { bridge, updates } = makeBridge({ "hub-a": hubA, "hub-b": hubB }, (hubId, cmd) => {
    if (hubId === "hub-a" && cmd.type === "update_hub_settings") {
      return new Promise<Reply>((resolve) => {
        resolveSlow = resolve;
      });
    }
    return undefined;
  });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(30));
    render(<AgentsPage onOpen={() => {}} />);
    expect(screen.getByRole("checkbox", { name: "GPT-5.4" }).getAttribute("aria-checked")).toBe(
      "true",
    );

    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await waitFor(() => expect(resolveSlow).not.toBeNull());

    await switchHub("hub-b");
    await waitFor(() =>
      expect(screen.getByRole("checkbox", { name: "Claude 4" }).getAttribute("aria-checked")).toBe(
        "true",
      ),
    );

    // Hub A 迟到回包不得覆盖 Hub B。
    resolveSlow!({
      type: "hub_settings",
      ...hubA.settings,
      delegated_models: { codex: ["gpt-5.4", "o3"] },
    });
    await Promise.resolve();
    expect(useMesh.getState().delegatedModels).toEqual({ claude: ["c-4"] });
    expect(updates.filter((u) => u.hubId === "hub-b")).toHaveLength(0);
  } finally {
    stop();
  }
});

it("Delegation 纯 props 组件：不可编辑态只读，可编辑态可清空", () => {
  const onClear = vi.fn();
  const base = {
    providers: [prov("codex", true, [["gpt-5.4", "GPT-5.4"]])],
    vendorNames: VENDOR_NAME,
    delegatedModels: { codex: ["gpt-5.4"] },
    ready: true,
    busy: false,
    onToggle: vi.fn(),
    onClear,
  };
  const { rerender } = render(<Delegation {...base} canEdit={false} />);
  expect((screen.getByRole("checkbox", { name: "GPT-5.4" }) as HTMLButtonElement).disabled).toBe(
    true,
  );
  expect((screen.getByRole("button", { name: "清空" }) as HTMLButtonElement).disabled).toBe(true);
  rerender(<Delegation {...base} canEdit />);
  fireEvent.click(screen.getByRole("button", { name: "清空" }));
  expect(onClear).toHaveBeenCalledTimes(1);
});
