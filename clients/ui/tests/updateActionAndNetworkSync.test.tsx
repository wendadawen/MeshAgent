// 更新失败重试保留协议不匹配与空闲延后、NetworkPage 离线 ?token= 警示与在途编辑不覆盖、CollabRows 展开补拉回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CollabChild } from "../src/protocol";
import { collabTurnKey } from "../src/state/collabModel";
import * as collabRefresh from "../src/state/collabRefresh";
import * as collaboration from "../src/state/collaboration";
import * as hubActions from "../src/state/hubActions";
import { EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { useMesh } from "../src/state/store";
import { initUpdater, onUpdateEvent, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { ChildRow } from "../src/views/chat/CollabRows";
import { NetworkPage } from "../src/views/settings/HubPages";
import { createTestBridge, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1")],
    localHub: EMPTY_LOCAL_HUB,
    connection: { state: "disconnected", reason: null },
    sessions: [],
    collabs: {},
    collabDirty: {},
    collabTurnEvents: {},
  });
  useUpdater.setState({
    supported: false,
    checking: false,
    installing: false,
    actionPhase: null,
    dismissedVersion: null,
    state: { status: "idle", current: "" },
  });
});

describe("UpdateBanner / useUpdateAction 失败重试保留协议不匹配与空闲延后", () => {
  it("协议变更更新下载失败后点击重试更新，仍保留 protocolMismatch 与空闲后自动更新分流", async () => {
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
      sessions: [testSession({ id: "s1", status: "running" })],
    });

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
      });
    });

    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(installUpdate).not.toHaveBeenCalled();
    expect(screen.getByText(/本次更新需重启后台，当前有 2 个任务运行中/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "空闲后自动更新" }));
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
      protocolVersion: 6,
    };
    useUpdater.setState({
      supported: true,
      actionPhase: "download",
      state: errorWithProto,
    });
    render(<UpdateBanner />);
    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(screen.getByRole("button", { name: "空闲后自动更新" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "强制重启" })).toBeTruthy();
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
    const btn = screen.getByRole("button", { name: "立即更新" });
    fireEvent.click(btn);
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
  });
});

describe("NetworkPage 离线 ?token= 警示与在途保存不覆盖新草稿", () => {
  it("离线填写 ?token= 弹出未同步提示，保存后仍保留警示提醒重连提交", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example/ws" }],
      });
      return false;
    });
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: { state: "disconnected", reason: null },
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example/ws"));
    expect(screen.getByRole("note").textContent).toContain("需连线后保存");
  });

  it("保存请求在途期间继续输入的新草稿不会被旧保存回包覆盖", async () => {
    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "updateHubSettings").mockReturnValue(gate.promise);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: testConnectedState("h1", "Hub 1"),
      relayUrl: "wss://old.example/ws",
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://first.example/ws" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    fireEvent.change(input, { target: { value: "wss://newer.example/ws" } });

    await act(async () => {
      useMesh.setState({ relayUrl: "wss://first.example/ws" });
      gate.resolve(true);
      await Promise.resolve();
    });
    expect(input.value).toBe("wss://newer.example/ws");
  });
});

describe("CollabRows 展开运行中子会话与运行中轮次主动补拉", () => {
  it("展开运行中且空轮次的子会话主动标脏并触发 refreshCollabIfDirty；重新展开运行中轮次强刷事件", async () => {
    const refreshSpy = vi.spyOn(collabRefresh, "refreshCollabIfDirty").mockResolvedValue(undefined);
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const emptyRunning: CollabChild = {
      child_id: "c-empty",
      title: "后台子任务",
      provider: "codex",
      model: "gpt-5",
      status: "running",
      archived: false,
      active_bg_tasks: 0,
      turns: [],
    };
    const runningWithTurn: CollabChild = {
      child_id: "c-run",
      title: "运行中任务",
      provider: "codex",
      model: "gpt-5",
      status: "running",
      archived: false,
      active_bg_tasks: 0,
      turns: [
        {
          turn_id: "t-1",
          parent_id: "p1",
          child_id: "c-run",
          round: 1,
          status: "running",
          start_seq: 1,
          end_seq: null,
          summary: "运行中",
          error: null,
          handled_at: null,
          created_at: Date.now() - 1000,
          finished_at: null,
        },
      ],
    };

    const view = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={emptyRunning}
          open={false}
          openTurns={{}}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    expect(refreshSpy).not.toHaveBeenCalled();

    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={emptyRunning}
          open
          openTurns={{}}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    await waitFor(() => expect(refreshSpy).toHaveBeenCalledWith("p1"));
    expect(useMesh.getState().collabDirty["p1"]).toBe(true);
    view.unmount();

    // 已 loaded 的运行中轮次从收起重新展开时，必须传 force: true 强刷最新事件。
    useMesh.setState({
      collabTurnEvents: {
        [collabTurnKey("h1", "p1", "c-run", "t-1")]: {
          events: [],
          hasMore: false,
          loading: false,
          loaded: true,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });
    const turnView = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningWithTurn}
          open
          openTurns={{}}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    loadTurnSpy.mockClear();
    turnView.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningWithTurn}
          open
          openTurns={{ "t-1": true }}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>,
    );
    await waitFor(() =>
      expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-run", "t-1", { force: true }),
    );
  });
});
