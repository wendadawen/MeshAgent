// 新配对统一平等与旧版读写 Link 迁移回归测试（全程使用模拟通信桥，不触碰真实 Hub）。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { BridgeCapabilities, ClientBridge, HubEntry } from "../src/bridge/interface";
import type { Command, LinkInfo, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { approveLinkUpgrade, createPairingCode, revokeLink } from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { HubServicePage, LinksPage } from "../src/views/settings/HubPages";
import { GeneralPage } from "../src/views/settings/LinkPages";

const LOCAL_HUB: HubEntry = {
  hubId: "hub-local",
  name: "本机 Mac",
  lanUrls: ["ws://127.0.0.1:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

const REMOTE_HUB: HubEntry = {
  hubId: "hub-remote",
  name: "工作室 Mac",
  lanUrls: ["ws://192.168.1.20:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

function makeLink(
  overrides: Partial<LinkInfo> & Pick<LinkInfo, "id" | "name" | "level">,
): LinkInfo {
  return {
    paired_at: 1_000,
    last_seen_at: Date.now() - 60_000,
    ...overrides,
  };
}

async function setupMockBridge(opts: {
  hub: HubEntry;
  hubs?: HubEntry[];
  currentLink: LinkInfo;
  links: LinkInfo[];
  caps?: Partial<BridgeCapabilities>;
  onInvoke?: (command: Command, links: LinkInfo[]) => Reply | undefined;
}) {
  let links = [...opts.links];
  const sent: Command[] = [];
  const caps: BridgeCapabilities = {
    platform: "macos",
    canStartLocalHub: true,
    canNativeNotify: false,
    nativeBackgroundNotify: false,
    canManageBatteryOptimization: false,
    canAutoUpdate: false,
    canScanQr: false,
    hasHardwareKeyboard: true,
    ...opts.caps,
  };
  const connection = {
    state: "connected" as const,
    server: {
      node_id: opts.hub.hubId,
      name: opts.hub.name,
      version: "0.5.31",
      platform: "macos",
      data_dir: "/tmp/meshagent-test",
      log_path: "/tmp/meshagent-test/server.log",
    },
    latestSeq: 1,
    latencyMs: 5,
    via: "lan" as const,
  };
  const updateState = { status: "idle" as const, current: "0.5.31" };
  const updateConfig = {
    mode: "auto" as const,
    customUrl: "",
    autoCheck: false,
    builtinMirrors: [],
  };
  const bridge: ClientBridge = {
    capabilities: caps,
    listHubs: vi.fn(async () => opts.hubs ?? [opts.hub]),
    pairHub: vi.fn(async () => opts.hub),
    removeHub: vi.fn(async () => undefined),
    updateHubNetwork: vi.fn(async () => opts.hub),
    connect: vi.fn(async () => undefined),
    disconnect: vi.fn(async () => undefined),
    getHubState: vi.fn(async () => connection),
    invoke: vi.fn(async (_hubId: string, command: Command): Promise<Reply> => {
      sent.push(command);
      const custom = opts.onInvoke?.(command, links);
      if (custom) return custom;
      switch (command.type) {
        case "create_pairing_code":
          return {
            type: "pairing_code",
            code: "ma1-mock-equal-code",
            expires_at: Math.floor(Date.now() / 1000) + 600,
          };
        case "list_links":
          return { type: "links", links: [...links] };
        case "current_link":
          return { type: "link", ...opts.currentLink };
        case "list_sessions":
          return { type: "sessions", sessions: [] };
        case "list_providers":
          return { type: "providers", providers: [] };
        case "get_hub_settings":
          return {
            type: "hub_settings",
            name: opts.hub.name,
            idle_minutes: 15,
            enabled_models: {},
            delegated_models: {},
            relay_url: null,
            auto_compact: {},
          };
        case "probe_provider_quotas":
          return { type: "quotas", quotas: [] };
        case "list_external_mcps":
          return { type: "external_mcps", servers: [] };
        case "update_link_level": {
          const updated = links.find((item) => item.id === command.link_id);
          if (!updated) throw { code: "not_found", detail: "" };
          const next: LinkInfo = { ...updated, level: command.level };
          links = links.map((item) => (item.id === next.id ? next : item));
          return { type: "link", ...next };
        }
        case "revoke_link":
          links = links.filter((item) => item.id !== command.link_id);
          return { type: "ok" };
        case "stop_hub":
          return { type: "ok" };
        case "list_processes":
          return { type: "processes", processes: [] };
        default:
          return { type: "ok" };
      }
    }),
    subscribe: vi.fn(() => () => undefined),
    onBackRequest: vi.fn(() => () => undefined),
    onHostResume: vi.fn(() => () => undefined),
    localHubStatus: vi.fn(async () => ({
      supported: caps.canStartLocalHub,
      running: true,
      pairingCode: null,
    })),
    startLocalHub: vi.fn(async () => undefined),
    notify: vi.fn(async () => undefined),
    syncNotifyPrefs: vi.fn(async () => undefined),
    isIgnoringBatteryOptimizations: vi.fn(async () => true),
    requestIgnoreBatteryOptimizations: vi.fn(async () => undefined),
    requestCamera: vi.fn(async () => true),
    openExternal: vi.fn(async () => undefined),
    openLocalPath: caps.canStartLocalHub ? vi.fn(async () => undefined) : undefined,
    getUpdateState: vi.fn(async () => updateState),
    checkUpdate: vi.fn(async () => updateState),
    installUpdate: vi.fn(async () => undefined),
    getUpdateConfig: vi.fn(async () => updateConfig),
    setUpdateConfig: vi.fn(async () => updateConfig),
  };

  usePrefs.setState({ lastHubId: opts.hub.hubId });
  const stop = startConnection(bridge);
  await waitFor(() => {
    const s = useMesh.getState();
    expect(s.hubId).toBe(opts.hub.hubId);
    expect(s.connection.state).toBe("connected");
    expect(s.currentLink?.id).toBe(opts.currentLink.id);
    if (opts.currentLink.level === "admin") {
      expect(s.links).toHaveLength(links.length);
    }
  });
  useMesh.setState({ links: [...links] });
  sent.length = 0;

  return { stop, sent, getLinks: () => links };
}

afterEach(() => {
  cleanup();
});

describe("个人设备平等配对与旧版读写 Link 迁移", () => {
  it("新配对不再选择读写/管理，显式签发 admin 配对码且切换 Hub 后清理", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro", level: "admin" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
      currentLink: self,
      links: [self],
    });
    try {
      render(<LinksPage />);
      expect(screen.queryByRole("radiogroup")).toBeNull();
      expect(screen.queryByRole("combobox")).toBeNull();
      expect(screen.queryByRole("radio", { name: "读写" })).toBeNull();
      expect(screen.queryByRole("radio", { name: "管理" })).toBeNull();

      fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
      await screen.findByText("ma1-mock-equal-code");
      expect(env.sent).toContainEqual({ type: "create_pairing_code", level: "admin" });
      expect(screen.getByText(/一次性配对码/)).toBeTruthy();

      // 切换 Hub 后立即清理旧 Hub 的配对码
      useMesh.setState({ hubId: REMOTE_HUB.hubId, hubName: REMOTE_HUB.name });
      await waitFor(() => {
        expect(screen.queryByText("ma1-mock-equal-code")).toBeNull();
      });
    } finally {
      env.stop();
    }
  });

  it("旧 Write Link 不静默提权，明确展示待升级并允许管理员明确批准或踢下线", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro", level: "admin" });
    const legacyApprove = makeLink({ id: "l-old-a", name: "旧 iPhone", level: "write" });
    const legacyRemove = makeLink({ id: "l-old-b", name: "旧 iPad", level: "write" });
    const otherAdmin = makeLink({ id: "l-peer", name: "工作室 Mac", level: "admin" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      currentLink: self,
      links: [self, legacyApprove, legacyRemove, otherAdmin],
    });
    try {
      render(<LinksPage />);

      // 渲染与展示阶段不得静默发送提权或撤销指令，且不提供降级下拉框
      expect(env.sent).toEqual([]);
      expect(screen.queryByRole("combobox")).toBeNull();
      expect(screen.getByText("2 台待升级")).toBeTruthy();
      expect(screen.getAllByText("待升级")).toHaveLength(2);
      expect(screen.getByText("本 Link")).toBeTruthy();

      // 1) 明确两步批准旧设备升级
      const approveRow = screen.getByText("旧 iPhone").closest("div")?.parentElement;
      expect(approveRow).toBeTruthy();
      fireEvent.click(within(approveRow!).getByRole("button", { name: "批准升级" }));
      expect(within(approveRow!).getByRole("button", { name: "确认批准" })).toBeTruthy();
      expect(screen.getByRole("alert").textContent).toContain("不可降级");
      expect(env.sent).toEqual([]);

      fireEvent.click(within(approveRow!).getByRole("button", { name: "确认批准" }));
      await waitFor(() => {
        expect(env.sent).toContainEqual({
          type: "update_link_level",
          link_id: "l-old-a",
          level: "admin",
        });
      });
      await waitFor(() => {
        expect(screen.getByText("1 台待升级")).toBeTruthy();
      });

      // 2) 另一台旧设备先点批准再切点踢下线，应解除批准并经二次确认撤销
      const removeRow = screen.getByText("旧 iPad").closest("div")?.parentElement;
      expect(removeRow).toBeTruthy();
      fireEvent.click(within(removeRow!).getByRole("button", { name: "批准升级" }));
      expect(within(removeRow!).getByRole("button", { name: "确认批准" })).toBeTruthy();

      fireEvent.click(within(removeRow!).getByRole("button", { name: "踢下线" }));
      expect(within(removeRow!).getByRole("button", { name: "批准升级" })).toBeTruthy();
      expect(within(removeRow!).getByRole("button", { name: "确认踢出" })).toBeTruthy();
      expect(env.sent.some((c) => c.type === "revoke_link")).toBe(false);

      fireEvent.click(within(removeRow!).getByRole("button", { name: "确认踢出" }));
      await waitFor(() => {
        expect(env.sent).toContainEqual({ type: "revoke_link", link_id: "l-old-b" });
      });
      await waitFor(() => {
        expect(screen.queryByText("旧 iPad")).toBeNull();
      });

      // 3) 禁止撤销当前本机 Link（界面无按钮，动作层也拒绝发送）
      const selfRow = screen.getByText("MacBook Pro").closest("div")?.parentElement;
      expect(selfRow).toBeTruthy();
      expect(within(selfRow!).queryByRole("button", { name: "踢下线" })).toBeNull();
      expect(await revokeLink(self.id)).toBe(false);
      expect(env.sent.filter((c) => c.type === "revoke_link")).toEqual([
        { type: "revoke_link", link_id: "l-old-b" },
      ]);
    } finally {
      env.stop();
    }
  });

  it("旧 Write Link 自身明确展示待升级状态且禁止自提权、发码或停服", async () => {
    const legacySelf = makeLink({ id: "l-write", name: "旧手机", level: "write" });
    const adminPeer = makeLink({ id: "l-admin", name: "主力 Mac", level: "admin" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: legacySelf,
      links: [adminPeer, legacySelf],
      caps: { platform: "ios", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      const { unmount } = render(<GeneralPage />);
      expect(screen.getByText("权限状态")).toBeTruthy();
      expect(screen.getByText("待升级")).toBeTruthy();
      expect(screen.getByText(/不会自动提权/)).toBeTruthy();
      expect(screen.queryByRole("button", { name: /升级|批准/ })).toBeNull();
      unmount();

      render(
        <>
          <LinksPage />
          <HubServicePage />
        </>,
      );
      expect(
        (screen.getByRole("button", { name: "生成配对码" }) as HTMLButtonElement).disabled,
      ).toBe(true);
      expect(screen.queryByRole("button", { name: "停止" })).toBeNull();

      expect(await createPairingCode()).toBeNull();
      expect(await approveLinkUpgrade(legacySelf.id)).toBe(false);
      expect(await revokeLink(adminPeer.id)).toBe(false);
      expect(
        env.sent.filter((c) =>
          ["create_pairing_code", "update_link_level", "revoke_link", "stop_hub"].includes(c.type),
        ),
      ).toEqual([]);
    } finally {
      env.stop();
    }
  });

  it("保留本机端和远端停服二次确认：远端明确提示无法远程重启，切换 Hub 自动复位", async () => {
    const self = makeLink({ id: "l-self", name: "手机 Link", level: "admin" });

    // 远端 Hub（手机或连接远程主机）
    const remoteEnv = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self],
      caps: {
        platform: "android",
        hasHardwareKeyboard: false,
        canStartLocalHub: false,
      },
    });
    try {
      const { unmount } = render(<HubServicePage />);
      fireEvent.click(screen.getByRole("button", { name: "停止" }));
      expect(screen.getByRole("button", { name: "确认停止" })).toBeTruthy();
      expect(screen.getByRole("alert").textContent).toContain("无法远程重新启动");
      expect(remoteEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);

      fireEvent.click(screen.getByRole("button", { name: "确认停止" }));
      await waitFor(() => {
        expect(remoteEnv.sent).toContainEqual({ type: "stop_hub" });
      });
      unmount();
    } finally {
      remoteEnv.stop();
    }

    // 本机 Hub（同机桌面端）：仍需二次确认，切换 Hub 时复位
    const localEnv = await setupMockBridge({
      hub: LOCAL_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
      currentLink: self,
      links: [self],
      caps: { platform: "macos", canStartLocalHub: true },
    });
    try {
      render(<HubServicePage />);
      fireEvent.click(screen.getByRole("button", { name: "停止" }));
      expect(screen.getByRole("button", { name: "确认停止" })).toBeTruthy();
      expect(screen.getByRole("alert").textContent).toContain("可在当前机器重新启动");
      expect(localEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);

      useMesh.setState({ hubId: REMOTE_HUB.hubId, hubName: REMOTE_HUB.name });
      await waitFor(() => {
        expect(screen.getByRole("button", { name: "停止" })).toBeTruthy();
      });
      expect(screen.queryByRole("button", { name: "确认停止" })).toBeNull();
      expect(localEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);
    } finally {
      localEnv.stop();
    }
  });
});
