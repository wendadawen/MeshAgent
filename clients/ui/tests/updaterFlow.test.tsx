// 更新横幅与关于页：更新说明位置、中断确认、等待空闲、失败与状态机。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { useMesh } from "../src/state/store";
import {
  checkForUpdates,
  countActiveSessions,
  initUpdater,
  installUpdate,
  onUpdateEvent,
  useUpdater,
} from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { classifyUpdateError } from "../src/views/useUpdateAction";
import { AboutPage } from "../src/views/settings/AboutPage";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";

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

  it("手机更新自己的应用：横幅只有版本和更新，说明在关于页，电脑上有任务也不提示中断", async () => {
    const install = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, platform: "android" },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate: install,
    });
    await initUpdater(bridge);
    useMesh.setState({
      sessions: [
        makeSession({
          id: "s1",
          title: "主任务",
          provider: "claude",
          model: "m",
          status: "running",
        }),
      ],
    });
    onUpdateEvent({
      status: "ready",
      current: "0.7.0",
      version: "0.8.1",
      notes: "## 修复\n\n- 归档后可撤销",
      protocolVersion: 9,
    });

    const banner = render(<UpdateBanner />);
    expect(banner.container.textContent).toBe("v0.8.1 可更新更新");
    fireEvent.click(screen.getByRole("button", { name: "更新" }));
    await waitFor(() => expect(install).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("dialog")).toBeNull();
    banner.unmount();

    render(<AboutPage />);
    expect(screen.getByRole("heading", { name: "修复" })).toBeTruthy();
    expect(screen.getByRole("listitem").textContent).toBe("归档后可撤销");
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
    expect(screen.getByText(warning)).toBeTruthy();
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

    await installUpdate();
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

    await checkForUpdates();
    // checkUpdate 直接 reject 未改写既有 error 态时，不得把原有下载错误翻转为“检查更新失败”。
    expect(useUpdater.getState().actionPhase).toBe("download");
    expect(
      classifyUpdateError({ status: "error", current: "0.7.0", message: "connection reset" }),
    ).toBe("download");
  });

  it("桌面端协议兼容时直接更新，协议变更且有任务时弹窗确认，可等空闲、取消或立即更新", async () => {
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
      connection: testConnectedState("h1", "Mac"),
      localHub: {
        nodeId: "h1",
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

    // 1) 同协议版本：不影响任务，直接更新。
    onUpdateEvent({
      status: "ready",
      current: "0.10.4",
      version: "0.10.5",
      notes: null,
      protocolVersion: 5,
    });
    const view = render(<UpdateBanner />);
    fireEvent.click(screen.getByRole("button", { name: "更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledWith({ localSessionsBusy: 1 }));
    expect(screen.queryByRole("dialog")).toBeNull();

    // 2) 协议变更：弹窗说明中断数量，可以等空闲。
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
    fireEvent.click(screen.getByRole("button", { name: "更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    const dialog = screen.getByRole("dialog", { name: "更新会中断 2 个任务" });
    expect(dialog.textContent).toContain("1 个会话 · 1 个后台命令");
    fireEvent.click(screen.getByRole("button", { name: "等空闲再更新" }));
    await waitFor(() =>
      expect(installUpdate).toHaveBeenCalledWith({ deferIfBusy: true, localSessionsBusy: 1 }),
    );
    expect(screen.queryByRole("dialog")).toBeNull();

    // 3) 等待中：可取消，也可确认后立即更新。
    installUpdate.mockClear();
    act(() => {
      onUpdateEvent({
        status: "waiting_idle",
        current: "0.10.4",
        version: "1.0.0",
        activeWork: 2,
      });
    });
    expect(screen.getByText("2 个任务完成后更新到 v1.0.0")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "取消更新" }));
    await waitFor(() => expect(cancelDeferredUpdate).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole("button", { name: "现在更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "现在更新" }));
    await waitFor(() => expect(installUpdate).toHaveBeenCalledWith({ forceHubRestart: true }));
    view.unmount();
  });

  it("应用已更新而本机 Hub 仍是旧版：空闲后自动换新，手动更新需确认", async () => {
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
          nodeId: "h1",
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
      expect(screen.getByText("空闲后更新 Hub 到 v0.10.5")).toBeTruthy();

      fireEvent.click(screen.getByRole("button", { name: "现在更新" }));
      expect(screen.getByRole("dialog", { name: "更新会中断 2 个任务" })).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "取消" }));
      expect(screen.queryByRole("dialog")).toBeNull();

      // 读不到任务数时如实说明，不当作没有任务。
      act(() =>
        useMesh.setState((s) => ({
          localHub: { ...s.localHub, activeSessions: undefined, activeBgTasks: undefined },
        })),
      );
      fireEvent.click(screen.getByRole("button", { name: "现在更新" }));
      expect(screen.getByRole("dialog", { name: "更新可能会中断任务" })).toBeTruthy();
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
    await checkForUpdates();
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
