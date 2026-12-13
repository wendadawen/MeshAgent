// 个人设备平等管理、身份未知安全边界与旧等级路径退役回归测试（全程使用模拟桥，不触碰真实 Hub）。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeCapabilities,
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
} from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { createMockHub } from "../src/bridge/mockHub";
import type { Command, LinkInfo, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { errorText } from "../src/state/errors";
import * as hubActions from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { NewChat } from "../src/views/chat/NewChat";
import { Composer } from "../src/views/composer/Composer";
import { HubServicePage, LinksPage } from "../src/views/settings/HubPages";
import { GeneralPage } from "../src/views/settings/LinkPages";
import { AboutPage, McpPage } from "../src/views/settings/MorePages";
import { SettingsView } from "../src/views/settings/SettingsView";
import { useUpdater } from "../src/state/updater";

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

function makeLink(overrides: Partial<LinkInfo> & Pick<LinkInfo, "id" | "name">): LinkInfo {
  return {
    last_seen_at: Date.now() - 60_000,
    ...overrides,
  };
}

async function setupMockBridge(opts: {
  hub: HubEntry;
  hubs?: HubEntry[];
  currentLink: LinkInfo | null;
  links: LinkInfo[];
  caps?: Partial<BridgeCapabilities>;
  holdCurrentLink?: boolean;
}) {
  let links = [...opts.links];
  const sent: Command[] = [];
  const listeners = new Set<(event: BridgeEvent) => void>();
  let releaseLinks: ((reply: Reply) => void) | null = null;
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
  let connection: HubConnectionState = {
    state: "connected",
    server: {
      node_id: opts.hub.hubId,
      name: opts.hub.name,
      version: "0.5.31",
      platform: "macos",
      data_dir: "/tmp/meshagent-test",
      log_path: "/tmp/meshagent-test/server.log",
    },
    link: opts.holdCurrentLink ? null : opts.currentLink,
    latestSeq: 1,
    latencyMs: 5,
    via: "lan",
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
      switch (command.type) {
        case "create_pairing_code":
          return {
            type: "pairing_code",
            code: "ma1-mock-equal-code",
            expires_at: Math.floor(Date.now() / 1000) + 600,
          };
        case "list_links":
          if (opts.holdCurrentLink && releaseLinks === null) {
            return new Promise<Reply>((resolve) => {
              releaseLinks = resolve;
            });
          }
          return { type: "links", links: [...links] };
        case "list_sessions":
          return { type: "sessions", sessions: [] };
        case "list_providers":
          return { type: "providers", providers: PROVIDERS };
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
    subscribe: vi.fn((fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    }),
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

  usePrefs.setState({ lastHubId: opts.hub.hubId, last: { permission: "auto", dir: null }, lastByHub: {} });
  const stop = startConnection(bridge);
  await waitFor(() => {
    const s = useMesh.getState();
    expect(s.hubId).toBe(opts.hub.hubId);
    expect(s.connection.state).toBe("connected");
    if (!opts.holdCurrentLink && opts.currentLink) {
      expect(s.currentLink?.id).toBe(opts.currentLink.id);
      expect(s.links).toHaveLength(links.length);
    }
  });
  sent.length = 0;

  return {
    stop,
    sent,
    emitState: (next: HubConnectionState) => {
      connection = next;
      act(() => {
        for (const fn of listeners) fn({ kind: "state_changed", hubId: opts.hub.hubId, connection: next });
      });
    },
    confirmLink: (link: LinkInfo) => {
      act(() => {
        for (const fn of listeners) {
          fn({ kind: "state_changed", hubId: opts.hub.hubId, connection: { state: "connecting" } });
        }
        connection = {
          state: "connected",
          server: {
            node_id: opts.hub.hubId,
            name: opts.hub.name,
            version: "0.5.31",
            platform: "macos",
            data_dir: "/tmp/meshagent-test",
            log_path: "/tmp/meshagent-test/server.log",
          },
          link,
          latestSeq: 2,
          latencyMs: 5,
          via: "lan",
        };
        for (const fn of listeners) {
          fn({ kind: "state_changed", hubId: opts.hub.hubId, connection });
        }
      });
    },
    resolveLateLinks: (items: LinkInfo[]) => {
      act(() => releaseLinks?.({ type: "links", links: items }));
    },
  };
}

afterEach(() => {
  cleanup();
});

describe("个人设备平等管理、身份未知安全边界与退役路径", () => {
  it("新配对码无等级参数，切换 Hub 自动清理，模拟 Hub 所有新配对端无 level 且平等可撤销", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro" });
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
      expect(screen.queryByRole("radio", { name: /读写|管理/ })).toBeNull();
      expect(screen.queryByText(/待升级|批准升级|旧版读写/)).toBeNull();
      expect(screen.queryByText(/完全平等/)).toBeNull();
      expect(screen.queryByText(/平等 Link/)).toBeNull();

      fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
      await screen.findByText("ma1-mock-equal-code");
      expect(screen.queryByText(/权限完全平等/)).toBeNull();
      const pairCmd = env.sent.find((c) => c.type === "create_pairing_code");
      expect(pairCmd).toEqual({ type: "create_pairing_code" });
      expect(Object.keys(pairCmd ?? {})).toEqual(["type"]);

      useMesh.setState({ hubId: REMOTE_HUB.hubId, hubName: REMOTE_HUB.name });
      await waitFor(() => expect(screen.queryByText("ma1-mock-equal-code")).toBeNull());
    } finally {
      env.stop();
    }

    // 模拟 Hub 首次与后续配对全部平等且无 level，禁止自撤销、允许撤销对端
    const mockHub = createMockHub(() => undefined);
    mockHub.pairHub("ma1-mock-first");
    const first = mockHub.currentLink();
    expect(first).not.toBeNull();
    expect("level" in (first ?? {})).toBe(false);
    const codeReply = mockHub.answer({ type: "create_pairing_code" });
    expect(codeReply?.type).toBe("pairing_code");
    mockHub.pairHub(codeReply?.type === "pairing_code" ? codeReply.code : "");
    const second = mockHub.currentLink();
    expect(second).not.toBeNull();
    expect("level" in (second ?? {})).toBe(false);
    expect(mockHub.answer({ type: "create_pairing_code" })?.type).toBe("pairing_code");
    expect(() =>
      mockHub.answer({ type: "revoke_link", link_id: second?.id ?? "" }),
    ).toThrow(expect.objectContaining({ code: "invalid_input" }));
    expect(
      mockHub.answer({ type: "revoke_link", link_id: first?.id ?? "" }),
    ).toEqual({ type: "ok" });
  });

  it("已配对端平等管理：二次确认踢下线、禁止自撤销、可访问 Hub 设置并切换需审批/全自动", async () => {
    const self = makeLink({ id: "l-phone", name: "iPhone" });
    const peer = makeLink({ id: "l-mac", name: "工作室 Mac" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self, peer],
      caps: { platform: "ios", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      const { unmount } = render(<LinksPage />);
      expect(env.sent).toEqual([]);
      expect(screen.queryByText(/待升级|批准升级/)).toBeNull();
      expect(screen.getByText("本 Link")).toBeTruthy();

      const peerRow = screen.getByText("工作室 Mac").closest("div")?.parentElement;
      fireEvent.click(within(peerRow!).getByRole("button", { name: "踢下线" }));
      expect(within(peerRow!).getByRole("button", { name: "确认踢出" })).toBeTruthy();
      expect(env.sent).toEqual([]);

      fireEvent.click(within(peerRow!).getByRole("button", { name: "确认踢出" }));
      await waitFor(() =>
        expect(env.sent).toContainEqual({ type: "revoke_link", link_id: peer.id }),
      );
      await waitFor(() => expect(screen.queryByText("工作室 Mac")).toBeNull());

      const selfRow = screen.getByText("iPhone").closest("div")?.parentElement;
      expect(within(selfRow!).queryByRole("button", { name: "踢下线" })).toBeNull();
      expect(await hubActions.revokeLink(self.id)).toBe(false);
      expect(env.sent.filter((c) => c.type === "revoke_link")).toEqual([
        { type: "revoke_link", link_id: peer.id },
      ]);
      unmount();

      // 任何已配对端均可打开 Hub 服务 / Link / 外部 MCP 并自由切换需审批与全自动
      const settingsView = render(<SettingsView narrow={false} collapsed={false} onExpand={() => {}} />);
      expect(screen.getByRole("button", { name: "Hub 服务" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Link" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "外部 MCP" })).toBeTruthy();
      settingsView.unmount();

      const session = makeSession({ id: "s1", title: "测试", provider: "codex", permission: "ask" });
      render(<Composer session={session} />);
      const permBtn = screen.getByRole("button", { name: "当前权限：需审批，点击切换全自动" });
      expect((permBtn as HTMLButtonElement).disabled).toBe(false);
      fireEvent.click(permBtn);
      await waitFor(() =>
        expect(env.sent).toContainEqual({
          type: "set_session_permission",
          session_id: "s1",
          permission: "auto",
        }),
      );
    } finally {
      env.stop();
    }
  });

  it("currentLink 未取得及撤销断线时维持安全边界：隐藏管理页、禁止发码/撤销/停服与提权全自动", async () => {
    const peer = makeLink({ id: "l-peer", name: "主力 Mac" });
    const self = makeLink({ id: "l-self", name: "当前设备" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [peer, self],
      holdCurrentLink: true,
      caps: { platform: "ios", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      expect(useMesh.getState().currentLink).toBeNull();
      useMesh.setState({ settingsPage: "links", links: [peer, self] });

      const settings = render(<SettingsView narrow={false} collapsed={false} onExpand={() => {}} />);
      expect(screen.queryByRole("button", { name: "Hub 服务" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Link" })).toBeNull();
      expect(screen.queryByRole("button", { name: "外部 MCP" })).toBeNull();
      expect(screen.getByText("正在确认身份…")).toBeTruthy();
      expect(screen.queryByText(/待升级|权限状态/)).toBeNull();
      settings.unmount();

      const session = makeSession({ id: "s1", title: "测试", provider: "codex", permission: "ask" });
      render(
        <>
          <GeneralPage />
          <LinksPage />
          <HubServicePage />
          <McpPage />
          <Composer session={session} />
          <NewChat draft={{ key: "draft-1", dir: null, noDir: true }} narrow={false} collapsed={false} onExpand={() => {}} />
        </>,
      );

      expect(
        (screen.getByRole("button", { name: "生成配对码" }) as HTMLButtonElement).disabled,
      ).toBe(true);
      expect(screen.queryByRole("button", { name: "踢下线" })).toBeNull();
      expect(screen.queryByRole("button", { name: "停止" })).toBeNull();
      expect(screen.getByText("正在确认当前 Link 身份…")).toBeTruthy();
      expect(screen.queryByText(/仅管理级|仅管理员/)).toBeNull();
      const askButtons = screen.getAllByRole("button", {
        name: "当前权限：需审批（等待确认当前 Link 身份）",
      });
      expect(askButtons.length).toBe(2);
      for (const btn of askButtons) expect((btn as HTMLButtonElement).disabled).toBe(true);

      // 动作层在身份未确认时全部拒绝发出控制面命令
      expect(await hubActions.createPairingCode()).toBeNull();
      expect(await hubActions.revokeLink(peer.id)).toBe(false);
      await hubActions.stopHub();
      expect(await hubActions.updateHubSettings({ name: "误改" })).toBe(false);
      expect(
        await hubActions.saveExternalMcp({ name: "docs", command: "npx", args: [], env: [] }),
      ).toBe(false);
      expect(await hubActions.deleteExternalMcp("docs")).toBe(false);
      await hubActions.loadExternalMcps();
      expect(env.sent).toEqual([]);

      // 身份确认后恢复，撤销断线（unauthorized）后立即清空 currentLink、links 与 externalMcps
      env.confirmLink(self);
      await waitFor(() => expect(useMesh.getState().currentLink?.id).toBe(self.id));
      useMesh.setState({ externalMcps: [{ name: "docs", command: "npx", args: [], env: [] }] });
      env.emitState({
        state: "disconnected",
        reason: { code: "unauthorized", detail: "revoked" },
      });
      expect(useMesh.getState().currentLink).toBeNull();
      expect(useMesh.getState().links).toEqual([]);
      expect(useMesh.getState().externalMcps).toEqual([]);
    } finally {
      env.stop();
    }
  });

  it("撤销断线后迟到的身份回包不能重新打开管理入口", async () => {
    const self = makeLink({ id: "late", name: "设备" });
    const env = await setupMockBridge({ hub: REMOTE_HUB, currentLink: self, links: [self], holdCurrentLink: true });
    try {
      env.emitState({ state: "disconnected", reason: { code: "unauthorized", detail: "revoked" } });
      await act(async () => env.resolveLateLinks([self]));
      expect(useMesh.getState().currentLink).toBeNull();
      expect(useMesh.getState().links).toEqual([]);
      expect(await hubActions.createPairingCode()).toBeNull();
    } finally {
      env.stop();
    }
  });

  it("保留本机端和远端停服二次确认：远端明确提示无法远程重启，切换 Hub 自动复位", async () => {
    const self = makeLink({ id: "l-self", name: "手机 Link" });

    const remoteEnv = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self],
      caps: { platform: "android", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      const { unmount } = render(<HubServicePage />);
      fireEvent.click(screen.getByRole("button", { name: "停止" }));
      expect(screen.getByRole("button", { name: "确认停止" })).toBeTruthy();
      expect(screen.getByRole("alert").textContent).toContain("无法远程重新启动");
      expect(remoteEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);

      fireEvent.click(screen.getByRole("button", { name: "确认停止" }));
      await waitFor(() => expect(remoteEnv.sent).toContainEqual({ type: "stop_hub" }));
      unmount();
    } finally {
      remoteEnv.stop();
    }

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
      await waitFor(() => expect(screen.getByRole("button", { name: "停止" })).toBeTruthy());
      expect(screen.queryByRole("button", { name: "确认停止" })).toBeNull();
      expect(localEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);
    } finally {
      localEnv.stop();
    }
  });

  it("退役路径反向验证：不存在改级/升级动作，last_admin 回落通用错误，模拟 Hub 不受理 update_link_level", () => {
    expect("approveLinkUpgrade" in hubActions).toBe(false);
    expect("updateLinkLevel" in hubActions).toBe(false);
    expect(errorText({ code: "last_admin", detail: "legacy" })).toBe("操作失败");

    const mockHub = createMockHub(() => undefined);
    mockHub.pairHub("ma1-mock-first");
    const retiredCmd = {
      type: "update_link_level",
      link_id: "l-1",
      level: "admin",
    } as unknown as Command;
    expect(mockHub.answer(retiredCmd)).toBeNull();
  });

  it("外部 MCP 默认收起完整命令并支持点击展开；关于页移除项目主页并收起镜像说明", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      currentLink: self,
      links: [self],
    });
    try {
      const mcpView = render(<McpPage />);
      await waitFor(() => expect(env.sent).toContainEqual({ type: "list_external_mcps" }));
      act(() => {
        useMesh.setState({
          externalMcps: [
            {
              name: "browser",
              command: "/Applications/MeshAgent.app/Contents/MacOS/meshagent",
              args: ["browser-mcp", "--headless"],
              env: [["DISPLAY", ":0"]],
            },
          ],
        });
      });
      await screen.findByText("browser");
      expect(screen.getByText("stdio")).toBeTruthy();
      expect(screen.queryByText(/Applications\/MeshAgent\.app/)).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: /browser/ }));
      expect(screen.getByText(/Applications\/MeshAgent\.app/)).toBeTruthy();
      expect(screen.getByText(/DISPLAY/)).toBeTruthy();
      mcpView.unmount();

      useUpdater.setState({
        supported: true,
        config: {
          mode: "auto",
          customUrl: "",
          autoCheck: true,
          builtinMirrors: ["https://ghfast.top/", "https://gh-proxy.org/"],
        },
      });
      render(<AboutPage />);
      expect(screen.queryByText("项目主页")).toBeNull();
      expect(screen.queryByText(/github\.com\/wendadawen\/MeshAgent/)).toBeNull();
      expect(screen.queryByText(/内置国内镜像/)).toBeNull();
      const hints = screen.getAllByRole("button", { name: "查看说明" });
      fireEvent.click(hints[hints.length - 1]!);
      expect(screen.getByText(/内置国内镜像：https:\/\/ghfast\.top\//)).toBeTruthy();
    } finally {
      env.stop();
    }
  });
});
