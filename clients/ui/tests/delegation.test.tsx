import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { HubEntry } from "../src/bridge/interface";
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
import { VENDOR_NAME } from "../src/lib/format";
import { switchHub, updateHubSettings } from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { AgentsPage } from "../src/views/settings/AgentPages";
import { Delegation } from "../src/views/settings/Delegation";
import { HubServicePage } from "../src/views/settings/HubPages";
import { testConnectedState, testHub, testHubSettings, testLink } from "./fixtures/bridge";
import { testModel } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

afterEach(() => {
  cleanup();
  useMesh.setState({
    hubId: null,
    idleMinutes: null,
    delegatedModels: {},
    maxRunningChildren: null,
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
  native_steer: false,
  native_compact: false,
  models: models.map(([id, label]) => testModel(id, label)),
  auto_compact: { mode: "fixed_default", default_label: "~512K" },
});

const fixture = (
  hubId: string,
  settings: Partial<HubSettings>,
  providers: ProviderInfo[],
): Fixture => ({
  entry: testHub(hubId, settings.name ?? hubId, { lanUrls: ["ws://127.0.0.1:39771/ws"] }),
  settings: testHubSettings(settings.name ?? hubId, {
    idle_minutes: 30,
    relay_url: "wss://relay.example.com",
    auto_compact: { claude: "85%" },
    ...settings,
  }),
  providers,
});

function makeBridge(
  hubs: Record<string, Fixture>,
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined,
) {
  const updates: { hubId: string; cmd: Extract<Command, { type: "update_hub_settings" }> }[] = [];
  const h = createMultiHubHarness({
    hubs: Object.values(hubs).map((x) => x.entry),
    providersByHub: Object.fromEntries(Object.entries(hubs).map(([k, v]) => [k, v.providers])),
    connectState: (hubId) =>
      testConnectedState(hubId, hubs[hubId]!.settings.name, {
        latencyMs: 1,
        link: testLink("l1", "Mac"),
      }),
    bridge: {
      pairHub: async () => {
        throw mockError("unsupported");
      },
    },
    onInvoke: async (hubId, cmd) => {
      const hit = await onInvoke?.(hubId, cmd);
      if (hit) return hit;
      const fix = hubs[hubId]!;
      if (cmd.type === "get_hub_settings") {
        return { type: "hub_settings", ...fix.settings };
      }
      if (cmd.type === "update_hub_settings") {
        updates.push({ hubId, cmd });
        fix.settings = {
          ...fix.settings,
          name: cmd.name ?? fix.settings.name,
          idle_minutes: cmd.idle_minutes ?? fix.settings.idle_minutes,
          delegated_models: cmd.delegated_models ?? fix.settings.delegated_models,
          max_running_children: cmd.max_running_children ?? fix.settings.max_running_children,
          relay_url: cmd.relay_url !== null ? cmd.relay_url || null : fix.settings.relay_url,
          auto_compact: cmd.auto_compact ?? fix.settings.auto_compact,
          browser_mcp_enabled: cmd.browser_mcp_enabled ?? fix.settings.browser_mcp_enabled,
        };
        return { type: "hub_settings", ...fix.settings };
      }
      return undefined;
    },
  });
  const pushEvent = (hubId: string, envelope: EventEnvelope) =>
    h.emit({ kind: "envelope", hubId, envelope });
  return { bridge: h.bridge, updates, pushEvent };
}

it("默认不授权且与模型显示独立；改其他设置不丢授权；撤到空发 {} 并同步他端撤权", async () => {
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

    expect(screen.getByText("协作允许模型 · 默认全部禁止")).toBeTruthy();
    expect(screen.queryByText(/与“模型显示”独立/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "查看说明" }));
    expect(screen.getByText(/与“模型显示”独立/)).toBeTruthy();
    const gpt = screen.getByRole("checkbox", { name: "GPT-5.4" });
    expect(gpt.getAttribute("aria-checked")).toBe("false");

    // 勾选授权仅写 delegated_models，保留其他设置。
    fireEvent.click(gpt);
    await screen.findByText("协作允许模型 · 已授权 1 个模型");
    expect(updates[0]?.cmd).toMatchObject({
      delegated_models: { codex: ["gpt-5.4"] },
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
    await screen.findByText("协作允许模型 · 默认全部禁止");
    expect(updates[2]?.cmd.delegated_models).toEqual({});
  } finally {
    stop();
  }
});

it("展示并允许撤销失效、未安装与未探测模型，探测失败不静默丢授权", async () => {
  const hubA = fixture(
    "hub-a",
    { delegated_models: { codex: ["gpt-5.4", "legacy-1"], agy: ["sonnet-4"], claude: ["c-4"] } },
    [
      prov("codex", true, [
        ["gpt-5.4", "GPT-5.4"],
        ["o3", "o3"],
      ]),
      prov("agy", false, []),
    ],
  );
  const { bridge } = makeBridge({ "hub-a": hubA });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(30));
    render(<AgentsPage onOpen={() => {}} />);

    expect(screen.getByText("协作允许模型 · 已授权 4 个模型")).toBeTruthy();
    expect(screen.getByText("已失效")).toBeTruthy();
    expect(screen.getAllByText("未安装").length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText("未检测到")).toBeTruthy();

    // 勾选新模型时保留失效/未安装/未探测授权。
    fireEvent.click(screen.getByRole("checkbox", { name: "o3" }));
    await screen.findByText("协作允许模型 · 已授权 5 个模型");
    expect(hubA.settings.delegated_models).toEqual({
      codex: ["gpt-5.4", "legacy-1", "o3"],
      agy: ["sonnet-4"],
      claude: ["c-4"],
    });

    // 逐个撤销失效、未安装、未探测项。
    fireEvent.click(screen.getByRole("button", { name: "撤销 Codex legacy-1" }));
    await screen.findByText("协作允许模型 · 已授权 4 个模型");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Antigravity sonnet-4" }));
    await screen.findByText("协作允许模型 · 已授权 3 个模型");
    fireEvent.click(screen.getByRole("button", { name: "撤销 Claude Code c-4" }));
    await screen.findByText("协作允许模型 · 已授权 2 个模型");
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
    await screen.findByText("协作允许模型 · 已授权 1 个模型");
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

it("Delegation 纯 props 组件：不可编辑态只读，可编辑态可清空与修改并发上限", () => {
  const onClear = vi.fn();
  const onChangeMaxRunningChildren = vi.fn();
  const base = {
    providers: [prov("codex", true, [["gpt-5.4", "GPT-5.4"]])],
    vendorNames: VENDOR_NAME,
    delegatedModels: { codex: ["gpt-5.4"] },
    maxRunningChildren: 32,
    ready: true,
    busy: false,
    onToggle: vi.fn(),
    onClear,
    onChangeMaxRunningChildren,
  };
  const { rerender } = render(<Delegation {...base} canEdit={false} />);
  expect((screen.getByRole("checkbox", { name: "GPT-5.4" }) as HTMLButtonElement).disabled).toBe(
    true,
  );
  expect((screen.getByRole("button", { name: "清空" }) as HTMLButtonElement).disabled).toBe(true);
  expect(
    (screen.getByRole("combobox", { name: "同时运行子代理上限" }) as HTMLButtonElement).disabled,
  ).toBe(true);
  rerender(<Delegation {...base} canEdit />);
  fireEvent.click(screen.getByRole("button", { name: "清空" }));
  expect(onClear).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("combobox", { name: "同时运行子代理上限" }));
  fireEvent.click(screen.getByRole("option", { name: "64 个" }));
  expect(onChangeMaxRunningChildren).toHaveBeenCalledWith(64);
});

it("同时运行子代理上限默认 32，可在线调整、切 Hub 同步并拦截非法值", async () => {
  const hubA = fixture("hub-limit-a", {}, [prov("codex", true, [["gpt-5.4", "GPT-5.4"]])]);
  const hubB = fixture("hub-limit-b", { max_running_children: 48 }, [
    prov("codex", true, [["gpt-5.4", "GPT-5.4"]]),
  ]);
  const { bridge, updates } = makeBridge({ "hub-limit-a": hubA, "hub-limit-b": hubB });
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().maxRunningChildren).toBe(32));
    render(<AgentsPage onOpen={() => {}} />);

    const combo = screen.getByRole("combobox", { name: "同时运行子代理上限" });
    expect(combo.textContent).toContain("32 个");

    fireEvent.click(combo);
    fireEvent.click(screen.getByRole("option", { name: "64 个" }));
    await waitFor(() => expect(useMesh.getState().maxRunningChildren).toBe(64));
    expect(updates[0]?.cmd).toMatchObject({ max_running_children: 64 });
    expect("delegated_models" in (updates[0]?.cmd ?? {})).toBe(false);

    // 越界值前端直接拦截，不发 RPC。
    expect(await updateHubSettings({ maxRunningChildren: 0 })).toBe(false);
    expect(await updateHubSettings({ maxRunningChildren: 257 })).toBe(false);
    expect(updates).toHaveLength(1);

    // 切换至含自定义档位（48）的 Hub，下拉框同步显示 48 个。
    await switchHub("hub-limit-b");
    await waitFor(() => expect(useMesh.getState().maxRunningChildren).toBe(48));
    expect(screen.getByRole("combobox", { name: "同时运行子代理上限" }).textContent).toContain(
      "48 个",
    );
  } finally {
    stop();
  }
});
