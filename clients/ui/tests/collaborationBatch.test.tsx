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
} from "../src/state/collabModel";
import * as connection from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { ChatSearchBar, findMatchingEntries } from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import { clearCollabViewMemory } from "../src/views/chat/Collaboration";
import { Flow } from "../src/views/chat/Flow";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnView } from "../src/views/chat/TurnView";
import { Workspace } from "../src/views/workspace/Workspace";
import { stubMatchMedia } from "./fixtures/stubs";
import {
  deferred,
  testApprovalEvent,
  testEnvelope,
  testSession,
  testTimeline,
  testTurn,
} from "./fixtures/domain";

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
    clearCollabViewMemory();
    stubMatchMedia(false);
  });

  afterEach(() => {
    cleanup();
    clearCollabViewMemory();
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
      model: "gpt-5-mini",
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
      model: "gpt-5-mini",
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
    expect(within(collab).queryByText("0/2")).toBeNull();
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

  it("全部子会话结清后顶栏不再放突兀胶囊，可从会话信息跳入工作区「协作」标签回放历史并往返子会话", async () => {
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

    render(
      <>
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />
        <Workspace narrow={false} />
      </>,
    );
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();
    // 顶栏不再渲染独立的「子会话（4）」突兀胶囊。
    expect(screen.queryByRole("button", { name: /子会话（4）/ })).toBeNull();

    // 从「会话信息」弹层里的「子会话 · 4 项」直达右侧工作区「协作」标签查看全部历史子会话。
    fireEvent.click(screen.getByRole("button", { name: /会话信息/ }));
    fireEvent.click(screen.getByRole("button", { name: "4 项" }));
    const list = await screen.findByRole("list", { name: "协作项列表" });
    const row = list.querySelector('[data-collab-child="s-collab-1"]');
    if (!(row instanceof HTMLElement)) throw new Error("工作区协作标签缺少已完成子会话 s-collab-1");
    fireEvent.click(within(row).getByRole("button", { name: /协议核对/ }));
    expect(within(row).getByRole("button", { name: /第 1 轮/ })).toBeTruthy();

    // 点击「打开协作完整对话」直接切入该子会话，顶栏立刻出现「返回主会话」按钮，点击一键返回主会话。
    fireEvent.click(within(row).getByRole("button", { name: "打开协作完整对话" }));
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s-collab-1"));
    const backBtn = await screen.findByRole("button", { name: "返回主会话" });
    fireEvent.click(backBtn);
    await waitFor(() => expect(useMesh.getState().activeId).toBe(COLLAB_PARENT_ID));
  });

  it("协作面板 LRU 记忆在主子会话往返后恢复展开态、历史区、展开子项与滚位，且异步拉取后未手滚则再次露出", async () => {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    const turnGate = deferred<{ type: "collab_turn_events"; has_more: boolean; events: [] }>();
    const rawInvoke = bridge.invoke.bind(bridge);
    vi.spyOn(bridge, "invoke").mockImplementation((hubId, cmd) => {
      if (cmd.type === "get_collab_turn_events") return turnGate.promise;
      return rawInvoke(hubId, cmd);
    });
    stopBoot = connection.startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().sessions.some((s) => s.id === COLLAB_PARENT_ID)).toBe(true);
    });
    await act(async () => {
      useMesh.setState({ activeId: COLLAB_PARENT_ID, mode: "chat", narrowView: "chat" });
      await ensureLoaded(COLLAB_PARENT_ID);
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
    window.addEventListener("mesh:release-stick", onRelease);
    try {
      const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
      const collabRegion = screen.getByRole("region", { name: "协作会话" });
      fireEvent.click(within(collabRegion).getByRole("button", { name: /协作/ }));
      fireEvent.click(within(collabRegion).getByRole("button", { name: /历史协作/ }));
      const row = view.container.querySelector('[data-collab-child="s-collab-1"]') as HTMLElement;
      fireEvent.click(within(row).getByRole("button", { name: /协议核对/ }));
      fireEvent.click(within(row).getByRole("button", { name: /第 1 轮/ }));
      const countBeforeAsync = releaseEvents.length;
      expect(releaseEvents.at(-1)?.detail.container).toBeTruthy();

      // 异步拉取完成撑高后，未手动滚走会再触发一次入屏露出。
      await act(async () => {
        turnGate.resolve({ type: "collab_turn_events", has_more: false, events: [] });
        await Promise.resolve();
      });
      await waitFor(() => expect(releaseEvents.length).toBeGreaterThan(countBeforeAsync));

      const scrollBody = view.container.querySelector('[class*="scrollBody"]') as HTMLElement;
      scrollBody.scrollTop = 128;
      fireEvent.scroll(scrollBody);

      // 切入子会话再返回主会话，协作面板展开态、已展开子项与滚动位置原样恢复。
      fireEvent.click(within(row).getByRole("button", { name: "打开协作完整对话" }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe("s-collab-1"));
      fireEvent.click(await screen.findByRole("button", { name: "返回主会话" }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe(COLLAB_PARENT_ID));
      const restoredRow = view.container.querySelector(
        '[data-collab-child="s-collab-1"]',
      ) as HTMLElement;
      expect(within(restoredRow).getByRole("button", { name: /第 1 轮/ })).toBeTruthy();
      const restoredBody = view.container.querySelector('[class*="scrollBody"]') as HTMLElement;
      expect(restoredBody.scrollTop).toBe(128);
    } finally {
      window.removeEventListener("mesh:release-stick", onRelease);
    }
  });

  it("TurnView live->done 默认自动折叠执行过程并标记语义 data-part-id 供滚动锚点零跳动回补", async () => {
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
    // live -> done 自动折叠执行过程，把正文直接呈现给用户并保留稳定 data-part-id 锚点。
    expect(screen.getByRole("button", { name: /查看执行过程/ })).toBeTruthy();
    expect(view.container.querySelector('[data-part-id="tx-1"]')).toBeTruthy();
    view.unmount();

    // 历史加载的 done 回合默认折叠，仅当 activeSearchPartId 命中时自动展开对应部件并标记 data-search-part-hit。
    const matches = findMatchingEntries([doneSameTurn], "beta");
    expect(matches).toEqual([{ entryKey: "turn-live", partId: "tl-1" }]);
    const histView = render(<TurnView sessionId="s1" turn={doneSameTurn} isLast isChild={false} />);
    expect(screen.getByRole("button", { name: /查看执行过程/ })).toBeTruthy();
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
    const hitNode = histView.container.querySelector("[data-search-part-hit]");
    expect(hitNode).toBeTruthy();
    expect(hitNode?.textContent).toContain("beta-output");
    histView.unmount();

    // TurnFooter 失败区挂 data-turn-error，且 details 仅在 open=true 时触发 mesh:release-stick。
    const errTurn = testTurn({
      key: "turn-err",
      state: "error",
      parts: [],
      finishedAt: 2000,
      durationMs: 500,
      error: { code: "agent_connection", detail: "socket closed" },
    });
    const releaseSpy = vi.fn();
    window.addEventListener("mesh:release-stick", releaseSpy);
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
      window.removeEventListener("mesh:release-stick", releaseSpy);
    }

    // Flow 最早一页加载完保留 .moreWrap 轻量提示防顶部突跳；ChatView 未加载完时偶发点击不提前清除 notificationTarget。
    const session: Session = testSession({
      id: "s-flow",
      title: "主会话",
      model: "gpt-5",
      cwd: "/tmp/repo",
      permission: "auto",
    });
    const flowView = render(
      <Flow
        session={session}
        entries={[doneSameTurn]}
        loaded
        hasMore={false}
        loadingMore={false}
        range={{ start: 0, end: 0, topPx: 0, bottomPx: 0 }}
        topSpacerRef={{ current: null }}
        bottomSpacerRef={{ current: null }}
      />,
    );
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
    const chat = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.pointerDown(chat.container.firstElementChild as HTMLElement);
    expect(useMesh.getState().notificationTarget?.id).toBe(77);
    expect(ChatSearchBar).toBeTruthy();
  });
});
