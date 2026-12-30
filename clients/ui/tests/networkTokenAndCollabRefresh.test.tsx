// useUpdateAction 单一真源 protocolVersion、NetworkPage 重连保留离线 ?token= 警示与 CollabRows 离线强刷意图回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CollabChild } from "../src/protocol";
import { collabTurnKey } from "../src/state/collabModel";
import * as collaboration from "../src/state/collaboration";
import * as hubActions from "../src/state/hubActions";
import { EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { useMesh } from "../src/state/store";
import { initUpdater, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { ChildRow } from "../src/views/chat/CollabRows";
import { NetworkPage } from "../src/views/settings/HubPages";
import { createTestBridge, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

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
    relayUrl: null,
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

describe("useUpdateAction 移除局部 lastReleaseProto 后的单一真源行为", () => {
  it("仅依据 state/updater 传入的 error.protocolVersion 判断协议不匹配，不跨版本残留局部缓存", async () => {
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
        supported: true,
        running: true,
        pairingCode: null,
        version: "0.10.4",
        protocolVersion: 5,
        embedded: true,
        activeSessions: 1,
        activeBgTasks: 0,
      },
      sessions: [testSession({ id: "s1", status: "running" })],
    });
    useUpdater.setState({
      supported: true,
      actionPhase: "download",
      state: {
        status: "available",
        current: "0.10.4",
        version: "2.0.0",
        notes: null,
        protocolVersion: 9,
      },
    });
    const view = render(<UpdateBanner />);
    // 若 updater 落入无 protocolVersion 的 error 态，组件不应凭借局部缓存误判为协议不匹配，而应走保活热更新直接重试。
    act(() => {
      useUpdater.setState({
        actionPhase: "download",
        state: {
          status: "error",
          current: "0.10.4",
          message: "下载失败",
        },
      });
    });
    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(screen.queryByRole("button", { name: "空闲后自动更新" })).toBeNull();
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
    view.unmount();
  });
});

describe("NetworkPage 重连后保留离线 ?token= 未同步警示", () => {
  it("离线保存带 ?token= 的地址后重连仍保留提示，直至在线保存成功才清除", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example/ws" }],
      });
      return false;
    });
    const updateSpy = vi.spyOn(hubActions, "updateHubSettings").mockResolvedValue(true);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: { state: "disconnected", reason: null },
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example/ws"));
    expect(screen.getByRole("note").textContent).toContain("未同步至 Hub");

    // 恢复在线后警示必须保留，提醒用户重新保存口令至 Hub。
    act(() => {
      useMesh.setState({
        connection: testConnectedState("h1", "Hub 1"),
        relayUrl: "wss://relay.example/ws",
      });
    });
    expect(screen.getByRole("note").textContent).toContain("未同步至 Hub");

    // 在线重新保存成功后才清除警示。
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() =>
      expect(updateSpy).toHaveBeenCalledWith({ relayUrl: "wss://relay.example/ws?token=secret" }),
    );
    await waitFor(() => expect(screen.queryByRole("note")).toBeNull());
  });
});

describe("CollabRows 离线展开运行中轮次不吞强刷意图", () => {
  it("离线期间展开已 loaded 的运行中轮次，重连后补发一次 { force: true } 且后续重渲染不重复触发", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const runningChild: CollabChild = {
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

    const view = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
          open
          openTurns={{}}
          connected={false}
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
    // 离线期间展开运行中轮次：不得立即发包，也不得丢掉展开意图。
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
          open
          openTurns={{ "t-1": true }}
          connected={false}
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
    expect(loadTurnSpy).not.toHaveBeenCalled();

    // 重连后消费 pendingForceRefreshRef，补做一次 force 强刷。
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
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
    expect(loadTurnSpy).toHaveBeenCalledTimes(1);

    // 再次抖动重连（轮次未收起重新展开）不再重复强刷。
    loadTurnSpy.mockClear();
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
          open
          openTurns={{ "t-1": true }}
          connected={false}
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
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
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
    expect(loadTurnSpy).not.toHaveBeenCalled();
  });
});
