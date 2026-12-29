// 更新横幅与关于页交互单测：Ready 态更新日志展示/折叠、无活跃会话直启、有活跃会话二次确认、只读 DMG 防循环提示。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { useMesh } from "../src/state/store";
import { countActiveSessions, initUpdater, onUpdateEvent, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import {
  classifyUpdateError,
  triggerCheckForUpdates,
  triggerInstallUpdate,
} from "../src/views/useUpdateAction";
import { AboutPage } from "../src/views/settings/AboutPage";
import { createTestBridge } from "./fixtures/bridge";

afterEach(() => {
  cleanup();
  useMesh.setState({
    sessions: [],
    hubs: [],
    hubId: null,
    localHub: EMPTY_LOCAL_HUB,
    connection: { state: "disconnected", reason: null },
  });
  useUpdater.setState({
    supported: true,
    state: { status: "idle", current: "0.7.0" },
    config: { mode: "direct", customUrl: "", autoCheck: true },
    dismissedVersion: null,
    installing: false,
  });
});

describe("updaterFlow", () => {
  it("counts running and waiting_approval while excluding idle, error, and archived sessions", () => {
    expect(
      countActiveSessions([
        { status: "idle" },
        { status: "running" },
        { status: "waiting_approval" },
        { status: "running", archived: true },
        { status: "error" },
      ]),
    ).toBe(2);
  });

  it("renders ready banner with short notes and restarts immediately when no active sessions exist", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({
        mode: "direct",
        customUrl: "",
        autoCheck: false,
      }),
      installUpdate,
    });
    await initUpdater(bridge);
    onUpdateEvent({
      status: "ready",
      current: "0.7.0",
      version: "0.8.0",
      notes: "新增后台静默预下载与启动自检",
    });

    render(<UpdateBanner />);
    expect(screen.getByText(/v0\.8\.0 已就绪，重启即可生效/)).toBeTruthy();
    expect(screen.getByText("新增后台静默预下载与启动自检")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
  });

  it("toggles long notes and requires secondary confirmation when active sessions are running", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({
        mode: "direct",
        customUrl: "",
        autoCheck: false,
      }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      sessions: [
        makeSession({
          id: "s1",
          title: "主任务",
          provider: "claude",
          model: "claude-sonnet-4-5",
          status: "running",
        }),
        makeSession({
          id: "s2",
          title: "待审批任务",
          provider: "claude",
          model: "claude-sonnet-4-5",
          status: "waiting_approval",
        }),
        makeSession({
          id: "s3",
          title: "已归档运行中",
          provider: "claude",
          model: "claude-sonnet-4-5",
          status: "running",
          archived: true,
        }),
        makeSession({
          id: "s4",
          title: "空闲任务",
          provider: "claude",
          model: "claude-sonnet-4-5",
          status: "idle",
        }),
      ],
    });
    const longNotes = "第一行更新说明\n第二行修复内容\n第三行性能优化\n第四行细节打磨";
    onUpdateEvent({
      status: "ready",
      current: "0.7.0",
      version: "0.8.1",
      notes: longNotes,
    });

    render(<UpdateBanner />);
    expect(screen.queryByText(/第四行细节打磨/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "更新说明" }));
    expect(screen.getByText(/第四行细节打磨/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "收起说明" }));
    expect(screen.queryByText(/第四行细节打磨/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.getByText("当前有 2 个会话正在运行，重启将中断当前轮次")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.queryByText(/重启将中断当前轮次/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重启更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
  });

  it("shows ready state, collapsible notes, and session confirmation in AboutPage", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({
        mode: "direct",
        customUrl: "",
        autoCheck: false,
      }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      sessions: [
        makeSession({
          id: "s1",
          title: "进行中",
          provider: "claude",
          model: "claude-sonnet-4-5",
          status: "running",
        }),
      ],
    });
    onUpdateEvent({
      status: "ready",
      current: "0.7.0",
      version: "0.9.0",
      notes: "1. 优化更新体验\n2. 修复重启竞争\n3. 新增防循环保护\n4. 完善中文提示",
    });

    render(<AboutPage />);
    expect(screen.getByText(/v0\.9\.0 已就绪，重启即可生效/)).toBeTruthy();
    const toggle = screen.getByRole("button", { name: "展开日志" });
    fireEvent.click(toggle);
    expect(screen.getByRole("button", { name: "收起日志" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.getByText("当前有 1 个会话正在运行，重启将中断当前轮次")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "确认重启更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
  });

  it("keeps read-only DMG suppression warning visible and skips automatic startup check", async () => {
    const checkUpdate = vi.fn(async () => ({ status: "idle" as const, current: "0.7.0" }));
    const warning =
      "检测到上次更新至 v0.8.0 未生效，请检查应用是否位于只读磁盘映像或手动拖入应用程序目录";
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "error", current: "0.7.0", message: warning }),
      getUpdateConfig: async () => ({
        mode: "direct",
        customUrl: "",
        autoCheck: true,
      }),
      checkUpdate,
    });

    await initUpdater(bridge);
    expect(checkUpdate).not.toHaveBeenCalled();
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: warning,
    });

    render(<UpdateBanner />);
    expect(screen.getByText(warning)).toBeTruthy();

    cleanup();
    render(<AboutPage />);
    expect(screen.getByText(`v0.7.0 · ${warning}`)).toBeTruthy();
    expect(screen.getByRole("button", { name: "检查更新" })).toHaveProperty("disabled", false);
  });

  it("switches to local draft mode when selecting custom mirror without saved URL and submits mode+customUrl together", async () => {
    const setUpdateConfig = vi.fn(async (input) => input);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({
        mode: "auto",
        customUrl: "",
        autoCheck: true,
      }),
      setUpdateConfig,
    });
    await initUpdater(bridge);

    render(<AboutPage />);
    // 初始无自定义输入框。
    expect(screen.queryByPlaceholderText("https://你的加速镜像域名/")).toBeNull();

    // 选择「自定义镜像」且尚无已保存 URL 时，不立即提交后端，先展开本地草稿输入框。
    fireEvent.click(screen.getByRole("combobox", { name: "更新源" }));
    fireEvent.click(screen.getByRole("option", { name: "自定义镜像" }));
    expect(setUpdateConfig).not.toHaveBeenCalled();

    const input = screen.getByPlaceholderText("https://你的加速镜像域名/") as HTMLInputElement;
    const saveBtn = screen.getByRole("button", { name: "保存" }) as HTMLButtonElement;
    expect(saveBtn.disabled).toBe(true);

    // 切回「自动」仅退出草稿态，不触发多余后端请求。
    fireEvent.click(screen.getByRole("combobox", { name: "更新源" }));
    fireEvent.click(screen.getByRole("option", { name: "自动" }));
    expect(screen.queryByPlaceholderText("https://你的加速镜像域名/")).toBeNull();
    expect(setUpdateConfig).not.toHaveBeenCalled();

    // 重新切入草稿态，填写镜像地址后点击「保存」，连同 mode: "custom" 一并提交。
    fireEvent.click(screen.getByRole("combobox", { name: "更新源" }));
    fireEvent.click(screen.getByRole("option", { name: "自定义镜像" }));
    fireEvent.change(screen.getByPlaceholderText("https://你的加速镜像域名/"), {
      target: { value: "  https://mirror.example.com/  " },
    });
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() =>
      expect(setUpdateConfig).toHaveBeenCalledWith({
        mode: "custom",
        customUrl: "https://mirror.example.com/",
        autoCheck: true,
      }),
    );
    expect(useUpdater.getState().config.mode).toBe("custom");
    expect(input.isConnected).toBe(false);
    expect(
      (screen.getByPlaceholderText("https://你的加速镜像域名/") as HTMLInputElement).value,
    ).toBe("https://mirror.example.com/");
  });

  it("resets lastActionPhase on available/ready transitions to prevent cross-phase error pollution", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate: async () => undefined,
    });
    await initUpdater(bridge);
    onUpdateEvent({ status: "available", current: "0.7.0", version: "0.8.0", notes: null });

    await triggerInstallUpdate();
    // 安装收尾或状态切回 available/ready 后，后续无明确阶段标记的网络错误不应串味为 download。
    onUpdateEvent({ status: "ready", current: "0.7.0", version: "0.8.0", notes: null });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "network timeout" });
    expect(
      classifyUpdateError({ status: "error", current: "0.7.0", message: "network timeout" }),
    ).toBe("check");
  });

  it("keeps download error phase when checkForUpdates rejects without replacing existing error state", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      checkUpdate: async () => {
        throw new Error("ipc busy");
      },
    });
    await initUpdater(bridge);
    onUpdateEvent({ status: "downloading", current: "0.7.0", version: "0.8.0", percent: 40 });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "connection reset" });
    expect(useUpdater.getState().actionPhase).toBe("download");
    expect(
      classifyUpdateError({ status: "error", current: "0.7.0", message: "connection reset" }),
    ).toBe("download");

    await triggerCheckForUpdates();
    // checkUpdate 直接 reject 未改写既有 error 态时，不得把原有下载错误翻转为“检查更新失败”。
    expect(useUpdater.getState().actionPhase).toBe("download");
    expect(
      classifyUpdateError({ status: "error", current: "0.7.0", message: "connection reset" }),
    ).toBe("download");
  });

  it("桌面端本机 Hub 正忙且协议兼容时一键热更新仅重启窗口，协议变更时支持空闲后自动更新与取消预约", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const cancelDeferredUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, canStartLocalHub: true },
      getUpdateState: async () => ({ status: "idle", current: "0.10.4" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate,
      cancelDeferredUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [
        {
          hubId: "h1",
          name: "Mac",
          lanUrls: ["ws://127.0.0.1:39771/ws"],
          relayUrl: null,
          networkMode: "auto",
        },
      ],
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        version: "0.10.4",
        protocolVersion: 5,
        embedded: true,
        activeSessions: 1,
        activeBgTasks: 1,
      },
      sessions: [
        makeSession({
          id: "s1",
          title: "后台编译",
          provider: "codex",
          model: "gpt-5",
          status: "running",
        }),
      ],
    });

    // 1) 同协议版本：直显「仅重启窗口，后台任务不断」且一键即走无断流更新
    onUpdateEvent({
      status: "ready",
      current: "0.10.4",
      version: "0.10.5",
      notes: null,
      protocolVersion: 5,
    });
    const view = render(<UpdateBanner />);
    expect(screen.getByText(/仅重启窗口，后台任务不断/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledWith({ localSessionsBusy: 1 }));

    // 2) 协议版本升级：弹出「空闲后自动更新」与「强制重启」
    installUpdate.mockClear();
    act(() => {
      onUpdateEvent({
        status: "ready",
        current: "0.10.4",
        version: "1.0.0",
        notes: null,
        protocolVersion: 6,
      });
    });
    fireEvent.click(screen.getByRole("button", { name: "立即重启更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.getByText(/本次更新需重启后台，当前有 2 个任务运行中/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "空闲后自动更新" }));
    await waitFor(() =>
      expect(installUpdate).toHaveBeenCalledWith({ deferIfBusy: true, localSessionsBusy: 1 }),
    );

    // 3) waiting_idle 态展示等待任务数，支持取消预约或强制立即重启
    installUpdate.mockClear();
    act(() => {
      onUpdateEvent({
        status: "waiting_idle",
        current: "0.10.4",
        version: "1.0.0",
        activeWork: 2,
      });
    });
    expect(screen.getByText(/已预约自动更新至 v1\.0\.0（等待当前 2 个任务空闲）/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "取消预约" }));
    await waitFor(() => expect(cancelDeferredUpdate).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "强制重启" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledWith({ forceHubRestart: true }));
    view.unmount();
  });

  it("热更新后旧版内嵌 Hub 仍在跑任务时展示空闲自动切新提示，手动点击立即重启需二次确认", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, canStartLocalHub: true },
      getUpdateState: async () => ({ status: "idle", current: "0.10.5" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        version: "0.10.4",
        protocolVersion: 5,
        embedded: true,
        activeSessions: 1,
        activeBgTasks: 1,
      }),
    });
    const stopConn = (await import("../src/state/connection")).startConnection(bridge);
    try {
      await initUpdater(bridge);
      useMesh.setState({
        hubId: "h1",
        hubs: [
          {
            hubId: "h1",
            name: "Mac",
            lanUrls: ["ws://127.0.0.1:39771/ws"],
            relayUrl: null,
            networkMode: "auto",
          },
        ],
        connection: {
          state: "connected",
          server: {
            node_id: "h1",
            name: "Mac",
            version: "0.10.4",
            platform: "macos",
            data_dir: "/tmp/mesh",
            log_path: "/tmp/mesh/server.log",
          },
          link: null,
          latestSeq: 1,
          latencyMs: 2,
          via: "lan",
        },
        localHub: {
          supported: true,
          running: true,
          pairingCode: null,
          version: "0.10.4",
          protocolVersion: 5,
          embedded: true,
          activeSessions: 1,
          activeBgTasks: 1,
        },
      });

      render(<UpdateBanner />);
      expect(
        screen.getByText("本机 Hub 仍在运行旧版 v0.10.4（2 个任务运行中，空闲后自动切至 v0.10.5）"),
      ).toBeTruthy();

      fireEvent.click(screen.getByRole("button", { name: "立即重启" }));
      expect(screen.getByText("立即重启将中断运行中任务")).toBeTruthy();
      expect(screen.getByRole("button", { name: "确认重启" })).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "取消" }));
      expect(screen.queryByText("立即重启将中断运行中任务")).toBeNull();
    } finally {
      stopConn();
    }
  });

  it("initUpdater skipAutoCheck 同步跳过 available/downloading/installing 且离线重开不误清待装横幅", async () => {
    for (const status of ["available", "downloading", "installing"] as const) {
      const checkUpdate = vi.fn(async () => ({ status: "up_to_date" as const, current: "0.7.0" }));
      const initial =
        status === "available"
          ? { status, current: "0.7.0", version: "0.8.0", notes: "new" }
          : status === "downloading"
            ? { status, current: "0.7.0", version: "0.8.0", percent: 55 }
            : { status, current: "0.7.0", version: "0.8.0" };
      const { bridge } = createTestBridge({
        capabilities: { canAutoUpdate: true },
        getUpdateState: async () => initial,
        getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: true }),
        checkUpdate,
      });
      await initUpdater(bridge);
      expect(checkUpdate).not.toHaveBeenCalled();
      expect(useUpdater.getState().state.status).toBe(status);
    }

    // 同桥 Android 离线重开：getUpdateState 返回 idle/error 时保留已有 ready 待装横幅
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: true }),
      checkUpdate: async () => ({ status: "error", current: "0.7.0", message: "offline" }),
    });
    await initUpdater(bridge);
    onUpdateEvent({ status: "ready", current: "0.7.0", version: "0.8.0", notes: "apk" });
    await initUpdater(bridge);
    expect(useUpdater.getState().state).toEqual({
      status: "ready",
      current: "0.7.0",
      version: "0.8.0",
      notes: "apk",
    });

    // 手动 checkForUpdates 在 available 态仍可刷新最新版本并清除撤回标记
    const { bridge: availBridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({
        status: "available",
        current: "0.7.0",
        version: "0.8.0",
        notes: "old",
      }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      checkUpdate: async () => ({
        status: "available",
        current: "0.7.0",
        version: "0.8.1",
        notes: "latest",
      }),
    });
    await initUpdater(availBridge);
    useUpdater.setState({ dismissedVersion: "0.8.0" });
    await triggerCheckForUpdates();
    expect(useUpdater.getState().dismissedVersion).toBeNull();
    expect(useUpdater.getState().state).toEqual({
      status: "available",
      current: "0.7.0",
      version: "0.8.1",
      notes: "latest",
    });

    // 下载失败落入 error 态时保留原有 version 与 protocolVersion
    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "0.9.0",
      notes: "breaking",
      protocolVersion: 3,
    });
    onUpdateEvent({
      status: "downloading",
      current: "0.7.0",
      version: "0.9.0",
      percent: 40,
    });
    onUpdateEvent({
      status: "error",
      current: "0.7.0",
      message: "连接中断",
    });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "连接中断",
      version: "0.9.0",
      protocolVersion: 3,
    });
  });
});
