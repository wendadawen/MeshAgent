// NetworkPage ?TOKEN= 大小写不敏感警示与同地址追加 ?token= 清草稿，以及 CollabRows 强刷边界回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CollabChild } from "../src/protocol";
import { collabTurnKey } from "../src/state/collabModel";
import * as collaboration from "../src/state/collaboration";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { ChildRow } from "../src/views/chat/CollabRows";
import { NetworkPage } from "../src/views/settings/HubPages";
import { testHub } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

function makeChild(turnStatus: "running" | "done"): CollabChild {
  return {
    child_id: "c-1",
    title: "子任务",
    provider: "codex",
    model: "gpt-5",
    status: turnStatus === "running" ? "running" : "idle",
    archived: false,
    active_bg_tasks: 0,
    turns: [
      {
        turn_id: "t-1",
        parent_id: "p1",
        child_id: "c-1",
        round: 1,
        status: turnStatus,
        start_seq: 1,
        end_seq: turnStatus === "done" ? 2 : null,
        summary: "摘要",
        error: null,
        handled_at: null,
        created_at: Date.now() - 1000,
        finished_at: turnStatus === "done" ? Date.now() : null,
      },
    ],
  };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1")],
    connection: { state: "disconnected", reason: null },
    sessions: [],
    collabs: {},
    collabDirty: {},
    collabTurnEvents: {},
    relayUrl: null,
  });
});

describe("NetworkPage ?TOKEN= 大小写不敏感与同地址追加 ?token=", () => {
  it("离线输入大写 ?TOKEN=secret 同样警示，向已有同地址追加 ?token= 保存后清空明文口令并保留提示", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example.com" }],
      });
      return false;
    });
    useMesh.setState({
      hubId: "h1",
      hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example.com" }],
      connection: { state: "disconnected", reason: null },
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example.com?TOKEN=secret" } });
    expect(screen.getByRole("note").textContent).toContain("?token=");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example.com"));
    expect(screen.getByRole("note").textContent).toContain("未同步至 Hub");
  });
});

describe("CollabRows pendingForceRefreshRef 边界行为", () => {
  it("在途 loading 期间展开运行中轮次不丢强刷意图，loading 结束后补消费一次 { force: true }", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const turnKey = collabTurnKey("h1", "p1", "c-1", "t-1");
    useMesh.setState({
      collabTurnEvents: {
        [turnKey]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: true,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });
    const child = makeChild("running");

    const view = render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={child}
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
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={child}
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

    // 在途 loading 结束：立即补发一次 force 强刷，且再次 loading 结束后不再重复发包。
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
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
    });
    await waitFor(() =>
      expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-1", "t-1", { force: true }),
    );
    expect(loadTurnSpy).toHaveBeenCalledTimes(1);

    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: true,
            loaded: true,
            error: null,
            reqId: 2,
            stale: false,
          },
        },
      });
    });
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: false,
            loaded: true,
            error: null,
            reqId: 2,
            stale: false,
          },
        },
      });
    });
    expect(loadTurnSpy).toHaveBeenCalledTimes(1);
  });

  it("非运行轮次展开不残留强刷意图，且未加载轮次失败收尾不触发死循环重试", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const turnKey = collabTurnKey("h1", "p1", "c-1", "t-1");
    useMesh.setState({
      collabTurnEvents: {
        [turnKey]: {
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
          child={makeChild("done")}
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

    // 若状态异常变为 running（并非用户重新展开），不应有旧强刷意图残留触发强刷。
    view.rerender(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={makeChild("running")}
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
    view.unmount();

    // 未 loaded 轮次加载失败（loading: true -> false 且 loaded 仍为 false）不得循环重拉。
    useMesh.setState({
      collabTurnEvents: {
        [turnKey]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: false,
          error: null,
          reqId: 3,
          stale: false,
        },
      },
    });
    render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={makeChild("running")}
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
    act(() => {
      useMesh.setState({
        collabTurnEvents: {
          [turnKey]: {
            events: [],
            hasMore: false,
            loading: false,
            loaded: false,
            error: "network error",
            reqId: 3,
            stale: false,
          },
        },
      });
    });
    expect(loadTurnSpy).not.toHaveBeenCalled();
  });

  it("连续 4 次 stream_lagged 达上限后显示同步中断与重试按钮，点击可恢复拉取", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const turnKey = collabTurnKey("h1", "p1", "c-1", "t-1");
    const baseChild = makeChild("running");
    const childWithoutSummary: CollabChild = {
      ...baseChild,
      turns: [{ ...baseChild.turns[0]!, summary: null, error: null }],
    };
    useMesh.setState({
      collabTurnEvents: {
        [turnKey]: {
          events: [],
          hasMore: false,
          loading: true,
          loaded: false,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });
    render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={childWithoutSummary}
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

    for (let i = 1; i <= 4; i += 1) {
      act(() => {
        useMesh.setState({
          collabTurnEvents: {
            [turnKey]: {
              events: [],
              hasMore: false,
              loading: false,
              loaded: false,
              error: null,
              reqId: i,
              stale: false,
            },
          },
        });
      });
      if (i < 4) {
        act(() => {
          useMesh.setState({
            collabTurnEvents: {
              [turnKey]: {
                events: [],
                hasMore: false,
                loading: true,
                loaded: false,
                error: null,
                reqId: i + 1,
                stale: false,
              },
            },
          });
        });
      }
    }

    expect(loadTurnSpy).toHaveBeenCalledTimes(3);
    expect(screen.queryByText("连接后查看")).toBeNull();
    expect(screen.getByText("同步中断，请重试")).toBeTruthy();

    loadTurnSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() =>
      expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-1", "t-1", { force: true }),
    );
    expect(screen.queryByText("同步中断，请重试")).toBeNull();
  });
});
