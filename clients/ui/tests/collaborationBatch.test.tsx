// 协作面板长会话分组与单项停止测试：验证批次聚焦、历史折叠倒序与运行中子项独立打断。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import { COLLAB_PARENT_ID, createCollabMockBridge } from "./fixtures/mockCollab";
import type { CollabChild, CollabTurn, Session } from "../src/protocol";
import { ensureLoaded } from "../src/state/actions";
import {
  childState,
  isChildSettledAndHandled,
  mergeCollabSnapshot,
  partitionCollabChildren,
} from "../src/state/collaboration";
import * as connection from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { ChatView } from "../src/views/chat/ChatView";

function makeTurn(
  childId: string,
  status: CollabTurn["status"],
  ts: number,
  handled: number | null,
): CollabTurn {
  return {
    turn_id: `t-${childId}`,
    parent_id: COLLAB_PARENT_ID,
    child_id: childId,
    round: 1,
    status,
    start_seq: 1,
    end_seq: status === "running" ? null : 2,
    summary: null,
    error: null,
    handled_at: handled,
    created_at: ts,
    finished_at: status === "running" ? null : ts + 1000,
  };
}

describe("协作批次聚焦、历史收纳与单项停止", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(() => {
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }));
  });

  afterEach(() => {
    cleanup();
    stopBoot?.();
    stopBoot = null;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("partitionCollabChildren 按待关注优先级与最近活跃时间倒序拆分", () => {
    const mk = (
      id: string,
      status: CollabChild["status"],
      turnStatus: CollabTurn["status"],
      ts: number,
      handled: number | null,
    ): CollabChild => ({
      child_id: id,
      title: id,
      provider: "codex",
      model: "gpt-5.6-mini",
      status,
      archived: false,
      turns: [makeTurn(id, turnStatus, ts, handled)],
    });
    const { active, history } = partitionCollabChildren([
      mk("hist-old", "idle", "done", 1000, 2000),
      mk("hist-new", "idle", "done", 3000, 4000),
      mk("done-unhandled", "idle", "done", 5000, null),
      mk("run-old", "running", "running", 6000, null),
      mk("run-new", "running", "running", 7000, null),
      mk("wait-1", "waiting_approval", "running", 6500, null),
      mk("err-1", "error", "error", 8000, null),
    ]);
    expect(active.map((c) => c.child_id)).toEqual([
      "wait-1",
      "run-new",
      "run-old",
      "err-1",
      "done-unhandled",
    ]);
    expect(history.map((c) => c.child_id)).toEqual(["hist-new", "hist-old"]);
  });

  it("未开始的新子会话留在活跃区，已归档零轮次仍进历史；迟到 running 不回写已终态轮次", () => {
    const fresh: CollabChild = {
      child_id: "fresh",
      title: "新协作",
      provider: "codex",
      model: "gpt-5.6-mini",
      status: "idle",
      archived: false,
      turns: [],
    };
    const archivedEmpty: CollabChild = { ...fresh, child_id: "old", archived: true };
    expect(childState(fresh)).toBe("preparing");
    expect(isChildSettledAndHandled(fresh)).toBe(false);
    expect(isChildSettledAndHandled(archivedEmpty)).toBe(true);
    const split = partitionCollabChildren([fresh, archivedEmpty]);
    expect(split.active.map((c) => c.child_id)).toEqual(["fresh"]);
    expect(split.history.map((c) => c.child_id)).toEqual(["old"]);

    const base = { ...fresh, child_id: "c" };
    expect(
      mergeCollabSnapshot(undefined, [
        { ...base, status: "running", turns: [makeTurn("c", "done", 1000, 2000)] },
      ])[0]?.status,
    ).toBe("idle");
    expect(
      mergeCollabSnapshot(undefined, [
        { ...base, status: "running", turns: [makeTurn("c", "error", 1000, null)] },
      ])[0]?.status,
    ).toBe("error");
    expect(
      mergeCollabSnapshot(undefined, [
        { ...base, status: "waiting_approval", turns: [makeTurn("c", "running", 1000, null)] },
      ])[0]?.status,
    ).toBe("waiting_approval");
    expect(
      mergeCollabSnapshot(undefined, [{ ...base, status: "running", turns: [] }])[0]?.status,
    ).toBe("running");
  });

  it("长会话折叠头部聚焦当前批次，展开支持单项停止并默认收纳历史协作", async () => {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    stopBoot = connection.startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.some((s) => s.id === COLLAB_PARENT_ID)).toBe(true);
    });
    await act(async () => {
      useMesh.setState({
        activeId: COLLAB_PARENT_ID,
        mode: "chat",
        narrowView: "chat",
        newChat: null,
        timelines: {},
      });
      await ensureLoaded(COLLAB_PARENT_ID);
    });

    const invokeSpy = vi.spyOn(bridge, "invoke").mockResolvedValue({ type: "ok" });
    const base = useMesh.getState().collabs[COLLAB_PARENT_ID]?.[0];
    if (!base) throw new Error("缺少模拟协作子项");
    const hist: CollabChild[] = Array.from({ length: 6 }, (_, i) => ({
      ...base,
      child_id: `h-${i}`,
      title: `历史任务-${i}`,
      status: "idle",
      archived: false,
      turns: [makeTurn(`h-${i}`, "done", 1000 + i * 100, 2000 + i * 100)],
    }));
    const activeWait: CollabChild = {
      ...base,
      child_id: "a-wait",
      title: "待审批子项",
      status: "waiting_approval",
      turns: [makeTurn("a-wait", "running", 9000, null)],
    };
    const activeRun: CollabChild = {
      ...base,
      child_id: "a-run",
      title: "运行中子项",
      status: "running",
      turns: [makeTurn("a-run", "running", 9500, null)],
    };
    act(() => {
      useMesh.setState((s) => ({
        collabs: { ...s.collabs, [COLLAB_PARENT_ID]: [...hist, activeRun, activeWait] },
      }));
    });

    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const collab = screen.getByRole("region", { name: "协作会话" });
    expect(within(collab).getByText("0/2")).toBeTruthy();
    expect(within(collab).getByText(/待处理 1/)).toBeTruthy();
    expect(within(collab).getByText(/进行中 1/)).toBeTruthy();
    expect(within(collab).getByText(/历史 6/)).toBeTruthy();
    expect(within(collab).queryByRole("button", { name: "停止全部" })).toBeNull();

    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    expect(
      [...collab.querySelectorAll("[data-collab-child]")].map((n) =>
        n.getAttribute("data-collab-child"),
      ),
    ).toEqual(["a-wait", "a-run"]);

    // 单项停止仅打断对应子会话，绝不触发停止全部。
    fireEvent.click(within(collab).getByRole("button", { name: "停止 运行中子项" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith(MOCK_HUB_ID, {
        type: "interrupt_session",
        session_id: "a-run",
      }),
    );
    expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "interrupt_session_all")).toBe(
      false,
    );

    // 展开历史协作后按最近完成时间倒序展示，且历史已完成项不渲染单项停止按钮。
    fireEvent.click(within(collab).getByRole("button", { name: /历史协作（6）/ }));
    const histList = within(collab).getByRole("list", { name: "历史协作列表" });
    expect(
      [...histList.querySelectorAll("[data-collab-child]")].map((n) =>
        n.getAttribute("data-collab-child"),
      ),
    ).toEqual(["h-5", "h-4", "h-3", "h-2", "h-1", "h-0"]);
    expect(within(histList).queryByRole("button", { name: /^停止 / })).toBeNull();
  });

  it("展开中的运行轮次进入或退出待审批时重拉明细", async () => {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    const rawInvoke = bridge.invoke.bind(bridge);
    const turnCalls: string[] = [];
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, cmd) => {
      if (cmd.type === "get_collab_turn_events") turnCalls.push(cmd.turn_id);
      return rawInvoke(hubId, cmd);
    });
    stopBoot = connection.startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    await act(async () => {
      useMesh.setState({
        activeId: COLLAB_PARENT_ID,
        mode: "chat",
        narrowView: "chat",
        newChat: null,
        timelines: {},
      });
      await ensureLoaded(COLLAB_PARENT_ID);
    });
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const collab = screen.getByRole("region", { name: "协作会话" });
    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    const childRow = collab.querySelector('[data-collab-child="s-collab-4"]');
    if (!(childRow instanceof HTMLElement)) throw new Error("缺少归档压测");
    fireEvent.click(
      within(childRow).getByRole("button", {
        name: (name) => name.includes("归档压测") && !name.startsWith("停止"),
      }),
    );
    fireEvent.click(within(childRow).getByRole("button", { name: /第 2 轮/ }));
    await waitFor(() => expect(turnCalls).toEqual(["ct-4-2"]));

    const child = useMesh.getState().sessions.find((s) => s.id === "s-collab-4");
    if (!child) throw new Error("缺少运行中子会话");
    act(() => {
      ingest([
        {
          seq: useMesh.getState().lastSeq + 1,
          ts: Date.now(),
          session_id: child.id,
          event: {
            type: "approval_requested",
            request: {
              id: "ap-run",
              session_id: child.id,
              tool_name: "bash",
              summary: "ls",
              detail: null,
              created_at: Date.now(),
            },
          },
        },
      ]);
    });
    await waitFor(() => expect(turnCalls).toHaveLength(2));
    const pushStatus = (status: Session["status"]) => {
      act(() => {
        ingest([
          {
            seq: useMesh.getState().lastSeq + 1,
            ts: Date.now(),
            session_id: child.id,
            event: {
              type: "session_updated",
              session: { ...child, status, updated_at: Date.now() },
            },
          },
        ]);
      });
    };
    pushStatus("waiting_approval");
    await waitFor(() => expect(turnCalls).toHaveLength(3));
    pushStatus("running");
    await waitFor(() => expect(turnCalls).toHaveLength(4));
  });

  it("全部子会话结清隐藏底部卡片后，主会话顶栏常驻入口仍可查看历史子会话、进入完整对话并一键返回主会话", async () => {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    stopBoot = connection.startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    await act(async () => {
      useMesh.setState({
        activeId: COLLAB_PARENT_ID,
        mode: "chat",
        narrowView: "chat",
        newChat: null,
        timelines: {},
      });
      await ensureLoaded(COLLAB_PARENT_ID);
    });
    // 模拟全部子会话都已跑完且主会话已处理完毕：底部协作卡片应自动收起，不占聊天区。
    act(() => {
      useMesh.setState((s) => ({
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: (s.collabs[COLLAB_PARENT_ID] ?? []).map((child) => ({
            ...child,
            status: "idle",
            turns: child.turns.map((turn) => ({
              ...turn,
              status: "done",
              handled_at: turn.handled_at ?? 9999,
            })),
          })),
        },
      }));
    });

    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();

    // 主会话顶栏常驻「子会话（4）」入口必须可见，点开即可看到全部跑过的子会话并展开回放。
    const topBtn = screen.getByRole("button", { name: "子会话（4）" });
    fireEvent.click(topBtn);
    const pop = screen.getByRole("list", { name: "子会话列表" });
    const row = pop.querySelector('[data-collab-child="s-collab-1"]');
    if (!(row instanceof HTMLElement)) throw new Error("顶栏子会话弹层缺少已完成子会话 s-collab-1");
    fireEvent.click(within(row).getByRole("button", { name: /协议核对/ }));
    expect(within(row).getByRole("button", { name: /第 1 轮/ })).toBeTruthy();

    // 点击「打开子会话完整对话」直接切入该子会话，顶栏立刻出现「返回主会话」按钮，点击一键返回主会话。
    fireEvent.click(within(row).getByRole("button", { name: "打开子会话完整对话" }));
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s-collab-1"));
    const backBtn = await screen.findByRole("button", { name: "返回主会话" });
    fireEvent.click(backBtn);
    await waitFor(() => expect(useMesh.getState().activeId).toBe(COLLAB_PARENT_ID));
  });
});
