// 对话内协作行为测试：4项8轮只读回放、归档快照、停止全部、跨Hub/会话隔离、collab_turn_updated单调去重与通知抑制。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BridgeEvent, ClientBridge } from "../src/bridge/interface";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import { COLLAB_PARENT_ID, createCollabMockBridge } from "./fixtures/mockCollab";
import type { CollabTurn, Event as MeshEvent, Session } from "../src/protocol";
import { ensureLoaded } from "../src/state/actions";
import * as connection from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { ChatView } from "../src/views/chat/ChatView";
import { clearCollabViewMemory } from "../src/views/chat/Collaboration";
import {
  testApprovalEvent,
  testEnvelope,
  testQuestionEvent,
  testTurnFinished,
} from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

const env = (seq: number, session_id: string, event: MeshEvent) =>
  testEnvelope(seq, session_id, event, 1000 + seq);

const turnDone = (turn_id: string): MeshEvent =>
  testTurnFinished(turn_id, true, { duration_ms: 100 });

const setSessionStatus = (id: string, status: Session["status"]) =>
  act(() =>
    useMesh.setState((s) => ({
      sessions: s.sessions.map((x) => (x.id === id ? { ...x, status } : x)),
    })),
  );

describe("对话内协作界面与 collab_turn_updated 增量接线", () => {
  let stopBoot: (() => void) | null = null;

  async function bootCollab(beforeLoad?: (bridge: ClientBridge) => Promise<void> | void) {
    useMesh.setState({ collabs: {}, collabDirty: {}, collabTurnEvents: {}, timelines: {} });
    const bridge = createCollabMockBridge("collaboration");
    let emitEvent: ((e: BridgeEvent) => void) | null = null;
    const rawSubscribe = bridge.subscribe.bind(bridge);
    bridge.subscribe = (cb) => {
      emitEvent = cb;
      return rawSubscribe(cb);
    };
    stopBoot = connection.startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.some((s) => s.id === COLLAB_PARENT_ID)).toBe(true);
    });
    await beforeLoad?.(bridge);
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
    return { bridge, emit: (e: BridgeEvent) => emitEvent?.(e) };
  }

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

  it.each([false, true])(
    "协作卡片先列当前批次、历史收起；每项两行，点一下直接进对话（窄屏：%s）",
    async (narrow) => {
      await bootCollab();
      useMesh.setState((s) => ({
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: s.collabs[COLLAB_PARENT_ID]!.map((c) =>
            c.child_id === "s-collab-3"
              ? { ...c, turns: c.turns.map((t) => ({ ...t, error: "测试超时" })) }
              : c,
          ),
        },
      }));
      const { container } = render(
        <ChatView narrow={narrow} collapsed={false} onExpand={() => {}} />,
      );
      const collab = screen.getByRole("region", { name: "协作会话" });
      // 当前未结清批次 3 项（进行中 1、出错 1、待回执完成 1），已结清的 1 项归入历史。
      for (const text of [/完成 1\/3/, /进行中 1/, /出错 1/, /历史 1/]) {
        expect(within(collab).getByText(text)).toBeTruthy();
      }
      expect(container.querySelectorAll("[data-entry-key]")).toHaveLength(2);

      fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
      const rows = () => [...collab.querySelectorAll<HTMLElement>("[data-collab-child]")];
      expect(rows().map((el) => el.dataset.collabChild)).toEqual([
        "s-collab-4",
        "s-collab-3",
        "s-collab-2",
      ]);
      // 进行中只有跳动的时间，出错才写字并给出原因；没有分轮展开箭头。
      expect(rows()[0]!.textContent).not.toMatch(/进行中|轮/);
      expect(rows()[1]!.textContent).toContain("出错");
      expect(within(rows()[1]!).getByText("测试超时")).toBeTruthy();
      expect(within(collab).queryByRole("button", { name: /轮次/ })).toBeNull();

      fireEvent.click(within(collab).getByRole("button", { name: /历史协作（1）/ }));
      expect(rows()).toHaveLength(4);
      fireEvent.click(rows()[2]!.querySelector("button")!);
      expect(useMesh.getState().activeId).toBe("s-collab-2");
    },
  );

  it("主会话归档后，协作项仍能点进去看完整过程", async () => {
    await bootCollab(async (bridge) => {
      await bridge.invoke(MOCK_HUB_ID, {
        type: "archive_session",
        session_id: COLLAB_PARENT_ID,
        archived: true,
      });
    });
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const collab = screen.getByRole("region", { name: "协作会话" });
    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    expect(within(collab).getAllByText(/已归档/).length).toBeGreaterThan(0);
    fireEvent.click(within(collab).getByText("归档压测"));
    expect(useMesh.getState().activeId).toBe("s-collab-4");
  });

  it("普通停止不连带，停止全部覆盖父空闲子仍忙", async () => {
    const { bridge } = await bootCollab();
    const rawInvoke = bridge.invoke.bind(bridge);
    const invokeSpy = vi
      .spyOn(bridge, "invoke")
      .mockImplementation(async (hubId, cmd) =>
        cmd.type === "interrupt_session" && cmd.session_id === COLLAB_PARENT_ID
          ? { type: "ok" }
          : rawInvoke(hubId, cmd),
      );

    // 普通停止不连带
    setSessionStatus(COLLAB_PARENT_ID, "running");
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith(MOCK_HUB_ID, {
        type: "interrupt_session",
        session_id: COLLAB_PARENT_ID,
      }),
    );
    expect(
      invokeSpy.mock.calls.map(([, cmd]) => cmd).filter((cmd) => cmd.type === "interrupt_session"),
    ).toEqual([{ type: "interrupt_session", session_id: COLLAB_PARENT_ID }]);

    // 父空闲子仍忙（s-collab-4 运行中）：协作区不展示易误触的「停止全部」，展开后仅支持对单项子会话停止。
    invokeSpy.mockClear();
    setSessionStatus(COLLAB_PARENT_ID, "idle");
    expect(screen.queryByRole("button", { name: "停止当前执行" })).toBeNull();
    expect(screen.queryByRole("button", { name: "停止全部" })).toBeNull();

    const collab = screen.getByRole("region", { name: "协作会话" });
    fireEvent.click(within(collab).getByRole("button", { name: /协作/ }));
    expect(within(collab).queryByRole("button", { name: "停止全部" })).toBeNull();
    fireEvent.click(within(collab).getByRole("button", { name: "停止 归档压测" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith(MOCK_HUB_ID, {
        type: "interrupt_session",
        session_id: "s-collab-4",
        turn_id: "ct-4-2",
      }),
    );
    expect(invokeSpy.mock.calls.map(([, c]) => c.type)).not.toContain("send_message");
  });

  it("collab_turn_updated 单调去重升级不拉 get_session、不覆草稿，未知子仅脏补一次，抑制子完成通知并保留真人请求", async () => {
    const { bridge, emit } = await bootCollab();
    const rawInvoke = bridge.invoke.bind(bridge);
    const child4 = useMesh
      .getState()
      .collabs[COLLAB_PARENT_ID]?.find((c) => c.child_id === "s-collab-4");
    const runningTurn = child4?.turns[1];
    if (!child4 || !runningTurn) throw new Error("缺少运行中的模拟协作轮次");

    // 实时升级不覆盖正在编辑的草稿。
    useMesh.setState({
      drafts: { [COLLAB_PARENT_ID]: { text: "正在编辑的草稿", images: [] } },
    });

    const unknownTurn: CollabTurn = {
      ...runningTurn,
      turn_id: "c-unknown-t1",
      child_id: "c-unknown",
      round: 1,
      status: "done",
      end_seq: runningTurn.start_seq! + 1,
      handled_at: null,
    };
    const invokeSpy = vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, cmd) => {
      const reply = await rawInvoke(hubId, cmd);
      if (
        cmd.type === "get_collab_snapshot" &&
        cmd.parent_id === COLLAB_PARENT_ID &&
        reply.type === "collab_snapshot"
      ) {
        return {
          ...reply,
          collab: [
            ...(reply.collab ?? []),
            { ...child4, child_id: "c-unknown", title: "补齐子会话", turns: [unknownTurn] },
          ],
        };
      }
      return reply;
    });

    const timelineBefore = useMesh.getState().timelines[COLLAB_PARENT_ID];
    const seq = useMesh.getState().lastSeq + 10;

    // 1) 实时 collab_turn_updated 升级 running -> done -> handled，零 get_session
    const doneTurn: CollabTurn = {
      ...runningTurn,
      status: "done",
      end_seq: (runningTurn.start_seq ?? 0) + 10,
      handled_at: null,
    };
    const handledTurn: CollabTurn = { ...doneTurn, handled_at: 3000 };
    const staleRegress: CollabTurn = {
      ...runningTurn,
      status: "running",
      end_seq: null,
      handled_at: null,
    };
    expect(
      ingest([
        env(seq + 1, COLLAB_PARENT_ID, { type: "collab_turn_updated", turn: doneTurn }),
        env(seq + 2, COLLAB_PARENT_ID, { type: "collab_turn_updated", turn: handledTurn }),
        // 重复与乱序回退事件均不得回退终态或 handled_at
        env(seq + 3, COLLAB_PARENT_ID, { type: "collab_turn_updated", turn: handledTurn }),
        env(seq + 4, COLLAB_PARENT_ID, { type: "collab_turn_updated", turn: staleRegress }),
        // 归属不一致的事件直接丢弃
        env(seq + 5, "other-parent", {
          type: "collab_turn_updated",
          turn: { ...runningTurn, turn_id: "ct-4-3", round: 3, status: "running" },
        }),
      ]),
    ).toEqual([]);

    const turns =
      useMesh.getState().collabs[COLLAB_PARENT_ID]?.find((c) => c.child_id === "s-collab-4")
        ?.turns ?? [];
    expect(turns).toHaveLength(2);
    expect(turns[1]).toMatchObject({
      turn_id: runningTurn.turn_id,
      status: "done",
      end_seq: doneTurn.end_seq,
      handled_at: 3000,
    });
    expect(useMesh.getState().timelines[COLLAB_PARENT_ID]).toBe(timelineBefore);
    expect(useMesh.getState().drafts[COLLAB_PARENT_ID]?.text).toBe("正在编辑的草稿");
    expect(invokeSpy).not.toHaveBeenCalled();

    // 2) 通知抑制：附着子 turn_finished 不发通知，真人审批/提问与独立会话保留通知
    expect(ingest([env(seq + 6, "s-collab-4", turnDone(runningTurn.turn_id))])).toEqual([]);
    const human = ingest([
      env(
        seq + 7,
        "s-collab-4",
        testApprovalEvent("ap-1", "s-collab-4", {
          tool_name: "bash",
          summary: "ls",
          created_at: 1027,
        }),
      ),
      env(
        seq + 8,
        "s-collab-4",
        testQuestionEvent("q-1", "s-collab-4", {
          items: [
            {
              id: "qi-1",
              prompt: "请选择方案",
              options: [],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          created_at: 1028,
        }),
      ),
    ]);
    expect(human.map((a) => a.kind)).toEqual(["approval", "question"]);
    expect(ingest([env(seq + 9, "s-agy", turnDone("solo-t1"))]).map((a) => a.kind)).toEqual([
      "done",
    ]);

    // 3) 未知子会话的 collab_turn_updated 才标脏并有限补取一次快照，且不覆草稿
    act(() => {
      emit({
        kind: "envelope",
        hubId: MOCK_HUB_ID,
        envelope: env(seq + 10, COLLAB_PARENT_ID, {
          type: "collab_turn_updated",
          turn: unknownTurn,
        }),
      });
    });
    await waitFor(() => expect(useMesh.getState().collabs[COLLAB_PARENT_ID]).toHaveLength(5));
    expect(invokeSpy).toHaveBeenCalledTimes(1);
    expect(invokeSpy).toHaveBeenCalledWith(MOCK_HUB_ID, {
      type: "get_collab_snapshot",
      parent_id: COLLAB_PARENT_ID,
    });
    expect(useMesh.getState().drafts[COLLAB_PARENT_ID]?.text).toBe("正在编辑的草稿");
    expect(useMesh.getState().timelines[COLLAB_PARENT_ID]).toBe(timelineBefore);
  });

  it("活跃会话中全部子项完成且轮次均已处理时自动隐藏协作卡片，未处理则保持展示", async () => {
    await bootCollab();
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(screen.getByRole("region", { name: "协作会话" })).toBeTruthy();

    // 全部子项已终态（即便主会话仍在运行且有未处理项展示卡片）时，不显示「停止全部」。
    act(() => {
      useMesh.setState((s) => ({
        sessions: s.sessions.map((x) =>
          x.id === COLLAB_PARENT_ID ? { ...x, status: "running" } : x,
        ),
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: (s.collabs[COLLAB_PARENT_ID] ?? []).map((child) => ({
            ...child,
            status: "idle",
            turns: child.turns.map((turn) => ({ ...turn, status: "done" })),
          })),
        },
      }));
    });
    expect(screen.getByRole("region", { name: "协作会话" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "停止全部" })).toBeNull();

    // 全部子项变为终态且所有轮次均有 handled_at 后，折叠态卡片自动隐藏。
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
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();

    // 历史已归档且无分轮记录的子会话（如旧版迁移数据）在活跃主会话中同样自动隐藏，不得永久占位。
    act(() => {
      useMesh.setState((s) => ({
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: [
            {
              child_id: "legacy-archived-1",
              title: "历史已归档协作",
              provider: "codex",
              model: "gpt-5",
              status: "idle",
              archived: true,
              active_bg_tasks: 0,
              turns: [],
            },
          ],
        },
      }));
    });
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();

    // 空闲且已读子会话若仍挂着定时任务或后台命令（active_bg_tasks > 0），不得视作结束并保持可见。
    act(() => {
      useMesh.setState((s) => ({
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: [
            {
              child_id: "bg-watch-1",
              title: "定时巡检子代理",
              provider: "codex",
              model: "gpt-5",
              status: "idle",
              archived: false,
              active_bg_tasks: 1,
              turns: [
                {
                  parent_id: COLLAB_PARENT_ID,
                  child_id: "bg-watch-1",
                  turn_id: "t-done-1",
                  round: 1,
                  status: "done",
                  start_seq: 1,
                  end_seq: 2,
                  error: null,
                  handled_at: 1000,
                  created_at: 500,
                  finished_at: 900,
                },
              ],
            },
          ],
        },
      }));
    });
    const watchRegion = screen.getByRole("region", { name: "协作会话" });
    expect(watchRegion.textContent).toContain("后台任务 1");

    // 后台任务归零后恢复自动隐藏。
    act(() => {
      useMesh.setState((s) => ({
        collabs: {
          ...s.collabs,
          [COLLAB_PARENT_ID]: (s.collabs[COLLAB_PARENT_ID] ?? []).map((c) => ({
            ...c,
            active_bg_tasks: 0,
          })),
        },
      }));
    });
    expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();
  });
});
