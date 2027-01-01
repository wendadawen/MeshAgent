import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { CollabChild } from "../src/protocol";
import { collabTurnKey } from "../src/state/collabModel";
import * as collaboration from "../src/state/collaboration";
import * as collabRefresh from "../src/state/collabRefresh";
import type { CollabTurnEventsState } from "../src/state/collabModel";
import { useMesh } from "../src/state/store";
import { ChildRow } from "../src/views/chat/CollabRows";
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
  resetMeshState();
});
const key = (hubId = "h1") => collabTurnKey(hubId, "p1", "c-1", "t-1");
function setTurn(state: Partial<CollabTurnEventsState>, hubId = "h1") {
  act(() =>
    useMesh.setState((s) => ({
      collabTurnEvents: {
        ...s.collabTurnEvents,
        [key(hubId)]: {
          events: [],
          hasMore: false,
          loaded: true,
          loading: false,
          error: null,
          reqId: 1,
          stale: false,
          ...state,
        },
      },
    })),
  );
}
function row(
  child: CollabChild,
  { open = true, expanded = true, connected = true, hubId = "h1" } = {},
) {
  return (
    <ul>
      <ChildRow
        hubId={hubId}
        parent={testSession({ id: "p1" })}
        child={child}
        open={open}
        openTurns={expanded ? { "t-1": true } : {}}
        connected={connected}
        stopping={false}
        canOpen
        pageActive
        onToggleChild={vi.fn()}
        onToggleTurn={vi.fn()}
        onStopChild={vi.fn()}
        onOpenChild={vi.fn()}
      />
    </ul>
  );
}
const watchLoads = () =>
  vi.spyOn(collaboration, "loadCollabTurnEvents").mockResolvedValue(undefined);

it("展开运行中但没有轮次的子会话时标脏并刷新", async () => {
  const refresh = vi.spyOn(collabRefresh, "refreshCollabIfDirty").mockResolvedValue(undefined);
  const child = { ...makeChild("running"), turns: [] };
  const view = render(row(child, { open: false }));
  expect(refresh).not.toHaveBeenCalled();
  view.rerender(row(child));
  await waitFor(() => expect(refresh).toHaveBeenCalledWith("p1"));
  expect(useMesh.getState().collabDirty.p1).toBe(true);
});

it.each(["在线", "离线", "加载中"])("%s时展开运行中轮次，只在可用后强刷一次", async (mode) => {
  const load = watchLoads();
  const child = makeChild("running");
  const connected = mode !== "离线";
  setTurn({ loading: mode === "加载中" });
  const view = render(row(child, { expanded: false, connected }));
  expect(load).not.toHaveBeenCalled();
  view.rerender(row(child, { connected }));
  if (mode !== "在线") expect(load).not.toHaveBeenCalled();
  if (!connected) view.rerender(row(child));
  if (mode === "加载中") setTurn({});
  await waitFor(() =>
    expect(load).toHaveBeenCalledExactlyOnceWith("p1", "c-1", "t-1", { force: true }),
  );
  setTurn({ loading: true, reqId: 2 });
  setTurn({ reqId: 2 });
  view.rerender(row(child, { connected: false }));
  view.rerender(row(child));
  expect(load).toHaveBeenCalledTimes(1);
});

it("已完成轮次展开后变回运行中不会补发强刷", () => {
  const load = watchLoads();
  setTurn({});
  const view = render(row(makeChild("done")));
  expect(load).not.toHaveBeenCalled();
  view.rerender(row(makeChild("running")));
  expect(load).not.toHaveBeenCalled();
});

it.each([false, true])("未加载轮次遇到真实错误停止自动重试，stale=%s", (stale) => {
  const load = watchLoads();
  setTurn({ loading: true, loaded: false, stale });
  render(row(makeChild("running")));
  setTurn({ loaded: false, stale, error: "network error" });
  expect(load).not.toHaveBeenCalled();
});

it("加载结束仍标旧时自动补拉，已有内容时强刷", async () => {
  const load = watchLoads();
  setTurn({ loading: true, loaded: false, stale: true });
  render(row(makeChild("running")));
  expect(load).not.toHaveBeenCalled();
  setTurn({ loaded: false, stale: true });
  await waitFor(() => expect(load).toHaveBeenCalledExactlyOnceWith("p1", "c-1", "t-1"));
  load.mockClear();
  setTurn({ loading: true, reqId: 2, stale: true });
  setTurn({ reqId: 2, stale: true });
  await waitFor(() =>
    expect(load).toHaveBeenCalledExactlyOnceWith("p1", "c-1", "t-1", { force: true }),
  );
});

it.each(["切换主机", "手动重试"])("漏帧连续自动补拉三次后停止，%s恢复", async (mode) => {
  const load = watchLoads();
  const child = makeChild("running");
  if (mode === "手动重试") child.turns[0]!.summary = null;
  setTurn({ loading: true, loaded: false });
  const view = render(row(child));
  expect(load).not.toHaveBeenCalled();
  for (let i = 1; i <= 4; i++) {
    setTurn({ loaded: false, reqId: i });
    if (i < 4) setTurn({ loading: true, loaded: false, reqId: i + 1 });
  }
  expect(load).toHaveBeenCalledTimes(3);
  load.mockClear();
  if (mode === "切换主机") {
    setTurn({ loading: true, loaded: false, reqId: 9 });
    setTurn({ loaded: false }, "h2");
    view.rerender(row(child, { hubId: "h2" }));
    await waitFor(() => expect(load).toHaveBeenCalledExactlyOnceWith("p1", "c-1", "t-1"));
  } else {
    expect(screen.queryByText("连接后查看")).toBeNull();
    expect(screen.getByText("同步中断，请重试")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() =>
      expect(load).toHaveBeenCalledExactlyOnceWith("p1", "c-1", "t-1", { force: true }),
    );
    expect(screen.queryByText("同步中断，请重试")).toBeNull();
  }
});
