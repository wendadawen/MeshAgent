// 更新横幅与关于页交互单测：Ready 态更新日志展示/折叠、无活跃会话直启、有活跃会话二次确认、只读 DMG 防循环提示。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import { countActiveSessions, initUpdater, onUpdateEvent, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { AboutPage } from "../src/views/settings/MorePages";
import { createTestBridge } from "./fixtures/bridge";

afterEach(() => {
  cleanup();
  useMesh.setState({ sessions: [] });
  useUpdater.setState({
    supported: true,
    state: { status: "idle", current: "0.7.0" },
    config: { mode: "auto", customUrl: "", autoCheck: true, builtinMirrors: [] },
    dismissedVersion: null,
    installing: false,
  });
});

describe("updaterFlow", () => {
  it("counts running, waiting_approval, and waiting_question while excluding archived sessions", () => {
    expect(
      countActiveSessions([
        { status: "idle" },
        { status: "running" },
        { status: "waiting_approval" },
        { status: "waiting_question" },
        { status: "running", archived: true },
        { status: "error" },
      ]),
    ).toBe(3);
  });

  it("renders ready banner with short notes and restarts immediately when no active sessions exist", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({
        mode: "auto",
        customUrl: "",
        autoCheck: false,
        builtinMirrors: [],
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
        mode: "auto",
        customUrl: "",
        autoCheck: false,
        builtinMirrors: [],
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

    fireEvent.click(screen.getByRole("button", { name: "稍后" }));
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
        mode: "auto",
        customUrl: "",
        autoCheck: false,
        builtinMirrors: [],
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
        mode: "auto",
        customUrl: "",
        autoCheck: true,
        builtinMirrors: [],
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
});
