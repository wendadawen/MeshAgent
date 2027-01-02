// 协作树分组/裁剪/LRU、视图记忆恢复与 TurnView/Flow 交互回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge } from "../src/bridge/interface";
import { CHAT_TOGGLE_EVENT } from "../src/components/chatToggle";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { CollabChild, CollabTurn, Session } from "../src/protocol";
import { ensureLoaded } from "../src/state/actions";
import {
  childState,
  collabTurnKey,
  commitCollabSnapshot,
  isChildSettledAndHandled,
  mergeCollabSnapshot,
  canInterruptChild,
  patchCollabOnSessionUpdated,
  partitionCollabChildren,
  summarizeCollab,
} from "../src/state/collabModel";
import { loadCollabTurnEvents, touchCollabTurnKey } from "../src/state/collaboration";
import * as connection from "../src/state/connection";
import { setBridge } from "../src/state/rpc";
import { reconcileRestoredTimelines } from "../src/state/sessionIndex";
import { ingest, restoreSessionList, useMesh } from "../src/state/store";
import { findMatchingEntries } from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import { clearCollabViewMemory } from "../src/views/chat/Collaboration";
import { Flow } from "../src/views/chat/Flow";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnView } from "../src/views/chat/TurnView";
import { Workspace } from "../src/views/workspace/Workspace";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  deferred,
  testApprovalEvent,
  testEnvelope,
  testSession,
  testTimeline,
  testTurn,
} from "./fixtures/domain";
import { COLLAB_PARENT_ID, createCollabMockBridge } from "./fixtures/mockCollab";
import { stubMatchMedia } from "./fixtures/stubs";

function makeTurn(
  childId: string,
  status: CollabTurn["status"],
  ts: number,
  handled: number | null,
  parentId = COLLAB_PARENT_ID,
): CollabTurn {
  return {
    turn_id: `t-${childId}`,
    parent_id: parentId,
    child_id: childId,
    round: 1,
    status,
    start_seq: 1,
    end_seq: status === "running" ? null : 2,
    error: null,
    handled_at: handled,
    created_at: ts,
    finished_at: status === "running" ? null : ts + 1000,
  };
}

function makeChild(
  id: string,
  status: CollabChild["status"],
  turns: CollabTurn[],
  archived = false,
): CollabChild {
  return {
    child_id: id,
    title: id,
    provider: "codex",
    model: "gpt-5-mini",
    status,
    archived,
    active_bg_tasks: 0,
    turns,
  };
}

describe("协作树模型、裁剪、LRU 与界面交互回归", () => {
  let stopBoot: (() => void) | null = null;

  async function bootCollab(beforeLoad?: (bridge: ClientBridge) => void) {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    beforeLoad?.(bridge);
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
    return bridge;
  }

  const renderChat = () =>
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
  const childIdsOf = (el: Element) =>
    [...el.querySelectorAll("[data-collab-child]")].map((n) => n.getAttribute("data-collab-child"));

  beforeEach(() => {
    clearCollabViewMemory();
    stubMatchMedia(false);
  });

  afterEach(() => {
    cleanup();
    clearCollabViewMemory();
    stopBoot?.();
    stopBoot = null;
    setBridge(null);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("partitionCollabChildren 排序、未开始/归档零轮次归类、迟到 running 不回写，以及已删子会话彻底裁剪与真 LRU", async () => {
    const { active, history } = partitionCollabChildren([
      makeChild("hist-old", "idle", [makeTurn("hist-old", "done", 1000, 2000)]),
      makeChild("hist-new", "idle", [makeTurn("hist-new", "done", 3000, 4000)]),
      makeChild("done-unhandled", "idle", [makeTurn("done-unhandled", "done", 5000, null)]),
      makeChild("run-old", "running", [makeTurn("run-old", "running", 6000, null)]),
      makeChild("run-new", "running", [makeTurn("run-new", "running", 7000, null)]),
      makeChild("wait-1", "waiting_approval", [makeTurn("wait-1", "running", 6500, null)]),
      makeChild("err-1", "error", [makeTurn("err-1", "error", 8000, null)]),
    ]);
    expect(active.map((c) => c.child_id)).toEqual([
      "wait-1",
      "run-new",
      "run-old",
      "err-1",
      "done-unhandled",
    ]);
    expect(history.map((c) => c.child_id)).toEqual(["hist-new", "hist-old"]);

    const fresh = makeChild("fresh", "idle", []);
    const archivedEmpty = makeChild("old", "idle", [], true);
    expect(childState(fresh)).toBe("preparing");
    expect(isChildSettledAndHandled(fresh)).toBe(false);
    expect(isChildSettledAndHandled(archivedEmpty)).toBe(true);
    expect(partitionCollabChildren([fresh, archivedEmpty])).toMatchObject({
      active: [{ child_id: "fresh" }],
      history: [{ child_id: "old" }],
    });

    for (const [status, turnStatus, handled, expected] of [
      ["running", "done", 2000, "idle"],
      ["running", "error", null, "error"],
      ["waiting_approval", "running", null, "waiting_approval"],
    ] as const) {
      expect(
        mergeCollabSnapshot(undefined, [
          makeChild("c", status, [makeTurn("c", turnStatus, 1000, handled)]),
        ])[0]?.status,
      ).toBe(expected);
    }
    expect(mergeCollabSnapshot(undefined, [makeChild("c", "running", [])])[0]?.status).toBe(
      "running",
    );

    // 权威空快照与 restoreSessionList 彻底裁剪已删 waiting_approval 子会话及其过程缓存
    const parent = testSession({ id: "p1", title: "父会话", status: "idle", updated_at: 100 });
    const childSess = testSession({
      id: "c1",
      parent_id: "p1",
      status: "waiting_approval",
      updated_at: 100,
    });
    const waitChild = makeChild("c1", "waiting_approval", [
      makeTurn("c1", "running", 100, null, "p1"),
    ]);
    const tKey = collabTurnKey("hub-a", "p1", "c1", "t-c1");
    const [updated] = mergeCollabSnapshot(
      [waitChild],
      [
        makeChild("c1", "waiting_approval", [
          { ...makeTurn("c1", "done", 200, null, "p1"), turn_id: "done", end_seq: null },
        ]),
      ],
    );
    expect(updated?.turns.map((turn) => turn.turn_id)).toEqual(["done"]);
    expect(updated?.status).toBe("waiting_approval");
    expect(canInterruptChild({ ...parent, parent_id: "root" }, updated!)).toBe(true);
    expect(patchCollabOnSessionUpdated({}, { p1: { loaded: true } }, childSess).markDirty).toBe(
      "p1",
    );
    expect(mergeCollabSnapshot([waitChild], [])).toEqual([]);
    const committed = commitCollabSnapshot("hub-a", [waitChild], [], {
      [tKey]: { events: [], hasMore: false, loading: false, loaded: true, error: null },
    });
    expect(committed.collab).toEqual([]);
    expect(committed.collabTurnEvents[tKey]).toBeUndefined();
    expect(summarizeCollab(committed.collab).waiting).toBe(0);

    useMesh.setState({
      hubId: "hub-a",
      sessions: [parent, childSess],
      collabs: { p1: [waitChild] },
      collabTurnEvents: {
        [tKey]: { events: [], hasMore: false, loading: false, loaded: true, error: null },
      },
    });
    restoreSessionList([parent]);
    expect(useMesh.getState().collabs.p1).toBeUndefined();
    expect(useMesh.getState().collabTurnEvents[tKey]).toBeUndefined();

    // collabTurnEvents 32 键真 LRU（touch 保活 c1、淘汰 c2）与 droppedIds 清理
    const { bridge } = createTestBridge({
      invoke: async (_h, cmd) =>
        cmd.type === "get_collab_turn_events"
          ? { type: "collab_turn_events", events: [], has_more: false }
          : { type: "ok" },
    });
    setBridge(bridge);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A"),
      collabTurnEvents: {},
    });
    for (let i = 1; i <= 32; i += 1) {
      await loadCollabTurnEvents("p1", `c${i}`, `t${i}`);
    }
    touchCollabTurnKey(collabTurnKey("hub-a", "p1", "c1", "t1"));
    await loadCollabTurnEvents("p1", "c33", "t33");
    const keys = Object.keys(useMesh.getState().collabTurnEvents);
    expect(keys).toHaveLength(32);
    expect(keys).toContain(collabTurnKey("hub-a", "p1", "c1", "t1"));
    expect(keys).not.toContain(collabTurnKey("hub-a", "p1", "c2", "t2"));

    const reconciled = reconcileRestoredTimelines(
      [],
      ["c33"],
      {},
      {},
      {},
      useMesh.getState().collabTurnEvents,
      {},
      {},
    );
    expect(reconciled.collabTurnEvents[collabTurnKey("hub-a", "p1", "c33", "t33")]).toBeUndefined();
  });

  it("长会话折叠头部聚焦当前批次，展开支持单项停止并倒序收纳历史协作（历史项无停止按钮）", async () => {
    const bridge = await bootCollab();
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
      active_bg_tasks: 0,
      turns: [makeTurn("a-wait", "running", 9000, null)],
    };
    const activeRun: CollabChild = {
      ...base,
      child_id: "a-run",
      title: "运行中子项",
      status: "running",
      active_bg_tasks: 0,
      turns: [makeTurn("a-run", "running", 9500, null)],
    };
    act(() => {
      useMesh.setState((s) => ({
        collabs: { ...s.collabs, [COLLAB_PARENT_ID]: [...hist, activeRun, activeWait] },
      }));
    });

    renderChat();
    const collab = screen.getByRole("region", { name: "协作会话" });
    expect(within(collab).queryByText("0/2")).toBeNull();
    expect(within(collab).getByText(/待处理 1/)).toBeTruthy();
    expect(within(collab).getByText(/进行中 1/)).toBeTruthy();
    expect(within(collab).getByText(/历史 6/)).toBeTruthy();
    expect(within(collab).queryByRole("button", { name: "停止全部" })).toBeNull();

    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    expect(childIdsOf(collab)).toEqual(["a-wait", "a-run"]);

    fireEvent.click(within(collab).getByRole("button", { name: "停止 运行中子项" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith(MOCK_HUB_ID, {
        type: "interrupt_session",
        session_id: "a-run",
        turn_id: "t-a-run",
      }),
    );
    expect(
      invokeSpy.mock.calls.map(([, cmd]) => cmd).filter((cmd) => cmd.type === "interrupt_session"),
    ).toEqual([{ type: "interrupt_session", session_id: "a-run", turn_id: "t-a-run" }]);

    fireEvent.click(within(collab).getByRole("button", { name: /历史协作（6）/ }));
    const histList = within(collab).getByRole("list", { name: "历史协作列表" });
    expect(childIdsOf(histList)).toEqual(["h-5", "h-4", "h-3", "h-2", "h-1", "h-0"]);
    expect(within(histList).queryByRole("button", { name: /^停止 / })).toBeNull();
  });

  it("展开中的运行轮次进入或退出待审批时重拉明细", async () => {
    const turnCalls: string[] = [];
    await bootCollab((bridge) => {
      const rawInvoke = bridge.invoke.bind(bridge);
      vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, cmd) => {
        if (cmd.type === "get_collab_turn_events") turnCalls.push(cmd.turn_id);
        return rawInvoke(hubId, cmd);
      });
    });

    renderChat();
    const collab = screen.getByRole("region", { name: "协作会话" });
    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    const childRow = collab.querySelector('[data-collab-child="s-collab-4"]') as HTMLElement;
    fireEvent.click(within(childRow).getByRole("button", { name: "展开 归档压测 轮次" }));
    fireEvent.click(within(childRow).getByRole("button", { name: /第 2 轮/ }));
    await waitFor(() => expect(turnCalls).toEqual(["ct-4-2"]));

    const child = useMesh.getState().sessions.find((s) => s.id === "s-collab-4")!;
    act(() => {
      ingest([
        testEnvelope(
          useMesh.getState().lastSeq + 1,
          child.id,
          testApprovalEvent("ap-run", child.id, {
            tool_name: "bash",
            summary: "ls",
            created_at: Date.now(),
          }),
          Date.now(),
        ),
      ]);
    });
    await waitFor(() => expect(turnCalls).toHaveLength(2));

    const pushStatus = (status: Session["status"]) =>
      act(() =>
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
        ]),
      );
    pushStatus("waiting_approval");
    await waitFor(() => expect(turnCalls).toHaveLength(3));
    pushStatus("running");
    await waitFor(() => expect(turnCalls).toHaveLength(4));
  });

  it("全结清后从会话信息跳入工作区协作标签并往返子会话；面板 LRU 记忆恢复展开态与滚位", async () => {
    await bootCollab();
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

    render(
      <>
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />
        <Workspace narrow={false} />
      </>,
    );
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();
    expect(screen.queryByRole("button", { name: /子会话（4）/ })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /会话信息/ }));
    fireEvent.click(screen.getByRole("button", { name: "4 项" }));
    const list = await screen.findByRole("list", { name: "协作项列表" });
    const row = list.querySelector('[data-collab-child="s-collab-1"]') as HTMLElement;
    fireEvent.click(within(row).getByRole("button", { name: "展开 协议核对 轮次" }));
    expect(within(row).getByRole("button", { name: /第 1 轮/ })).toBeTruthy();

    fireEvent.click(within(row).getByRole("button", { name: /^协议核对/ }));
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s-collab-1"));
    fireEvent.click(await screen.findByRole("button", { name: "返回主会话" }));
    await waitFor(() => expect(useMesh.getState().activeId).toBe(COLLAB_PARENT_ID));

    // 重启验证协作面板 LRU 记忆与异步拉取撑高后的入屏露出
    cleanup();
    stopBoot?.();
    stopBoot = null;
    clearCollabViewMemory();

    const turnGate = deferred<{ type: "collab_turn_events"; has_more: boolean; events: [] }>();
    await bootCollab((bridge) => {
      const rawInvoke = bridge.invoke.bind(bridge);
      vi.spyOn(bridge, "invoke").mockImplementation((hubId, cmd) =>
        cmd.type === "get_collab_turn_events" ? turnGate.promise : rawInvoke(hubId, cmd),
      );
    });

    const releaseEvents: CustomEvent<{
      trigger: HTMLElement | null;
      container: HTMLElement | null;
    }>[] = [];
    const onRelease = (e: Event) => {
      releaseEvents.push(
        e as CustomEvent<{ trigger: HTMLElement | null; container: HTMLElement | null }>,
      );
    };
    window.addEventListener(CHAT_TOGGLE_EVENT, onRelease);
    try {
      const view = renderChat();
      const collabRegion = screen.getByRole("region", { name: "协作会话" });
      fireEvent.click(within(collabRegion).getByRole("button", { name: /协作/ }));
      fireEvent.click(within(collabRegion).getByRole("button", { name: /历史协作/ }));
      const memRow = view.container.querySelector(
        '[data-collab-child="s-collab-1"]',
      ) as HTMLElement;
      fireEvent.click(within(memRow).getByRole("button", { name: "展开 协议核对 轮次" }));
      fireEvent.click(within(memRow).getByRole("button", { name: /第 1 轮/ }));
      const countBeforeAsync = releaseEvents.length;
      expect(releaseEvents.at(-1)?.detail.container).toBeTruthy();

      await act(async () => {
        turnGate.resolve({ type: "collab_turn_events", has_more: false, events: [] });
        await Promise.resolve();
      });
      await waitFor(() => expect(releaseEvents.length).toBeGreaterThan(countBeforeAsync));

      const scrollBody = view.container.querySelector('[class*="scrollBody"]') as HTMLElement;
      scrollBody.scrollTop = 128;
      fireEvent.scroll(scrollBody);

      fireEvent.click(within(memRow).getByRole("button", { name: /^协议核对/ }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe("s-collab-1"));
      fireEvent.click(await screen.findByRole("button", { name: "返回主会话" }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe(COLLAB_PARENT_ID));
      const restoredRow = view.container.querySelector(
        '[data-collab-child="s-collab-1"]',
      ) as HTMLElement;
      expect(within(restoredRow).getByRole("button", { name: /第 1 轮/ })).toBeTruthy();
      expect((view.container.querySelector('[class*="scrollBody"]') as HTMLElement).scrollTop).toBe(
        128,
      );
    } finally {
      window.removeEventListener(CHAT_TOGGLE_EVENT, onRelease);
    }
  });

  it("TurnView 自动折叠/搜索命中展开、TurnFooter 错误详情仅开时触发、Flow 顶提示与未加载点击不误清通知目标", () => {
    const liveTurn = testTurn({
      key: "turn-live",
      turnId: "turn-live",
      state: "live",
      parts: [
        { id: "th-1", kind: "think", text: "推理步骤 alpha", ts: 1000 },
        {
          id: "tl-1",
          kind: "tool",
          name: "bash",
          input: "echo beta",
          output: "beta-output",
          ok: true,
          startedAt: 1001,
          durationMs: 10,
        },
        { id: "tx-1", kind: "text", text: "最终答复 gamma" },
      ],
    });
    const doneSameTurn = {
      ...liveTurn,
      state: "done" as const,
      finishedAt: 2000,
      durationMs: 1000,
    };
    const view = render(<TurnView sessionId="s1" turn={liveTurn} isLast isChild={false} />);
    expect(view.container.querySelector('[data-part-id="tx-1"]')).toBeTruthy();
    view.rerender(<TurnView sessionId="s1" turn={doneSameTurn} isLast isChild={false} />);
    expect(screen.getByRole("button", { name: /查看执行过程/ })).toBeTruthy();
    expect(view.container.querySelector('[data-part-id="tx-1"]')).toBeTruthy();
    view.unmount();

    expect(findMatchingEntries([doneSameTurn], "beta")).toEqual([
      { entryKey: "turn-live", partId: "tl-1" },
    ]);
    const histView = render(<TurnView sessionId="s1" turn={doneSameTurn} isLast isChild={false} />);
    expect(histView.container.querySelector("[data-search-part-hit]")).toBeNull();
    histView.rerender(
      <TurnView
        sessionId="s1"
        turn={doneSameTurn}
        isLast
        isChild={false}
        activeSearchPartId="tl-1"
      />,
    );
    expect(histView.container.querySelector("[data-search-part-hit]")?.textContent).toContain(
      "beta-output",
    );
    histView.unmount();

    const errTurn = testTurn({
      key: "turn-err",
      state: "error",
      parts: [],
      finishedAt: 2000,
      durationMs: 500,
      error: { code: "agent_connection", detail: "socket closed" },
    });
    const releaseSpy = vi.fn();
    window.addEventListener(CHAT_TOGGLE_EVENT, releaseSpy);
    try {
      const foot = render(<TurnFooter sessionId="s1" turn={errTurn} isLast />);
      expect(foot.container.querySelector("[data-turn-error]")).toBeTruthy();
      const details = foot.container.querySelector("details") as HTMLDetailsElement;
      details.open = true;
      fireEvent(details, new Event("toggle"));
      expect(releaseSpy).toHaveBeenCalledTimes(1);
      details.open = false;
      fireEvent(details, new Event("toggle"));
      expect(releaseSpy).toHaveBeenCalledTimes(1);
      foot.unmount();
    } finally {
      window.removeEventListener(CHAT_TOGGLE_EVENT, releaseSpy);
    }

    const session = testSession({
      id: "s-flow",
      title: "主会话",
      model: "gpt-5",
      cwd: "/tmp/repo",
      permission: "auto",
    });
    const flowProps = {
      session,
      entries: [doneSameTurn],
      loaded: true,
      loadingMore: false,
      range: { start: 0, end: 0, topPx: 0, bottomPx: 0 },
      topSpacerRef: { current: null },
      bottomSpacerRef: { current: null },
    };
    const flowView = render(<Flow {...flowProps} hasMore={false} />);
    expect(flowView.container.querySelector("[data-flow-origin]")).toBeNull();
    flowView.rerender(<Flow {...flowProps} hasMore />);
    flowView.rerender(<Flow {...flowProps} hasMore={false} />);
    expect(flowView.container.querySelector("[data-flow-origin]")).toBeTruthy();
    flowView.unmount();

    useMesh.setState({
      hubId: MOCK_HUB_ID,
      sessions: [session],
      activeId: session.id,
      timelines: { [session.id]: { ...testTimeline([]), loaded: false } },
      notificationTarget: {
        id: 77,
        hubId: MOCK_HUB_ID,
        sessionId: session.id,
        kind: "done",
        turnId: "turn-live",
      },
    });
    const chat = renderChat();
    fireEvent.pointerDown(chat.container.firstElementChild as HTMLElement);
    expect(useMesh.getState().notificationTarget?.id).toBe(77);
  });
});
