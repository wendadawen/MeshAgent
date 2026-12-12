// 对话内协作行为测试：4项8轮只读回放、归档/脱离快照、单独继续、停止全部、跨Hub/会话隔离、collab_turn_updated单调去重与通知抑制。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge, HubEvent } from "../src/bridge/interface";
import { makeSession } from "../src/bridge/mockData";
import type {
  CollabChild,
  CollabTurn,
  Command,
  Event as MeshEvent,
  EventEnvelope,
  Reply,
  Session,
} from "../src/protocol";
import { ensureLoaded } from "../src/state/actions";
import { collabTurnKey } from "../src/state/collaboration";
import * as connection from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function env(seq: number, sessionId: string, event: MeshEvent): EventEnvelope {
  return { seq, ts: 1000 + seq, session_id: sessionId, event };
}

function turnDone(turnId: string): MeshEvent {
  return {
    type: "turn_finished",
    turn_id: turnId,
    ok: true,
    interrupted: false,
    error: null,
    duration_ms: 100,
    wait_ms: 0,
    model: null,
    provider: null,
    usage: null,
  };
}

function makeTurn(
  parentId: string,
  childId: string,
  round: number,
  extra: Partial<CollabTurn> = {},
): CollabTurn {
  return {
    turn_id: `${childId}-t${round}`,
    parent_id: parentId,
    child_id: childId,
    round,
    status: "done",
    start_seq: round * 10 - 9,
    end_seq: round * 10,
    summary: `${childId} 第 ${round} 轮结论`,
    error: null,
    handled_at: null,
    created_at: 1000 + round,
    finished_at: 1500 + round,
    ...extra,
  };
}

function makeChild(
  parentId: string,
  childId: string,
  title: string,
  turns: CollabTurn[],
  extra: Partial<CollabChild> = {},
): CollabChild {
  return {
    child_id: childId,
    title,
    provider: "codex",
    model: "gpt-5.6-sol",
    status: "idle",
    detached: false,
    archived: false,
    turns,
    ...extra,
  };
}

function parentEvents(sid: string): EventEnvelope[] {
  return [
    env(1, sid, { type: "user_message", text: "请并行推进四项排查", images: [] }),
    env(2, sid, { type: "turn_started", turn_id: "p-t1", kind: "chat" }),
    env(3, sid, {
      type: "native_agents_updated",
      agents: [{ id: "na-1", status: "completed", model: "内置", task: "原生任务" }],
    }),
    env(4, sid, { type: "text_delta", text: "主对话最终回复" }),
    env(5, sid, turnDone("p-t1")),
  ];
}

function detailReply(
  session: Session,
  events: EventEnvelope[],
  collab?: CollabChild[],
): Extract<Reply, { type: "session_detail" }> {
  return {
    type: "session_detail",
    session,
    events,
    has_more: false,
    queue: [],
    pending_approvals: [],
    pending_questions: [],
    ...(collab !== undefined ? { collab } : {}),
  };
}

function seedState(
  parent: Session,
  extra: Session[] = [],
  collab: CollabChild[] = [],
  hubId = "hub-a",
) {
  useMesh.setState({
    hubId,
    hubName: hubId,
    connection: {
      state: "connected",
      server: {
        node_id: hubId,
        name: hubId,
        version: "0.5.31",
        platform: "macos",
        data_dir: "/tmp/mesh",
        log_path: "",
      },
      latestSeq: 20,
      latencyMs: 2,
      via: "lan",
    },
    sessions: [parent, ...extra],
    activeId: parent.id,
    newChat: null,
    mode: "chat",
    narrowView: "chat",
    timelines: { [parent.id]: { ...foldEvents(parentEvents(parent.id)), loaded: true } },
    collabs: collab.length ? { [parent.id]: collab } : {},
    collabDirty: {},
    collabTurnEvents: {},
    drafts: {},
    queues: {},
    runStartedAt: {},
    providers: [],
    toasts: [],
    pendingVersion: 0,
  });
}

function makeStubBridge(
  onInvoke: (hubId: string, cmd: Command) => Promise<Reply>,
  onSubscribe: (cb: (e: HubEvent) => void) => void,
): ClientBridge {
  return {
    capabilities: {
      platform: "web",
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    },
    listHubs: vi.fn().mockResolvedValue([]),
    pairHub: vi.fn(),
    removeHub: vi.fn(),
    updateHubNetwork: vi.fn(),
    connect: vi.fn().mockResolvedValue(undefined),
    disconnect: vi.fn().mockResolvedValue(undefined),
    getHubState: vi.fn(),
    invoke: vi.fn(onInvoke),
    subscribe: vi.fn((cb: (e: HubEvent) => void) => {
      onSubscribe(cb);
      return () => undefined;
    }),
    localHubStatus: vi.fn(),
    startLocalHub: vi.fn(),
    openExternal: vi.fn(),
    notify: vi.fn(),
    syncNotifyPrefs: vi.fn().mockResolvedValue(undefined),
    onBackRequest: vi.fn(() => () => undefined),
    onHostResume: vi.fn(() => () => undefined),
    isIgnoringBatteryOptimizations: vi.fn().mockResolvedValue(true),
    requestIgnoreBatteryOptimizations: vi.fn().mockResolvedValue(undefined),
    requestCamera: vi.fn().mockResolvedValue(true),
  } as unknown as ClientBridge;
}

describe("对话内协作界面与 collab_turn_updated 增量接线", () => {
  beforeEach(() => {
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }));
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it.each([false, true])(
    "4项8轮折叠一行、展开呈4项且与原生代理分离；按轮只读查看不消费 handled_at（窄屏：%s）",
    async (narrow) => {
      const parent = makeSession({ id: "p1", title: "主任务", status: "idle" });
      const children = [1, 2, 3, 4].map((i) =>
        makeChild("p1", `c${i}`, `协作项 ${i}`, [
          makeTurn("p1", `c${i}`, 1),
          makeTurn("p1", `c${i}`, 2),
        ]),
      );
      seedState(parent);
      useMesh.setState({ timelines: {} });

      const invokeSpy = vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
        if (cmd.type === "get_session" && cmd.session_id === "p1") {
          return detailReply(parent, parentEvents("p1"), children);
        }
        if (cmd.type === "get_collab_turn_events") {
          return cmd.after_seq
            ? {
                type: "collab_turn_events",
                has_more: false,
                events: [env(15, cmd.child_id, { type: "text_delta", text: "第二页完整结果" })],
              }
            : {
                type: "collab_turn_events",
                has_more: true,
                events: [
                  env(11, cmd.child_id, { type: "user_message", text: "检查模块 1", images: [] }),
                  env(12, cmd.child_id, {
                    type: "turn_started",
                    turn_id: cmd.turn_id,
                    kind: "chat",
                  }),
                  env(13, cmd.child_id, {
                    type: "tool_started",
                    call_id: "call-1",
                    name: "read_file",
                    input_summary: "src/main.rs",
                  }),
                  env(14, cmd.child_id, {
                    type: "tool_finished",
                    call_id: "call-1",
                    ok: true,
                    output_summary: "ok",
                  }),
                ],
              };
        }
        return { type: "ok" };
      });

      await act(async () => {
        await ensureLoaded("p1");
      });

      const { container } = render(
        <ChatView narrow={narrow} collapsed={false} onExpand={() => {}} />,
      );
      expect(screen.getByRole("button", { name: /原生子代理 1/ })).toBeTruthy();
      const collab = screen.getByRole("region", { name: "协作会话" });
      expect(within(collab).getByText("已完成 4/4")).toBeTruthy();
      expect(within(collab).getByText("共 8 轮")).toBeTruthy();
      expect(container.querySelectorAll("[data-entry-key]")).toHaveLength(2);
      // 折叠态不触发按轮读取
      expect(invokeSpy.mock.calls.some(([c]) => c.type === "get_collab_turn_events")).toBe(false);

      fireEvent.click(within(collab).getByRole("button", { name: /协作会话/ }));
      expect(collab.querySelectorAll("[data-collab-child]")).toHaveLength(4);
      fireEvent.click(within(collab).getByRole("button", { name: /协作项 1/ }));
      fireEvent.click(within(collab).getByRole("button", { name: /第 2 轮/ }));

      await waitFor(() => expect(within(collab).getByText("检查模块 1")).toBeTruthy());
      expect(collab.querySelector('[data-collab-turn="c1-t2"][data-readonly="true"]')).toBeTruthy();
      fireEvent.click(within(collab).getByRole("button", { name: "加载更多过程" }));
      await waitFor(() => expect(within(collab).getByText("第二页完整结果")).toBeTruthy());

      // UI 展开查看绝不消费 handled_at、不发聊天消息
      expect(useMesh.getState().collabs.p1?.[0]?.turns[1]?.handled_at).toBeNull();
      const calls = invokeSpy.mock.calls.map(([c]) => c);
      expect(calls.some((c) => c.type === "send_message")).toBe(false);
      expect(calls.filter((c) => c.type === "get_collab_turn_events")).toEqual([
        { type: "get_collab_turn_events", parent_id: "p1", child_id: "c1", turn_id: "c1-t2" },
        {
          type: "get_collab_turn_events",
          parent_id: "p1",
          child_id: "c1",
          turn_id: "c1-t2",
          after_seq: 14,
        },
      ]);
    },
  );

  it("归档与脱离后保留只读快照，不能再单独继续或停止全部", async () => {
    const parent = makeSession({ id: "p-arch", title: "旧主会话", archived: true });
    const detached = makeChild("p-arch", "c-det", "已脱离任务", [makeTurn("p-arch", "c-det", 1)], {
      detached: true,
    });
    const legacy = makeChild("p-arch", "c-old", "旧归档任务", [makeTurn("p-arch", "c-old", 1)], {
      archived: true,
    });
    seedState(parent, [], [detached, legacy]);

    vi.spyOn(connection, "invoke").mockImplementation(async (cmd) =>
      cmd.type === "get_collab_turn_events"
        ? {
            type: "collab_turn_events",
            has_more: false,
            events: [env(3, cmd.child_id, { type: "text_delta", text: "脱离前截断快照内容" })],
          }
        : { type: "ok" },
    );

    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const collab = screen.getByRole("region", { name: "协作会话" });
    expect(within(collab).queryByRole("button", { name: "停止全部" })).toBeNull();
    fireEvent.click(within(collab).getByRole("button", { name: /协作会话/ }));
    expect(within(collab).getByText("已独立")).toBeTruthy();
    expect(within(collab).getByText("已归档")).toBeTruthy();
    expect(within(collab).queryByRole("button", { name: "单独继续" })).toBeNull();

    fireEvent.click(within(collab).getByRole("button", { name: /已脱离任务/ }));
    fireEvent.click(within(collab).getByRole("button", { name: /第 1 轮/ }));
    await waitFor(() => expect(within(collab).getByText("脱离前截断快照内容")).toBeTruthy());
    expect(within(collab).getByText(/只读快照/)).toBeTruthy();
  });

  it("单独继续转为独立会话并选中，不重发命令；普通停止不连带，停止全部覆盖父空闲子仍忙", async () => {
    const parent = makeSession({ id: "p1", title: "主会话", status: "running" });
    const childSession = makeSession({
      id: "c1",
      title: "子任务",
      parent_id: "p1",
      status: "running",
    });
    const detached = { ...childSession, parent_id: null };
    const runningChild = makeChild(
      "p1",
      "c1",
      "子任务",
      [makeTurn("p1", "c1", 1, { status: "running", end_seq: null })],
      { status: "running" },
    );
    seedState(parent, [childSession], [runningChild]);

    const invokeSpy = vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
      if (cmd.type === "detach_session" && cmd.session_id === "c1") {
        return { type: "session", ...detached };
      }
      if (cmd.type === "get_session" && cmd.session_id === "c1") return detailReply(detached, []);
      return { type: "ok" };
    });

    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    // 普通停止不连带
    fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith({ type: "interrupt_session", session_id: "p1" }),
    );
    expect(invokeSpy.mock.calls.some(([c]) => c.type === "interrupt_session_all")).toBe(false);

    // 父空闲子仍忙：仍可点击停止全部
    invokeSpy.mockClear();
    act(() => useMesh.setState({ sessions: [{ ...parent, status: "idle" }, childSession] }));
    expect(screen.queryByRole("button", { name: "停止当前执行" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "停止全部" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith({ type: "interrupt_session_all", session_id: "p1" }),
    );

    // 单独继续转为独立会话并选中，不发 send_message
    const collab = screen.getByRole("region", { name: "协作会话" });
    fireEvent.click(within(collab).getByRole("button", { name: /协作会话/ }));
    fireEvent.click(within(collab).getByRole("button", { name: "单独继续" }));
    await waitFor(() => expect(useMesh.getState().activeId).toBe("c1"));
    expect(useMesh.getState().sessions.find((s) => s.id === "c1")?.parent_id).toBeNull();
    expect(useMesh.getState().collabs.p1?.[0]?.detached).toBe(true);
    expect(invokeSpy.mock.calls.map(([c]) => c.type)).not.toContain("send_message");
  });

  it("切主机与切会话时过期回包不串台", async () => {
    const parentA = makeSession({ id: "same-p", title: "主机A主会话" });
    const parentB = makeSession({ id: "other-p", title: "另一主会话" });
    const childA = makeChild("same-p", "c1", "A项", [makeTurn("same-p", "c1", 1)]);
    const childB = makeChild("other-p", "c1", "B项", [makeTurn("other-p", "c1", 1)]);
    seedState(parentA, [parentB], [childA], "hub-a");
    useMesh.setState((s) => ({
      timelines: {
        ...s.timelines,
        "other-p": { ...foldEvents(parentEvents("other-p")), loaded: true },
      },
      collabs: { ...s.collabs, "other-p": [childB] },
    }));

    const slowA = deferred<Reply>();
    vi.spyOn(connection, "invoke").mockImplementation((cmd) => {
      if (cmd.type === "get_collab_turn_events" && cmd.parent_id === "same-p") return slowA.promise;
      if (cmd.type === "get_collab_turn_events" && cmd.parent_id === "other-p") {
        return Promise.resolve({
          type: "collab_turn_events",
          has_more: false,
          events: [env(2, "c1", { type: "text_delta", text: "会话B真实内容" })],
        });
      }
      return Promise.resolve({ type: "ok" });
    });

    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: /协作会话/ }));
    fireEvent.click(screen.getByRole("button", { name: /A项/ }));
    fireEvent.click(screen.getByRole("button", { name: /第 1 轮/ }));

    act(() => useMesh.setState({ activeId: "other-p" }));
    fireEvent.click(screen.getByRole("button", { name: /协作会话/ }));
    fireEvent.click(screen.getByRole("button", { name: /B项/ }));
    fireEvent.click(screen.getByRole("button", { name: /第 1 轮/ }));
    await waitFor(() => expect(screen.getByText("会话B真实内容")).toBeTruthy());

    act(() => useMesh.setState({ hubId: "hub-b", collabTurnEvents: {} }));
    await act(async () => {
      slowA.resolve({
        type: "collab_turn_events",
        has_more: false,
        events: [env(1, "c1", { type: "text_delta", text: "旧主机A泄露内容" })],
      });
      await Promise.resolve();
    });

    expect(
      useMesh.getState().collabTurnEvents[collabTurnKey("hub-b", "same-p", "c1", "c1-t1")],
    ).toBeUndefined();
    expect(screen.queryByText("旧主机A泄露内容")).toBeNull();
  });

  it("collab_turn_updated 单调去重升级不拉 get_session、不覆草稿，未知子仅脏补一次，抑制子完成通知并保留真人请求", async () => {
    const parent = makeSession({ id: "p1", title: "主会话" });
    const child = makeSession({
      id: "c1",
      title: "附着子会话",
      parent_id: "p1",
      status: "running",
    });
    const solo = makeSession({ id: "solo", title: "独立会话", parent_id: null });
    let listener: ((e: HubEvent) => void) | null = null;
    const bridge = makeStubBridge(
      async (_hubId, cmd) =>
        cmd.type === "get_session" && cmd.session_id === "p1"
          ? detailReply(
              parent,
              [],
              [
                makeChild("p1", "c1", "附着子会话", [
                  makeTurn("p1", "c1", 1, { status: "done", end_seq: 10, handled_at: 3000 }),
                ]),
                makeChild("p1", "c-unknown", "补齐子会话", [makeTurn("p1", "c-unknown", 1)]),
              ],
            )
          : { type: "ok" },
      (cb) => {
        listener = cb;
      },
    );

    const stop = connection.startConnection(bridge);
    try {
      seedState(
        parent,
        [child, solo],
        [
          makeChild("p1", "c1", "附着子会话", [
            makeTurn("p1", "c1", 1, { status: "running", end_seq: null, summary: "已有摘要" }),
          ]),
        ],
      );
      useMesh.setState({ drafts: { p1: { text: "正在编辑的草稿", images: [] } } });
      const timelineBefore = useMesh.getState().timelines.p1;

      // 1) 实时 collab_turn_updated 升级 running -> done -> handled，保留已有 summary，零 get_session
      const doneTurn = makeTurn("p1", "c1", 1, {
        status: "done",
        end_seq: 10,
        summary: null,
        handled_at: null,
      });
      const handledTurn = { ...doneTurn, handled_at: 3000 };
      const staleRegress = makeTurn("p1", "c1", 1, {
        status: "running",
        end_seq: null,
        summary: null,
        handled_at: null,
      });
      expect(
        ingest([
          env(21, "p1", { type: "collab_turn_updated", turn: doneTurn }),
          env(22, "p1", { type: "collab_turn_updated", turn: handledTurn }),
          // 重复与乱序回退事件均不得回退终态或 handled_at
          env(23, "p1", { type: "collab_turn_updated", turn: handledTurn }),
          env(24, "p1", { type: "collab_turn_updated", turn: staleRegress }),
          // 归属不一致的事件直接丢弃
          env(25, "other-parent", {
            type: "collab_turn_updated",
            turn: makeTurn("p1", "c1", 2, { status: "running" }),
          }),
        ]),
      ).toEqual([]);

      const turns = useMesh.getState().collabs.p1?.[0]?.turns ?? [];
      expect(turns).toHaveLength(1);
      expect(turns[0]).toMatchObject({
        turn_id: "c1-t1",
        status: "done",
        end_seq: 10,
        handled_at: 3000,
        summary: "已有摘要",
      });
      expect(useMesh.getState().timelines.p1).toBe(timelineBefore);
      expect(useMesh.getState().drafts.p1?.text).toBe("正在编辑的草稿");
      expect(bridge.invoke).not.toHaveBeenCalled();

      // 2) 通知抑制：附着子 turn_finished 不发通知，真人审批/提问与独立会话保留通知
      expect(ingest([env(26, "c1", turnDone("c1-t1"))])).toEqual([]);
      const human = ingest([
        env(27, "c1", {
          type: "approval_requested",
          request: {
            id: "ap-1",
            tool: "bash",
            command: "ls",
            reason: null,
            awaiting_parent: false,
          },
        }),
        env(28, "c1", {
          type: "question_requested",
          request: {
            id: "q-1",
            prompt: "请选择方案",
            options: [],
            items: [],
            deferred: false,
            awaiting_parent: false,
          },
        }),
      ]);
      expect(human.map((a) => a.kind)).toEqual(["approval", "question"]);
      expect(ingest([env(29, "solo", turnDone("solo-t1"))]).map((a) => a.kind)).toEqual(["done"]);

      // 3) 未知子会话的 collab_turn_updated 才标脏并有限补取一次快照，且不覆草稿
      act(() => {
        listener?.({
          kind: "event",
          hubId: "hub-a",
          envelope: env(30, "p1", {
            type: "collab_turn_updated",
            turn: makeTurn("p1", "c-unknown", 1, { summary: null }),
          }),
        });
      });
      await waitFor(() => expect(useMesh.getState().collabs.p1).toHaveLength(2));
      expect(bridge.invoke).toHaveBeenCalledTimes(1);
      expect(bridge.invoke).toHaveBeenCalledWith("hub-a", {
        type: "get_session",
        session_id: "p1",
        before_seq: null,
        limit: 1,
      });
      expect(useMesh.getState().drafts.p1?.text).toBe("正在编辑的草稿");
      expect(useMesh.getState().timelines.p1).toBe(timelineBefore);
    } finally {
      stop();
    }
  });
});
