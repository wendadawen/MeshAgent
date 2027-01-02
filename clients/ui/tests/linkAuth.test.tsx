// 设备配对、平等管理、身份安全边界、离线门禁与 Hub/MCP 设置回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { BridgeCapabilities, HubConnectionState, HubEntry } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { createMockHub } from "../src/bridge/mockHub";
import type { LinkInfo, Reply } from "../src/protocol";
import { dispatchBack } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import { startConnection } from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { openDialog } from "../src/state/ui";
import { useUpdater } from "../src/state/updater";
import { Composer } from "../src/views/composer/Composer";
import { Dialogs } from "../src/views/dialogs/AddHubDialog";
import { HubServicePage, LinksPage } from "../src/views/settings/HubPages";
import { GeneralPage } from "../src/views/settings/LinkPages";
import { AboutPage } from "../src/views/settings/AboutPage";
import { McpPage } from "../src/views/settings/McpPage";
import { SettingsView } from "../src/views/settings/SettingsView";
import { testCaps, testConnectedState, testHub, testLink } from "./fixtures/bridge";
import { createMultiHubHarness } from "./fixtures/harness";

const LOCAL_HUB: HubEntry = testHub("hub-local", "本机 Mac", {
  lanUrls: ["ws://127.0.0.1:4132/ws"],
});
const REMOTE_HUB: HubEntry = testHub("hub-remote", "工作室 Mac", {
  lanUrls: ["ws://192.168.1.20:4132/ws"],
});

function makeLink(overrides: Partial<LinkInfo> & Pick<LinkInfo, "id" | "name">): LinkInfo {
  return testLink(overrides.id, overrides.name, {
    last_seen_at: Date.now() - 60_000,
    ...overrides,
  });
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
  let releaseLinks: ((reply: Reply) => void) | null = null;
  const canStartLocalHub = opts.caps?.canStartLocalHub ?? true;
  const initialState = testConnectedState(opts.hub.hubId, opts.hub.name, {
    link: opts.holdCurrentLink ? null : opts.currentLink,
    latencyMs: 5,
  });

  const h = createMultiHubHarness({
    hubs: opts.hubs ?? [opts.hub],
    providers: PROVIDERS,
    initialStates: { [opts.hub.hubId]: initialState },
    capabilities: { canStartLocalHub, ...opts.caps },
    bridge: {
      pairHub: vi.fn(async () => opts.hub),
      updateHubNetwork: vi.fn(async () => opts.hub),
      localHubStatus: vi.fn(async () => ({
        supported: canStartLocalHub,
        nodeId: LOCAL_HUB.hubId,
        running: true,
        pairingCode: null,
      })),
      openLocalPath: canStartLocalHub ? vi.fn(async () => undefined) : undefined,
    },
    onInvoke: (_hubId, command) => {
      if (command.type === "create_pairing_code") {
        return {
          type: "pairing_code",
          code: "ma1-mock-equal-code",
          expires_at: Math.floor(Date.now() / 1000) + 600,
        };
      }
      if (command.type === "list_links") {
        if (opts.holdCurrentLink && releaseLinks === null) {
          return new Promise<Reply>((resolve) => {
            releaseLinks = resolve;
          });
        }
        return { type: "links", links: [...links] };
      }
      if (command.type === "revoke_link") {
        links = links.filter((item) => item.id !== command.link_id);
        return { type: "ok" };
      }
      return undefined;
    },
  });
  usePrefs.setState({
    lastHubId: opts.hub.hubId,
    last: { permission: "auto", dir: null },
    lastByHub: {},
  });
  const stop = startConnection(h.bridge);
  await waitFor(() => {
    const s = useMesh.getState();
    expect(s.hubId).toBe(opts.hub.hubId);
    expect(s.connection.state).toBe("connected");
    if (!opts.holdCurrentLink && opts.currentLink) {
      expect(s.currentLink?.id).toBe(opts.currentLink.id);
      expect(s.links).toHaveLength(links.length);
    }
  });
  h.invoked.length = 0;

  return {
    stop,
    get sent() {
      return h.invoked.map((x) => x.command);
    },
    emitState: (next: HubConnectionState) => {
      act(() => h.setState(opts.hub.hubId, next));
    },
    confirmLink: (link: LinkInfo) => {
      act(() => {
        h.emit({
          kind: "state_changed",
          hubId: opts.hub.hubId,
          connection: { state: "connecting" },
        });
        h.setState(
          opts.hub.hubId,
          testConnectedState(opts.hub.hubId, opts.hub.name, { link, latestSeq: 2, latencyMs: 5 }),
        );
      });
    },
    resolveLateLinks: (items: LinkInfo[]) => {
      act(() => releaseLinks?.({ type: "links", links: items }));
    },
  };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useMesh.setState({ dialog: null, toasts: [] });
});

describe("设备配对、平等管理与身份安全边界", () => {
  it("生成配对码后切换 Hub 自动清理，模拟 Hub 平等配对且禁止自撤销", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
      currentLink: self,
      links: [self],
    });
    try {
      render(<LinksPage />);
      fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
      await screen.findByText("ma1-mock-equal-code");
      expect(env.sent.find((c) => c.type === "create_pairing_code")).toEqual({
        type: "create_pairing_code",
      });

      act(() => useMesh.setState({ links: [{ ...self, name: "改名" }] }));
      expect(screen.getByText("ma1-mock-equal-code")).toBeTruthy();
      act(() => useMesh.setState({ links: [self, makeLink({ id: "other", name: "手机" })] }));
      expect(screen.queryByText("ma1-mock-equal-code")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
      await screen.findByText("ma1-mock-equal-code");
      useMesh.setState({ hubId: REMOTE_HUB.hubId, hubName: REMOTE_HUB.name });
      await waitFor(() => expect(screen.queryByText("ma1-mock-equal-code")).toBeNull());
    } finally {
      env.stop();
    }

    const mockHub = createMockHub(() => undefined);
    mockHub.pairHub("ma1-mock-first");
    const first = mockHub.currentLink();
    expect(first).not.toBeNull();
    const codeReply = mockHub.answer({ type: "create_pairing_code" });
    expect(codeReply?.type).toBe("pairing_code");
    mockHub.pairHub(codeReply?.type === "pairing_code" ? codeReply.code : "");
    const second = mockHub.currentLink();
    expect(second).not.toBeNull();
    expect(() => mockHub.answer({ type: "revoke_link", link_id: second?.id ?? "" })).toThrow(
      expect.objectContaining({ code: "forbidden", detail: "不能撤销当前正在使用的 Link" }),
    );
    expect(mockHub.answer({ type: "revoke_link", link_id: first?.id ?? "" })).toEqual({
      type: "ok",
    });
  });

  it("已配对端平等管理：二次确认踢下线、禁止自撤销、可访问 Hub 设置并切换全自动", async () => {
    const self = makeLink({ id: "l-phone", name: "我的手机" });
    const peer = makeLink({ id: "l-mac", name: "工作室 Mac" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self, peer],
      caps: { platform: "android", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      const { unmount } = render(<LinksPage />);
      expect(env.sent).toEqual([]);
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

      const selfRow = screen.getByText("我的手机").closest("div")?.parentElement;
      expect(within(selfRow!).queryByRole("button", { name: "踢下线" })).toBeNull();
      expect(await hubActions.revokeLink(self.id)).toBe(false);
      expect(env.sent.filter((c) => c.type === "revoke_link")).toEqual([
        { type: "revoke_link", link_id: peer.id },
      ]);
      unmount();

      const settingsView = render(<SettingsView narrow={false} />);
      expect(screen.getByRole("button", { name: "Hub 服务" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Link" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "扩展与 MCP" })).toBeTruthy();
      settingsView.unmount();

      const session = makeSession({
        id: "s1",
        title: "测试",
        provider: "codex",
        model: "gpt-5",
        permission: "ask",
      });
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

  it("身份未确认时隐藏管理导航与踢人入口，离线时禁用控制操作，撤销断线清空状态", async () => {
    const peer = makeLink({ id: "l-peer", name: "主力 Mac" });
    const self = makeLink({ id: "l-self", name: "当前设备" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [peer, self],
      holdCurrentLink: true,
      caps: { platform: "android", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      expect(useMesh.getState().currentLink).toBeNull();
      useMesh.setState({ settingsPage: "links", links: [peer, self] });

      const settings = render(<SettingsView narrow={false} />);
      expect(screen.queryByRole("button", { name: "Hub 服务" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Link" })).toBeNull();
      expect(screen.queryByRole("button", { name: "扩展与 MCP" })).toBeNull();
      expect(screen.getByText("正在确认身份…")).toBeTruthy();
      settings.unmount();

      render(
        <>
          <GeneralPage />
          <LinksPage />
          <HubServicePage />
          <McpPage />
        </>,
      );

      // 身份未确认时无法识别本机，严禁渲染踢下线按钮防误自撤
      expect(screen.queryByRole("button", { name: "踢下线" })).toBeNull();
      // 在线态不再由 hasLink 假门禁拦截页面渲染
      expect(
        (screen.getByRole("button", { name: "生成配对码" }) as HTMLButtonElement).disabled,
      ).toBe(false);
      expect(screen.getByRole("button", { name: "停止" })).toBeTruthy();

      // 身份确认后撤销断线：立即清空 currentLink、links 与 externalMcps，并进入离线只读态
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
      expect(
        (screen.getByRole("button", { name: "生成配对码" }) as HTMLButtonElement).disabled,
      ).toBe(true);
      expect(screen.queryByRole("button", { name: "停止" })).toBeNull();
      expect(screen.getByText("请先连接 Hub 后管理 MCP")).toBeTruthy();
    } finally {
      env.stop();
    }
  });

  it("撤销断线后迟到的身份回包不能重新恢复 currentLink 与 links", async () => {
    const self = makeLink({ id: "late", name: "设备" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self],
      holdCurrentLink: true,
    });
    try {
      env.emitState({ state: "disconnected", reason: { code: "unauthorized", detail: "revoked" } });
      await act(async () => env.resolveLateLinks([self]));
      expect(useMesh.getState().currentLink).toBeNull();
      expect(useMesh.getState().links).toEqual([]);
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
      expect(screen.getByRole("alert").textContent).toContain("需在宿主机重启");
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
      expect(screen.getByRole("alert").textContent).toContain("可在本机重启");
      expect(localEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);

      useMesh.setState({ hubId: REMOTE_HUB.hubId, hubName: REMOTE_HUB.name });
      await waitFor(() => expect(screen.getByRole("button", { name: "停止" })).toBeTruthy());
      expect(screen.queryByRole("button", { name: "确认停止" })).toBeNull();
      expect(localEnv.sent.some((c) => c.type === "stop_hub")).toBe(false);
    } finally {
      localEnv.stop();
    }
  });

  it("AddHubDialog 配对提交正常，扫码返回顺序先退出扫码再关闭弹窗", async () => {
    vi.spyOn(connectionMod, "capabilities").mockReturnValue(
      testCaps({ platform: "android", canScanQr: true, hasHardwareKeyboard: false }),
    );
    vi.spyOn(connectionMod, "requestCamera").mockResolvedValue(false);
    const addHubSpy = vi.spyOn(hubActions, "addHub").mockResolvedValue(true);

    openDialog({ kind: "addHub" });
    const view = render(<Dialogs />);
    expect(view.baseElement.textContent).toContain("添加 Hub");

    fireEvent.click(view.getByRole("button", { name: "扫码" }));
    expect(view.getByRole("dialog", { name: "扫码配对" })).toBeTruthy();
    act(() => expect(dispatchBack()).toBe(true));
    expect(view.queryByRole("dialog", { name: "扫码配对" })).toBeNull();
    expect(useMesh.getState().dialog).toEqual({ kind: "addHub" });

    fireEvent.click(view.getByRole("button", { name: "连接" }));
    expect(view.getByRole("alert").textContent).toBe("请输入配对码");
    expect(useMesh.getState().toasts).toHaveLength(0);

    act(() => expect(dispatchBack()).toBe(true));
    act(() => openDialog({ kind: "addHub", scan: true }));
    expect(view.getByRole("dialog", { name: "扫码配对" })).toBeTruthy();
    act(() => expect(dispatchBack()).toBe(true));
    expect(view.getByRole("dialog", { name: "添加 Hub" })).toBeTruthy();

    fireEvent.change(view.getByPlaceholderText(/ma1-/), { target: { value: "ma1-test-code" } });
    fireEvent.click(view.getByRole("button", { name: "连接" }));
    await waitFor(() => expect(addHubSpy).toHaveBeenCalledWith("ma1-test-code"));
    expect(useMesh.getState().dialog).toBeNull();
  });

  it("MCP 页内置浏览器开关与外部 MCP 展开正常；关于页说明收进提示气泡", async () => {
    const self = makeLink({ id: "l-self", name: "MacBook Pro" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      currentLink: self,
      links: [self],
    });
    try {
      const mcpView = render(<McpPage />);
      await waitFor(() => expect(env.sent).toContainEqual({ type: "list_external_mcps" }));
      const browserSwitch = screen.getByRole("switch", { name: "内置浏览器" });
      expect(browserSwitch.getAttribute("aria-checked")).toBe("true");
      expect(screen.queryByText(/隔离浏览器/)).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "查看说明" }));
      expect(screen.getByText(/隔离浏览器/)).toBeTruthy();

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
        },
      });
      render(<AboutPage />);
      expect(screen.queryByText(/不可用时回落直连/)).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "查看说明" }));
      expect(screen.getByText(/不可用时回落直连/)).toBeTruthy();
      expect(screen.getByRole("combobox", { name: "更新源" })).toBeTruthy();
    } finally {
      env.stop();
    }
  });

  it("窄屏设置首页展示实时摘要；通用页保留「本 Link」且点击编辑提示可改名；空闲休眠带选择器标题", async () => {
    const self = makeLink({ id: "l-phone", name: "V2507A" });
    const env = await setupMockBridge({
      hub: REMOTE_HUB,
      currentLink: self,
      links: [self],
      caps: { platform: "android", hasHardwareKeyboard: false, canStartLocalHub: false },
    });
    try {
      useUpdater.setState({
        supported: true,
        state: { status: "idle", current: "0.8.2" },
      });
      const { unmount } = render(<SettingsView narrow />);
      expect(screen.getByText("跟随系统")).toBeTruthy();
      expect(screen.getByText(REMOTE_HUB.name)).toBeTruthy();
      expect(screen.getByText("v0.8.2")).toBeTruthy();

      // 进入通用页：保留「本 Link」分组并支持通过右侧编辑提示进入改名
      fireEvent.click(screen.getByRole("button", { name: /通用/ }));
      expect(screen.getByText("本 Link")).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "修改名称" }));
      expect((screen.getByDisplayValue("V2507A") as HTMLInputElement).value).toBe("V2507A");
      unmount();

      render(<HubServicePage />);
      expect(screen.getByRole("combobox", { name: "空闲休眠" })).toBeTruthy();
    } finally {
      env.stop();
    }
  });

  it("切 Hub 握手期间不踢出 host/links/mcp，连接落定离线无身份时再回退", async () => {
    const self = makeLink({ id: "l-self", name: "Mac" });
    const env = await setupMockBridge({
      hub: LOCAL_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
      currentLink: self,
      links: [self],
    });
    try {
      useMesh.setState({ settingsPage: "links" });
      render(<SettingsView narrow={false} />);
      expect(screen.getByRole("heading", { name: "Link" })).toBeTruthy();

      // 切 Hub 握手瞬间 currentLink 暂为 null，不得踢回通用页，左侧 Hub 导航项也不闪烁消失
      act(() => {
        useMesh.setState({
          hubId: REMOTE_HUB.hubId,
          hubName: REMOTE_HUB.name,
          currentLink: null,
          connection: { state: "connecting" },
        });
      });
      expect(screen.getByRole("heading", { name: "Link" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Hub 服务" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Link" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "扩展与 MCP" })).toBeTruthy();

      // 连接落定为离线且无身份时才回退到通用页并隐藏依赖身份的导航项
      act(() => {
        useMesh.setState({ connection: { state: "disconnected", reason: null } });
      });
      expect(screen.getByRole("heading", { name: "通用" })).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Link" })).toBeNull();
    } finally {
      env.stop();
    }
  });
});
