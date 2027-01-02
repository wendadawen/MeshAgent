import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useMesh } from "../src/state/store";
import { initUpdater, onUpdateEvent, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { createTestBridge, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState();
  useUpdater.setState({
    supported: false,
    checking: false,
    installing: false,
    dismissedVersion: null,
    state: { status: "idle", current: "" },
  });
});

describe("UpdateBanner / useUpdateAction 失败重试保留协议不匹配与空闲延后", () => {
  async function setupUpdate(activeBgTasks: number) {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, canStartLocalHub: true },
      getUpdateState: async () => ({ status: "idle", current: "0.10.4" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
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
        activeBgTasks,
      },
      sessions: [testSession({ id: "s1", status: "running", running_commands: activeBgTasks })],
    });

    return installUpdate;
  }
  it("协议变更更新下载失败后点击重试更新，仍保留 protocolMismatch 与等空闲再更新分流", async () => {
    const installUpdate = await setupUpdate(1);
    render(<UpdateBanner />);
    act(() => {
      onUpdateEvent({
        status: "ready",
        current: "0.10.4",
        version: "1.0.0",
        notes: null,
        protocolVersion: 6,
      });
      onUpdateEvent({
        status: "downloading",
        current: "0.10.4",
        version: "1.0.0",
        percent: 30,
      });
      onUpdateEvent({
        status: "error",
        current: "0.10.4",
        message: "network reset",
        reason: "download",
        version: "1.0.0",
        protocolVersion: 6,
        updateKind: "native",
      });
    });

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "更新会中断 2 个任务" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "等空闲再更新" }));
    await waitFor(() =>
      expect(installUpdate).toHaveBeenCalledWith({ deferIfBusy: true, localSessionsBusy: 1 }),
    );
  });

  it("直接挂载带 protocolVersion 的 error 态时同样触发协议不匹配空闲延后", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
      localHub: {
        nodeId: "h1",
        supported: true,
        running: true,
        pairingCode: null,
        version: "0.10.4",
        protocolVersion: 5,
        embedded: true,
        activeSessions: 0,
        activeBgTasks: 2,
      },
      sessions: [],
    });
    const errorWithProto = {
      status: "error" as const,
      current: "0.10.4",
      message: "连接中断",
      reason: "download" as const,
      protocolVersion: 6,
    };
    useUpdater.setState({
      supported: true,
      state: errorWithProto,
    });
    render(<UpdateBanner />);
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(screen.getByRole("button", { name: "等空闲再更新" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "现在更新" })).toBeTruthy();
  });

  it("共享前端热更包（updateKind=ui）忙碌时免二次确认且按钮不显示重启文案", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, canStartLocalHub: false },
      getUpdateState: async () => ({ status: "idle", current: "0.10.40" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
      sessions: [testSession({ id: "s1", status: "running" })],
    });
    render(<UpdateBanner />);
    act(() => {
      onUpdateEvent({
        status: "ready",
        current: "0.10.40",
        version: "0.10.41",
        notes: null,
        updateKind: "ui",
      });
    });
    const btn = screen.getByRole("button", { name: "更新" });
    fireEvent.click(btn);
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
  });
  it("仅依据原生端给出的 error.protocolVersion 判断协议不匹配，不跨版本残留局部缓存", async () => {
    const installUpdate = await setupUpdate(0);
    useUpdater.setState({
      supported: true,
      state: {
        status: "available",
        current: "0.10.4",
        version: "2.0.0",
        notes: null,
        protocolVersion: 9,
      },
    });
    const view = render(<UpdateBanner />);
    // 原生端给出无 protocolVersion 的 error 态时，组件不应凭借局部缓存误判为协议不匹配，而应走保活热更新直接重试。
    act(() => {
      useUpdater.setState({
        state: {
          status: "error",
          current: "0.10.4",
          message: "下载失败",
          reason: "download",
        },
      });
    });
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(screen.queryByRole("button", { name: "等空闲再更新" })).toBeNull();
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
    view.unmount();
  });
});
