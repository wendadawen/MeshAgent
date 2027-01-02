// 外壳布局、快捷键、窄屏防死锁、更新横幅状态机、ConnBanner 与 Vite 构建插件回归测试。

import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import type { Plugin, ResolvedConfig } from "vite";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { compareSemver } from "../src/lib/format";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import * as hubActionsMod from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useHubStatus } from "../src/state/selectors";
import { useMesh } from "../src/state/store";
import { resetMruSessions } from "../src/state/triage";
import { togglePanel } from "../src/state/ui";
import {
  checkForUpdates,
  initUpdater,
  onUpdateEvent,
  stopUpdater,
  useUpdater,
} from "../src/state/updater";
import { AppShell } from "../src/views/AppShell";
import { ChatView } from "../src/views/chat/ChatView";
import { Dialogs } from "../src/views/dialogs/AddHubDialog";
import { ConnBanner, UpdateBanner } from "../src/views/UpdateBanner";
import { AboutPage } from "../src/views/settings/AboutPage";
import { useUpdateAction } from "../src/views/useUpdateAction";
import { Workspace } from "../src/views/workspace/Workspace";
import viteConfigFn from "../vite.config";
import { createTestBridge, testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";
import { stubMatchMedia } from "./fixtures/stubs";
import { stubInvoke } from "./fixtures/invoke";

function getPdfAssetsPlugin(): Plugin {
  const cfg =
    typeof viteConfigFn === "function"
      ? viteConfigFn({ command: "build", mode: "production" })
      : viteConfigFn;
  const plugin = (cfg.plugins ?? []).find(
    (entry): entry is Plugin =>
      entry !== null &&
      entry !== false &&
      typeof entry === "object" &&
      "name" in entry &&
      entry.name === "mesh-pdf-assets",
  );
  if (!plugin) throw new Error("未找到 mesh-pdf-assets 插件");
  return plugin;
}

function callHook<Args extends unknown[]>(hook: unknown, ...args: Args) {
  if (typeof hook === "function") return (hook as (...a: Args) => unknown)(...args);
  if (hook && typeof hook === "object" && "handler" in hook && typeof hook.handler === "function") {
    return (hook.handler as (...a: Args) => unknown)(...args);
  }
  throw new Error("插件钩子不可调用");
}

function resetUpdater(current = "0.8.50") {
  stopUpdater();
  useUpdater.setState({
    supported: true,
    state: { status: "idle", current },
    config: { mode: "auto", customUrl: "", autoCheck: false },
    dismissedVersion: null,
    checking: false,
    installing: false,
    actionPhase: null,
  });
}

async function setupUpdater(opts: Parameters<typeof createTestBridge>[0]) {
  const { bridge } = createTestBridge({
    capabilities: { canAutoUpdate: true, ...opts?.capabilities },
    getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
    ...opts,
  });
  await initUpdater(bridge);
  return bridge;
}

let stopConn: (() => void) | null = null;

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  resetMruSessions();
  resetUpdater();
  vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  stubInvoke().mockResolvedValue({ type: "ok" });
  usePrefs.setState({
    sideCollapsed: false,
    sideWidth: 268,
    panelWidth: 420,
    panelExpanded: false,
    panelMaximized: false,
  });
  resetMeshState({
    hubId: "h1",
    hubName: "主控主机",
    hubs: [testHub("h1", "主控主机", { networkMode: "auto" })],
    connection: testConnectedState("h1", "主控主机"),
    providers: PROVIDERS,
    sessions: [
      testSession({ id: "s1", title: "会话一", updated_at: 5_000 }),
      testSession({ id: "s2", title: "会话二", unread: true, updated_at: 4_000 }),
    ],
    activeId: "s1",
    mode: "chat",
    narrowView: "chat",
    panels: { s1: { open: true, tab: "files" } },
  });
});

afterEach(() => {
  cleanup();
  resetUpdater();
  stopConn?.();
  stopConn = null;
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("AppShell 快捷键守卫、焦点管理、窄屏防死锁与旋屏恢复", () => {
  it("存在 [data-mesh-popover] 时阻断全局快捷键，且 Mod+B 跳过输入框", () => {
    const newChatSpy = vi.spyOn(actionsMod, "openNewChat").mockImplementation(() => {});
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    render(<AppShell />);
    act(() => useMesh.setState({ activeId: "s1" }));

    const pop = document.createElement("div");
    pop.setAttribute("data-mesh-popover", "");
    document.body.appendChild(pop);
    try {
      fireEvent.keyDown(window, { key: "b", metaKey: true });
      fireEvent.keyDown(window, { key: "k", metaKey: true });
      fireEvent.keyDown(window, { key: "n", metaKey: true });
      fireEvent.keyDown(window, { key: "j", metaKey: true, shiftKey: true });
      fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
      fireEvent.keyDown(window, { key: "Tab", ctrlKey: true });
      fireEvent.keyDown(window, { key: ",", metaKey: true });
      expect(usePrefs.getState().sideCollapsed).toBe(false);
      expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();
      expect(usePrefs.getState().panelMaximized).toBe(false);
      expect(useMesh.getState().mode).toBe("chat");
      expect(newChatSpy).not.toHaveBeenCalled();
      expect(selectSpy).not.toHaveBeenCalled();
    } finally {
      pop.remove();
    }

    const input = document.createElement("input");
    document.body.appendChild(input);
    try {
      fireEvent.keyDown(input, { key: "b", metaKey: true });
      expect(usePrefs.getState().sideCollapsed).toBe(false);
    } finally {
      input.remove();
    }
  });

  it("放行 Windows AltGr+E 与 € 字符输入，正常响应 Ctrl+Alt+E 最大化，设置页禁最大化、忽略 repeat、Mod+, 打开设置，且切 Hub 关闭 QuickSwitcher", () => {
    vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "windows" }));
    render(<AppShell />);

    const altGrEv = new KeyboardEvent("keydown", {
      key: "€",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: true,
      cancelable: true,
    });
    window.dispatchEvent(altGrEv);
    expect(altGrEv.defaultPrevented).toBe(false);
    expect(usePrefs.getState().panelMaximized).toBe(false);

    const euroEv = new KeyboardEvent("keydown", {
      key: "€",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      cancelable: true,
    });
    window.dispatchEvent(euroEv);
    expect(euroEv.defaultPrevented).toBe(false);
    expect(usePrefs.getState().panelMaximized).toBe(false);

    const winMaxEv = new KeyboardEvent("keydown", {
      key: "e",
      code: "KeyE",
      ctrlKey: true,
      altKey: true,
      cancelable: true,
    });
    window.dispatchEvent(winMaxEv);
    expect(winMaxEv.defaultPrevented).toBe(true);
    expect(usePrefs.getState().panelMaximized).toBe(true);
    fireEvent.keyDown(window, { key: "e", code: "KeyE", ctrlKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(false);

    fireEvent.keyDown(window, { key: "b", ctrlKey: true, repeat: true });
    expect(usePrefs.getState().sideCollapsed).toBe(false);
    fireEvent.keyDown(window, { key: "k", ctrlKey: true, repeat: true });
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();

    fireEvent.keyDown(window, { key: "k", ctrlKey: true });
    expect(screen.getByRole("dialog", { name: "快速切换会话" })).toBeTruthy();
    act(() => useMesh.setState({ hubId: "h2" }));
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();

    fireEvent.keyDown(window, { key: ",", ctrlKey: true });
    expect(useMesh.getState().mode).toBe("settings");

    vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
    fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(false);
  });

  it("折叠侧栏与最大化工作区时将焦点移出 inert 子树，展开后归还至侧栏", () => {
    const { container } = render(<AppShell />);
    const side = container.querySelector("aside")!;
    const main = container.querySelector("main")!;
    const panel = container.querySelector('[data-workspace-panel="true"]')!;

    const collapseBtn = side.querySelector<HTMLButtonElement>('button[title="收起侧栏"]')!;
    collapseBtn.focus();
    expect(side.contains(document.activeElement)).toBe(true);

    fireEvent.click(collapseBtn);
    expect(side.hasAttribute("inert")).toBe(true);
    expect(side.contains(document.activeElement)).toBe(false);
    expect(main.contains(document.activeElement)).toBe(true);

    const expandBtn = main.querySelector<HTMLButtonElement>(
      'button[title*="展开侧栏"], button[aria-label*="展开侧栏"]',
    );
    if (expandBtn) {
      expandBtn.focus();
      fireEvent.click(expandBtn);
      expect(side.contains(document.activeElement)).toBe(true);
    }

    main.focus();
    fireEvent.keyDown(window, { key: "e", code: "KeyE", metaKey: true, altKey: true });
    expect(main.hasAttribute("inert")).toBe(true);
    expect(main.contains(document.activeElement)).toBe(false);
    expect(panel.contains(document.activeElement)).toBe(true);
  });

  it("窄屏设置页返回退出设置；活跃会话归零防白屏死锁；旋屏收起工作区后不复活", async () => {
    stubMatchMedia(true);
    useMesh.setState({ mode: "settings", narrowView: "panel" });
    const settingsView = render(<AppShell />);
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(useMesh.getState().mode).toBe("chat");
    expect(useMesh.getState().narrowView).toBe("list");
    settingsView.unmount();

    // 窄屏 panel 态活跃会话归零立即降级 list
    const s1 = testSession({ id: "s1", title: "会话一" });
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      narrowView: "panel",
      panels: { s1: { open: true, tab: "files" } },
    });
    const shell = render(<AppShell />);
    const app = shell.container.firstElementChild as HTMLElement;
    expect(app.getAttribute("data-narrow")).toBe("true");
    expect(app.getAttribute("data-view")).toBe("panel");

    act(() => useMesh.setState({ activeId: null, sessions: [] }));
    expect(app.getAttribute("data-view")).toBe("list");
    const side = shell.container.querySelector("aside:first-of-type") as HTMLElement;
    const panel = shell.container.querySelector("[data-workspace-panel]") as HTMLElement;
    expect(side.hasAttribute("inert")).toBe(false);
    expect(panel.hasAttribute("inert")).toBe(true);
    await waitFor(() => expect(useMesh.getState().narrowView).toBe("list"));
    shell.unmount();

    // 独立 Workspace 窄屏空会话自动复位 narrowView
    useMesh.setState({ sessions: [], activeId: null, narrowView: "panel" });
    const wsView = render(<Workspace narrow />);
    expect(wsView.container.firstChild).toBeNull();
    await waitFor(() => expect(useMesh.getState().narrowView).toBe("list"));
    wsView.unmount();

    // 竖屏开工作区 -> 横屏收起 -> 旋回竖屏保持关闭且主对话不 inert
    const tablet = testSession({ id: "s-tablet", title: "平板会话" });
    useMesh.setState({ sessions: [tablet], activeId: tablet.id, narrowView: "chat" });
    togglePanel(tablet.id, true);
    expect(useMesh.getState().narrowView).toBe("panel");
    togglePanel(tablet.id, false);
    expect(useMesh.getState().panels[tablet.id]?.open).toBe(false);
    expect(useMesh.getState().narrowView).toBe("chat");

    const rotated = render(<AppShell />);
    expect((rotated.container.firstElementChild as HTMLElement).getAttribute("data-view")).toBe(
      "chat",
    );
    expect(rotated.container.querySelector("main")!.hasAttribute("inert")).toBe(false);
    expect(rotated.container.querySelector("[data-workspace-panel]")!.hasAttribute("inert")).toBe(
      true,
    );
  });
});

describe("更新横幅、状态机、ConnBanner 与 Vite 构建插件", () => {
  it("mesh-pdf-assets 仅在正式构建成功时复制离线资源", () => {
    const tempRoot = mkdtempSync(join(tmpdir(), "mesh-pdf-plugin-"));
    const outDir = join(tempRoot, "dist");
    try {
      const plugin = getPdfAssetsPlugin();
      const fakeConfig = (command: "build" | "serve") =>
        ({ command, root: tempRoot, build: { outDir: "dist" } }) as unknown as ResolvedConfig;

      callHook(plugin.configResolved, fakeConfig("serve"));
      callHook(plugin.closeBundle, undefined);
      expect(existsSync(join(outDir, "pdfjs"))).toBe(false);

      callHook(plugin.configResolved, fakeConfig("build"));
      callHook(plugin.closeBundle, new Error("build failed"));
      expect(existsSync(join(outDir, "pdfjs"))).toBe(false);

      callHook(plugin.closeBundle, undefined);
      expect(existsSync(join(outDir, "pdfjs/cmaps"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/standard_fonts"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/wasm"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/iccs"))).toBe(true);
    } finally {
      rmSync(tempRoot, { recursive: true, force: true });
    }
  });

  it("UpdateBanner 错误态重试防重入，且新 checking 周期清理 dismissedVersion、同版本 available 保持屏蔽", async () => {
    const pending = deferred<{ status: "up_to_date"; current: string }>();
    const checkUpdate = vi.fn(() => pending.promise);
    await setupUpdater({
      getUpdateState: async () => ({
        status: "error",
        current: "0.8.46",
        message: "network timeout",
      }),
      checkUpdate,
    });

    render(<UpdateBanner />);
    const retryBtn = screen.getByRole("button", { name: "重试" });
    fireEvent.click(retryBtn);
    fireEvent.click(retryBtn);
    await act(async () => {
      await Promise.all([checkForUpdates(), checkForUpdates()]);
    });
    expect(checkUpdate).toHaveBeenCalledTimes(1);
    expect(retryBtn).toHaveProperty("disabled", true);
    expect(screen.getByRole("button", { name: "忽略" })).toHaveProperty("disabled", true);

    await act(async () => {
      pending.resolve({ status: "up_to_date", current: "0.8.46" });
      await pending.promise;
    });
    expect(useUpdater.getState().checking).toBe(false);

    // 忽略同文案错误后，新 checking 周期清理屏蔽并重新展示
    act(() => onUpdateEvent({ status: "error", current: "0.8.46", message: "network timeout" }));
    fireEvent.click(screen.getByRole("button", { name: "忽略" }));
    expect(screen.queryByText("检查更新失败：network timeout")).toBeNull();
    expect(useUpdater.getState().dismissedVersion).toBe("network timeout");

    act(() => onUpdateEvent({ status: "checking", current: "0.8.46" }));
    expect(useUpdater.getState().dismissedVersion).toBeNull();
    act(() => onUpdateEvent({ status: "error", current: "0.8.46", message: "network timeout" }));
    expect(screen.getByText("检查更新失败：network timeout")).toBeTruthy();

    // 重复推送已忽略的同版本 available 不重置 dismissedVersion
    useUpdater.setState({
      dismissedVersion: "0.9.0",
      state: { status: "available", current: "0.8.46", version: "0.9.0", notes: null },
    });
    onUpdateEvent({ status: "available", current: "0.8.46", version: "0.9.0", notes: null });
    expect(useUpdater.getState().dismissedVersion).toBe("0.9.0");
  });

  it("installUpdate/checkForUpdates/静默检查 reject 后复位状态并解锁 UI", async () => {
    let failMode: "downloading" | "installing" = "downloading";
    await setupUpdater({
      getUpdateState: async () => ({
        status: "available",
        current: "0.8.46",
        version: "0.9.0",
        notes: null,
      }),
      installUpdate: vi.fn(async () => {
        if (failMode === "downloading") {
          onUpdateEvent({
            status: "downloading",
            current: "0.8.46",
            version: "0.9.0",
            percent: 52,
          });
          throw new Error("socket closed");
        }
        onUpdateEvent({ status: "installing", current: "0.8.46", version: "0.9.0" });
        throw new Error("write denied");
      }),
      checkUpdate: vi.fn(async () => {
        onUpdateEvent({ status: "checking", current: "0.8.46" });
        throw new Error("dns failed");
      }),
    });

    const view = render(
      <>
        <UpdateBanner />
        <AboutPage />
      </>,
    );
    fireEvent.click(screen.getAllByRole("button", { name: "更新" })[0]!);
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "socket closed",
        version: "0.9.0",
        protocolVersion: null,
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("download");
    expect(screen.getByRole("combobox", { name: "下载线路" })).toHaveProperty("disabled", false);

    failMode = "installing";
    fireEvent.click(screen.getAllByRole("button", { name: "重试" })[0]!);
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "write denied",
        version: "0.9.0",
        protocolVersion: null,
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("install");

    await act(() => checkForUpdates());
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "dns failed",
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("check");
    expect(screen.getByRole("button", { name: "检查更新" })).toHaveProperty("disabled", false);
    view.unmount();

    // 静默检查进入 checking 后 reject 复位为 idle
    await setupUpdater({
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: true }),
      checkUpdate: async () => {
        onUpdateEvent({ status: "checking", current: "0.8.46" });
        throw new Error("offline");
      },
    });
    expect(useUpdater.getState().state).toEqual({ status: "idle", current: "0.8.46" });
    expect(useUpdater.getState().actionPhase).toBeNull();
  });

  it("失败原因已带前缀时不重复拼接", () => {
    useUpdater.setState({
      state: { status: "error", current: "0.8.50", message: "检查更新失败" },
      actionPhase: "check",
    });
    const hook = renderHook(() => useUpdateAction());
    expect(hook.result.current.errorMessage).toBe("检查更新失败");
    act(() =>
      useUpdater.setState({
        state: { status: "error", current: "0.8.50", message: "下载安装更新失败：磁盘已满" },
        actionPhase: "download",
      }),
    );
    expect(hook.result.current.errorMessage).toBe("下载安装更新失败：磁盘已满");
  });

  it("凭证失效时横幅给出重新配对，本机 Hub 可在弹窗里一键连回", () => {
    vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ canStartLocalHub: true }));
    vi.spyOn(connectionMod, "refreshLocalHub").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "h1",
      hubName: "办公机",
      hubs: [testHub("h1", "办公机")],
      dialog: null,
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "h1",
        canQuickConnect: true,
      },
      connection: { state: "disconnected", reason: { code: "unauthorized", detail: "" } },
    });
    render(
      <>
        <ConnBanner />
        <Dialogs />
      </>,
    );
    expect(screen.getByText("办公机 需要重新配对")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "重新连接" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "重新配对" }));
    expect(screen.getByRole("dialog", { name: "添加 Hub" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "一键连接" })).toBeTruthy();
  });

  it("已连上且没有会话时，宽屏直接显示新建会话输入框", async () => {
    const h = createMultiHubHarness({ hubs: [testHub("h1", "办公机")], providers: PROVIDERS });
    stopConn = connectionMod.startConnection(h.bridge);
    render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);
    expect(await screen.findByPlaceholderText(/^发消息给/)).toBeTruthy();
  });

  it("没有 Hub 时中央给出唯一入口；读出保存的 Hub 之前不闪现", () => {
    const show = (localHubRunning: boolean) =>
      act(() =>
        useMesh.setState({
          hubId: null,
          hubs: [],
          hubsLoaded: true,
          sessions: [],
          activeId: null,
          newChat: null,
          connection: { state: "disconnected", reason: null },
          localHub: { supported: true, running: localHubRunning, pairingCode: null },
        }),
      );
    show(false);
    act(() => useMesh.setState({ hubsLoaded: false }));
    const view = render(
      <>
        <ConnBanner />
        <ChatView narrow={false} collapsed={false} onExpand={() => undefined} />
      </>,
    );
    expect(view.container.textContent).toBe("");
    show(false);
    expect(view.container.textContent).toBe("启动 Hub");
    show(true);
    expect(view.container.textContent).toBe("添加 Hub");
  });

  it("ConnBanner 显式断连提供重连按钮，且正式版高于同号预发布版检出 localOutdated", async () => {
    const switchSpy = vi.spyOn(hubActionsMod, "switchHub").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "h1",
      hubName: "办公机",
      hubs: [testHub("h1", "办公机", { networkMode: "auto" })],
      connection: { state: "disconnected", reason: { code: "disconnected", detail: "offline" } },
    });
    const banner = render(<ConnBanner />);
    fireEvent.click(screen.getByRole("button", { name: "重新连接" }));
    expect(switchSpy).toHaveBeenCalledWith("h1");
    banner.unmount();

    expect(compareSemver("0.8.46", "0.8.46-rc.1")).toBeGreaterThan(0);
    vi.restoreAllMocks();
    const bridge = await setupUpdater({
      capabilities: { canStartLocalHub: true, canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
    });
    stopConn = connectionMod.startConnection(bridge);

    let result: ReturnType<typeof useHubStatus>["localOutdated"] = null;
    function Probe() {
      result = useHubStatus().localOutdated;
      return null;
    }
    const baseConn = testConnectedState("local-hub", "本机 Hub");
    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "local-hub" },
      hubId: "local-hub",
      hubs: [
        {
          hubId: "local-hub",
          name: "本机 Hub",
          lanUrls: ["ws://127.0.0.1:4200"],
          relayUrl: null,
          networkMode: "lan_only",
        },
      ],
      connection: { ...baseConn, server: { ...baseConn.server, version: "0.8.46-rc.1" } },
    });
    render(<Probe />);
    expect(result).toEqual({ appVersion: "0.8.46", serverVersion: "0.8.46-rc.1" });
  });
});
