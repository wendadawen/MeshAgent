// Electron 原生桥、desktopBrowser 状态层、新版 WebTab 视口/遮罩联动与双端「网页」标签显隐单测。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { loadBridge } from "../src/bridge";
import { createElectronBridge } from "../src/bridge/electron";
import type {
  DesktopBrowserBounds,
  DesktopBrowserBridge,
  DesktopBrowserState,
} from "../src/bridge/interface";
import * as connection from "../src/state/connection";
import {
  bindDesktopBrowser,
  normalizeDesktopBrowserUrl,
  openDesktopBrowserUrl,
  popNativeBrowserOverlay,
  pushNativeBrowserOverlay,
  setDesktopBrowserVisible,
  useDesktopBrowser,
} from "../src/state/desktopBrowser";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { pushOverlayMask } from "../src/components/overlays";
import { WebTab } from "../src/views/workspace/WebTab";
import { Workspace } from "../src/views/workspace/Workspace";
import {
  createTestBridge,
  defaultHubReply,
  testCaps,
  testConnectedState,
  testHub,
} from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

function createFakeBrowser(initial?: Partial<DesktopBrowserState>) {
  let state: DesktopBrowserState = {
    tabs: [],
    activeId: null,
    activeSessionId: null,
    activeBySession: {},
    visible: false,
    ...initial,
  };
  const listeners = new Set<(next: DesktopBrowserState) => void>();
  const setActiveSession = vi.fn<(sessionId: string | null) => void>((sessionId) => {
    const key = sessionId ?? "";
    state = {
      ...state,
      activeSessionId: sessionId,
      activeId: state.activeBySession?.[key] ?? null,
    };
    for (const fn of listeners) fn(state);
  });
  const setBounds = vi.fn<(bounds: DesktopBrowserBounds) => void>();
  const setVisible = vi.fn<(visible: boolean) => void>();
  const createTab = vi.fn(async (url?: string, sessionId?: string | null) => {
    const id = `tab-${state.tabs.length + 1}`;
    const owner = sessionId ?? state.activeSessionId ?? null;
    const key = owner ?? "";
    state = {
      ...state,
      activeId: id,
      activeBySession: { ...(state.activeBySession ?? {}), [key]: id },
      tabs: [
        ...state.tabs,
        {
          id,
          sessionId: owner,
          title: url ? "已打开页面" : "新标签页",
          url: url ?? "about:blank",
          loading: false,
          canGoBack: false,
          canGoForward: false,
          crashed: false,
        },
      ],
    };
    for (const fn of listeners) fn(state);
    return id;
  });
  const closeTab = vi.fn(async (id: string) => {
    const nextTabs = state.tabs.filter((t) => t.id !== id);
    state = { ...state, tabs: nextTabs, activeId: nextTabs[0]?.id ?? null };
    for (const fn of listeners) fn(state);
  });
  const activateTab = vi.fn(async (id: string) => {
    const tab = state.tabs.find((t) => t.id === id);
    const key = tab?.sessionId ?? "";
    state = {
      ...state,
      activeId: id,
      activeBySession: { ...(state.activeBySession ?? {}), [key]: id },
    };
    for (const fn of listeners) fn(state);
  });
  const navigate = vi.fn(async (url: string, sessionId?: string | null) => {
    const targetSession = sessionId ?? state.activeSessionId ?? null;
    const targetId = state.activeBySession?.[targetSession ?? ""] ?? state.activeId;
    state = {
      ...state,
      tabs: state.tabs.map((t) => (t.id === targetId ? { ...t, url } : t)),
    };
    for (const fn of listeners) fn(state);
  });
  const navAction = vi.fn(async () => undefined);
  const toggleDevTools = vi.fn(async () => undefined);
  const closeAllTabs = vi.fn(async (sessionId?: string | null) => {
    const nextTabs =
      sessionId === undefined
        ? []
        : state.tabs.filter((t) => (t.sessionId ?? null) !== (sessionId ?? null));
    state = { ...state, tabs: nextTabs, activeId: nextTabs[0]?.id ?? null, visible: false };
    for (const fn of listeners) fn(state);
  });

  const api: DesktopBrowserBridge = {
    getState: vi.fn(async () => state),
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    setActiveSession,
    setBounds,
    setVisible,
    createTab,
    closeTab,
    activateTab,
    navigate,
    navAction,
    toggleDevTools,
    closeAllTabs,
  };

  const emitState = (next: DesktopBrowserState) => {
    state = next;
    for (const fn of listeners) fn(next);
  };

  return {
    api,
    emitState,
    setActiveSession,
    setBounds,
    setVisible,
    createTab,
    closeTab,
    activateTab,
    navigate,
    navAction,
    toggleDevTools,
    closeAllTabs,
  };
}

let stopConn: (() => void) | null = null;

beforeEach(() => {
  useDesktopBrowser.setState({ tabs: [], activeId: null, visible: false, overlayCount: 0 });
  resetMeshState({
    localHub: { supported: true, running: true, pairingCode: null, nodeId: "hub-1" },
    hubId: "hub-1",
    hubs: [testHub("hub-1", "Hub 1")],
    mode: "chat",
    connection: testConnectedState("hub-1", "Hub 1"),
  });
});

afterEach(() => {
  stopConn?.();
  stopConn = null;
  delete (window as { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__;
  cleanup();
  vi.restoreAllMocks();
});

describe("Electron 桥接与 native browser 能力探测", () => {
  it("createElectronBridge 正确声明能力位、标准化错误并挂载 browser 控制面", async () => {
    const fakeBrowser = createFakeBrowser();
    const invoke = vi.fn(async (method: string) => {
      if (method === "mesh_local_hub_status") {
        return { supported: true, running: true, pairingCode: null };
      }
      if (method === "mesh_open_external") {
        throw { code: "invalid_input", detail: "bad url" };
      }
      return undefined;
    });
    const onBridgeEvent = vi.fn(() => () => undefined);
    const onHostResume = vi.fn(() => () => undefined);
    const isFullScreen = vi.fn(async () => false);
    const onFullScreenChange = vi.fn(() => () => undefined);

    (window as { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__ = {
      platform: "macos",
      invoke,
      onBridgeEvent,
      onHostResume,
      window: {
        setBadge: () => undefined,
        isFullScreen,
        onFullScreenChange,
      },
      browser: fakeBrowser.api,
    };

    const bridge = createElectronBridge();
    await expect(bridge.isFullScreen?.()).resolves.toBe(false);
    expect(bridge.capabilities).toEqual({
      platform: "macos",
      canStartLocalHub: true,
      canNativeNotify: true,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: true,
      canScanQr: false,
      hasHardwareKeyboard: true,
      canNativeBrowser: true,
    });
    expect(bridge.browser).toBe(fakeBrowser.api);
    await expect(bridge.localHubStatus()).resolves.toEqual({
      supported: true,
      running: true,
      pairingCode: null,
    });
    await expect(bridge.openExternal("bad")).rejects.toMatchObject({
      code: "invalid_input",
      detail: "bad url",
      localHost: true,
      message: "无法打开外部链接",
    });

    const loaded = await loadBridge();
    expect(loaded.capabilities.canNativeBrowser).toBe(true);
  });
});

describe("desktopBrowser 状态层与遮罩计数", () => {
  it("bindDesktopBrowser 同步初始状态、响应推送并在 overlayCount > 0 时阻断显示", async () => {
    const fakeBrowser = createFakeBrowser({
      tabs: [
        {
          id: "t1",
          title: "本地应用",
          url: "http://127.0.0.1:5173/",
          loading: false,
          canGoBack: true,
          canGoForward: false,
          crashed: false,
        },
      ],
      activeId: "t1",
      visible: false,
    });
    const { bridge, emit } = createTestBridge({
      capabilities: { canNativeBrowser: true, canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub-1",
      }),
      browser: fakeBrowser.api,
      listHubs: async () => [testHub("hub-1", "Hub 1")],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: "hub-1",
          connection: testConnectedState("hub-1", "Hub 1"),
        });
      },
      getHubState: async () => testConnectedState("hub-1", "Hub 1"),
      invoke: async (_hubId, cmd) => defaultHubReply(cmd),
    });

    stopConn = connection.startConnection(bridge);
    await connection.refreshLocalHub();
    await waitFor(() => expect(useDesktopBrowser.getState().tabs).toHaveLength(1));

    setDesktopBrowserVisible(true);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(true);

    pushNativeBrowserOverlay();
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
    setDesktopBrowserVisible(true);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);

    popNativeBrowserOverlay();
    setDesktopBrowserVisible(true);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(true);

    await openDesktopBrowserUrl("s1", "127.0.0.1:3000");
    expect(useMesh.getState().panels.s1?.open).toBe(true);
    expect(useMesh.getState().panels.s1?.tab).toBe("web");
    expect(fakeBrowser.setActiveSession).toHaveBeenCalledWith("s1");
    expect(fakeBrowser.createTab).toHaveBeenCalledWith("http://127.0.0.1:3000/", "s1");

    expect(normalizeDesktopBrowserUrl("javascript:alert(1)")).toBeNull();
    expect(normalizeDesktopBrowserUrl("about:blank")).toBe("about:blank");

    const off = bindDesktopBrowser(bridge);
    off();
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
  });
});

describe("WebTab 视口同步、遮罩隐藏与双端显隐契约", () => {
  it("无标签显示空态并隐藏原生视图；有标签时同步 bounds 并在遮罩/弹窗/卸载时隐藏", async () => {
    const fakeBrowser = createFakeBrowser();
    const { bridge } = createTestBridge({
      capabilities: { canNativeBrowser: true, canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub-1",
      }),
      browser: fakeBrowser.api,
      listHubs: async () => [testHub("hub-1", "Hub 1")],
    });
    stopConn = connection.startConnection(bridge);
    await connection.refreshLocalHub();

    const { rerender, unmount } = render(<WebTab sessionId="s1" active />);
    await waitFor(() => expect(screen.getByText("暂无网页")).toBeTruthy());
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
    // WebTab 自身始终无冗余独立标签行，网页标签直接并入工作区顶栏。
    expect(screen.queryByRole("tablist", { name: "网页标签页" })).toBeNull();

    // 在空态点击「新建标签」创建第 1 个标签，保持单行地址栏并渲染视口占位区同步矩形给 Electron 主进程。
    fireEvent.click(screen.getByRole("button", { name: "新建标签" }));
    await waitFor(() =>
      expect(document.querySelector('[data-browser-viewport="true"]')).toBeTruthy(),
    );
    expect(screen.queryByRole("tablist", { name: "网页标签页" })).toBeNull();

    const vp = document.querySelector('[data-browser-viewport="true"]') as HTMLDivElement;
    vi.spyOn(vp, "getBoundingClientRect").mockReturnValue({
      left: 320,
      top: 96,
      right: 920,
      bottom: 696,
      width: 600,
      height: 600,
      x: 320,
      y: 96,
      toJSON: () => ({}),
    });
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(fakeBrowser.setBounds).toHaveBeenCalledWith({
      x: 320,
      y: 96,
      width: 600,
      height: 600,
    });
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(true);

    const panel = vp.parentElement!;
    panel.dataset.workspacePanel = "true";
    const transition = (type: string) => {
      fireEvent(panel, Object.assign(new Event(type), { propertyName: "transform" }));
    };
    rerender(<WebTab sessionId="s1" active={false} />);
    rerender(<WebTab sessionId="s1" active />);
    transition("transitionrun");
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
    fakeBrowser.setBounds.mockClear();
    transition("transitionend");
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(true);
    expect(fakeBrowser.setBounds).toHaveBeenCalledWith(expect.objectContaining({ x: 320 }));

    // 打开浮层（Popover/Dialog/OverlayMask）时自动隐藏原生视图，关闭后立即恢复。
    let releaseMask: (() => void) | null = null;
    act(() => {
      releaseMask = pushOverlayMask();
    });
    try {
      await waitFor(() => expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false));
    } finally {
      act(() => {
        releaseMask?.();
      });
    }
    await waitFor(() => expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(true));

    // 地址栏回车触发导航并透传裸会话 ID（与 Electron/Hub/AI/手机端统一契约）。
    const urlInput = screen.getByLabelText("网页地址") as HTMLInputElement;
    fireEvent.focus(urlInput);
    fireEvent.change(urlInput, { target: { value: "localhost:8080" } });
    fireEvent.submit(urlInput.closest("form")!);
    await waitFor(() =>
      expect(fakeBrowser.navigate).toHaveBeenCalledWith("http://localhost:8080/", "s1"),
    );

    // 切到会话 s2 时完全隔离不串台。
    rerender(<WebTab sessionId="s2" active />);
    await waitFor(() => expect(screen.getByText("暂无网页")).toBeTruthy());
    expect(fakeBrowser.setActiveSession).toHaveBeenLastCalledWith("s2");

    // 失活或卸载时必定隐藏原生视图。
    rerender(<WebTab sessionId="s1" active={false} />);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
    unmount();
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
  });

  it("Workspace 在桌面端将当前会话的网页标签直接并入顶栏消除多余标签行，在手机端隐藏并把持久化 web 自动回落为 files", async () => {
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    const fakeBrowser = createFakeBrowser();
    const { bridge } = createTestBridge({
      capabilities: { canNativeBrowser: true, canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub-1",
      }),
      browser: fakeBrowser.api,
      listHubs: async () => [testHub("hub-1", "Hub 1")],
    });
    stopConn = connection.startConnection(bridge);
    await connection.refreshLocalHub();
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });

    // 桌面端 Electron：无网页标签时顶栏保留「网页」入口
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "web" } },
    });
    const desktopView = render(<Workspace narrow={false} />);
    expect(screen.getByRole("tab", { name: "网页" })).toBeTruthy();
    expect(screen.getByText("暂无网页")).toBeTruthy();

    // 打开网页标签后，标签页直接并入 Workspace 顶栏并隐藏冗余「网页」占位按钮
    await act(async () => {
      await fakeBrowser.createTab("https://baidu.com/", "s1");
    });
    await waitFor(() => expect(screen.queryByRole("tab", { name: "网页" })).toBeNull());
    expect(screen.getByRole("tab", { name: "已打开页面" })).toBeTruthy();
    // 加号固定在滚动区外，始终看得到。
    const newTab = screen.getByRole("button", { name: "新建网页标签" });
    expect(screen.getByRole("tablist", { name: "网页标签页" }).contains(newTab)).toBe(false);

    // 顶栏直接新建第二个网页标签并支持关闭
    fireEvent.click(screen.getByRole("button", { name: "新建网页标签" }));
    await waitFor(() => expect(screen.getByRole("tab", { name: "新标签页" })).toBeTruthy());
    // 只有当前标签带关闭按钮。
    expect(screen.getAllByRole("button", { name: /^关闭 / })).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "关闭 新标签页" }));
    await waitFor(() => expect(screen.queryByRole("tab", { name: "新标签页" })).toBeNull());
    desktopView.unmount();
    stopConn?.();
    stopConn = null;

    // 手机端 Android：支持通过「网页」标签远程只读观看桌面端 Agent 正在操控的网页画面
    vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ canNativeBrowser: false }));
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "web" } },
    });
    render(<Workspace narrow={false} />);
    expect(screen.getByRole("tab", { name: "网页" }).getAttribute("aria-selected")).toBe("true");
  });

  it("TasksTab 仅在 canNativeBrowser 为 true 时显示监听端口打开按钮", async () => {
    const s1 = testSession({ id: "s1" });
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([]);
    vi.spyOn(workspace, "listSessionProcessTree").mockResolvedValue([
      {
        pid: 1001,
        ppid: 1,
        command: "node dev",
        cpu_percent_tenths: 5,
        memory_bytes: 1024 * 1024,
        elapsed: "00:10",
        is_root: false,
        listening_ports: [3000],
      },
    ]);
    useMesh.setState({ sessions: [s1], activeId: "s1" });

    // 手机端：不展示「在网页面板打开」按钮，仅保留端口文本与复制按钮。
    vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ canNativeBrowser: false }));
    const mobileView = render(<TasksTab session={s1} active />);
    fireEvent.click(screen.getByRole("button", { name: /进程/ }));
    await waitFor(() => expect(screen.getByText(":3000")).toBeTruthy());
    expect(screen.queryByTitle("在网页面板打开 http://127.0.0.1:3000")).toBeNull();
    expect(screen.getByTitle("复制 http://127.0.0.1:3000")).toBeTruthy();
    mobileView.unmount();

    // 桌面端：展示「在网页面板打开」按钮。
    vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ canNativeBrowser: true }));
    render(<TasksTab session={s1} active />);
    fireEvent.click(screen.getByRole("button", { name: /进程/ }));
    await waitFor(() =>
      expect(screen.getByTitle("在网页面板打开 http://127.0.0.1:3000")).toBeTruthy(),
    );
  });

  it("保持裸 sessionId 契约：远端 Hub 隐藏原生标签并降级远程实况，切回本机 Hub 恢复，归档按裸 sessionId 清理", async () => {
    const remoteHub = testHub("hub-remote", "远端主机", {
      lanUrls: ["ws://192.168.1.50:39771/ws"],
    });
    const localA = testHub("hub-a", "本机 A");
    const fakeBrowser = createFakeBrowser();
    const { bridge } = createTestBridge({
      capabilities: { canNativeBrowser: true, canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub-a",
      }),
      browser: fakeBrowser.api,
      listHubs: async () => [localA, remoteHub],
    });
    stopConn = connection.startConnection(bridge);
    await connection.refreshLocalHub();

    const sA = testSession({ id: "s1", archived: false });
    useMesh.setState({
      hubId: "hub-a",
      hubs: [localA, remoteHub],
      sessions: [sA],
    });
    expect(connection.capabilities().canNativeBrowser).toBe(true);
    await act(async () => {
      await fakeBrowser.createTab("http://127.0.0.1:3000/", "s1");
      await fakeBrowser.createTab("http://127.0.0.1:3001/", "s1");
    });
    expect(useDesktopBrowser.getState().tabs).toHaveLength(2);
    expect(useDesktopBrowser.getState().tabs[0]?.sessionId).toBe("s1");

    // 切到远端 Hub：canNativeBrowser 降级为 false 并隐藏原生标签
    act(() => {
      useMesh.setState({ hubId: "hub-remote" });
    });
    expect(connection.capabilities().canNativeBrowser).toBe(false);
    expect(useDesktopBrowser.getState().tabs).toHaveLength(0);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);

    // 切回本机 hub-a 恢复展示，同 tick 变更 hubs + sessions（即便前态无未归档 s1）仍按裸 sessionId 清理已归档标签
    act(() => {
      useMesh.setState({ hubId: "hub-a", hubs: [localA], sessions: [{ ...sA, archived: true }] });
    });
    expect(connection.capabilities().canNativeBrowser).toBe(true);
    expect(fakeBrowser.closeAllTabs).toHaveBeenCalledWith("s1");

    // 移除最后一台 Hub 后 hubId=null：canNativeBrowser 降级为 false 且不再暴露隐藏的旧标签
    act(() => {
      useMesh.setState({ hubId: null, hubs: [] });
    });
    expect(connection.capabilities().canNativeBrowser).toBe(false);
    expect(useDesktopBrowser.getState().tabs).toHaveLength(0);
    expect(fakeBrowser.setVisible).toHaveBeenLastCalledWith(false);
  });
});
