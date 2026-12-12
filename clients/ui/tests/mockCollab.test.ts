// 显式协作模拟场景（?scenario=collaboration）的 4 项 8 轮、分页回看、单独继续、停止全部与已读契约测试。

import { afterEach, describe, expect, it } from "vitest";
import type { BridgeEvent } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { COLLAB_PARENT_ID, type MockScenario } from "../src/bridge/mockCollab";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { Command, EventEnvelope, Reply } from "../src/protocol";

async function bootBridge(scenario?: MockScenario) {
  const bridge = createMockBridge(scenario ? { scenario } : undefined);
  await bridge.pairHub("ma1-mock-first");
  await bridge.connect(MOCK_HUB_ID);
  const events: EventEnvelope[] = [];
  bridge.subscribe((ev: BridgeEvent) => {
    if (ev.kind === "envelope") events.push(ev.envelope);
  });
  const call = (command: Command): Promise<Reply> => bridge.invoke(MOCK_HUB_ID, command);
  return { bridge, call, events };
}

async function expectErrorCode(promise: Promise<unknown>, code: string) {
  await expect(promise).rejects.toMatchObject({ code });
}

afterEach(() => {
  window.history.replaceState({}, "", "/");
});

describe("mockCollab 显式协作模拟场景", () => {
  it("默认 mock 保持纯净，仅显式 ?scenario=collaboration 生成 4 项 8 轮", async () => {
    const def = await bootBridge();
    const defList = await def.call({ type: "list_sessions" });
    expect(defList.type).toBe("sessions");
    if (defList.type === "sessions") {
      expect(defList.sessions.map((s) => s.id)).not.toContain(COLLAB_PARENT_ID);
      expect(defList.sessions.every((s) => s.parent_id === null)).toBe(true);
    }
    const defDetail = await def.call({
      type: "get_session",
      session_id: "s-cursor",
      before_seq: null,
      limit: null,
    });
    expect(defDetail.type).toBe("session_detail");
    if (defDetail.type === "session_detail") {
      expect(defDetail.collab).toEqual([]);
    }

    window.history.replaceState({}, "", "/?scenario=collaboration");
    const urlCollab = await bootBridge();
    const detail = await urlCollab.call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: null,
      limit: null,
    });
    expect(detail.type).toBe("session_detail");
    if (detail.type !== "session_detail") return;
    expect(detail.collab).toHaveLength(4);
    const allTurns = detail.collab?.flatMap((c) => c.turns) ?? [];
    expect(allTurns).toHaveLength(8);
    expect(allTurns.every((t) => t.summary === null && t.error === null)).toBe(true);
    expect(allTurns.map((t) => t.status)).toContain("done");
    expect(allTurns.map((t) => t.status)).toContain("error");
    expect(allTurns.map((t) => t.status)).toContain("running");
    // 主会话聊天正文不注入 8 条协作系统通知
    const userMsgs = detail.events.filter((e) => e.event.type === "user_message");
    expect(userMsgs).toHaveLength(1);
    // 翻旧页与查子会话不返回 collab
    const older = await urlCollab.call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: 999,
      limit: 50,
    });
    if (older.type === "session_detail") expect(older.collab).toEqual([]);
    const childDetail = await urlCollab.call({
      type: "get_session",
      session_id: "s-collab-1",
      before_seq: null,
      limit: null,
    });
    if (childDetail.type === "session_detail") expect(childDetail.collab).toEqual([]);
  });

  it("按轮只读分页回看严格守界，且 get_session / 回看 / 已读互不越界消费", async () => {
    const { call, events } = await bootBridge("collaboration");
    const before = await call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: null,
      limit: null,
    });
    if (before.type !== "session_detail") throw new Error("expected session_detail");
    expect(before.session.unread).toBe(true);
    const child2Turn2 = before.collab?.find((c) => c.child_id === "s-collab-2")?.turns[1];
    expect(child2Turn2?.handled_at).toBeNull();

    // 分页遍历已完成轮次 ct-1-1（每页 2 条）
    const c1t1 = before.collab?.find((c) => c.child_id === "s-collab-1")?.turns[0];
    expect(c1t1?.start_seq).not.toBeNull();
    expect(c1t1?.end_seq).not.toBeNull();
    const collected: EventEnvelope[] = [];
    let cursor: number | null = 0; // 故意传入小于 start_seq 的游标，验证不越界读取前序事件
    for (let guard = 0; guard < 10; guard += 1) {
      const page = await call({
        type: "get_collab_turn_events",
        parent_id: COLLAB_PARENT_ID,
        child_id: "s-collab-1",
        turn_id: "ct-1-1",
        after_seq: cursor,
        limit: 2,
      });
      if (page.type !== "collab_turn_events") throw new Error("expected collab_turn_events");
      collected.push(...page.events);
      if (!page.has_more) break;
      cursor = page.events[page.events.length - 1]?.seq ?? cursor;
    }
    expect(collected.length).toBeGreaterThanOrEqual(5);
    expect(collected[0]?.seq).toBe(c1t1?.start_seq);
    expect(collected[collected.length - 1]?.seq).toBe(c1t1?.end_seq);

    // 越过 end_seq 返回空页
    const tail = await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: "s-collab-1",
      turn_id: "ct-1-1",
      after_seq: c1t1?.end_seq ?? 0,
      limit: 10,
    });
    expect(tail).toEqual({ type: "collab_turn_events", events: [], has_more: false });

    // 失败轮次仅在按轮回看中暴露 turn_finished 错误详情，运行中轮次可回看进行中事件
    const errPage = await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: "s-collab-3",
      turn_id: "ct-3-2",
    });
    expect(errPage.type).toBe("collab_turn_events");
    if (errPage.type === "collab_turn_events") {
      const fin = errPage.events.find((e) => e.event.type === "turn_finished");
      expect(fin?.event.type === "turn_finished" && fin.event.error?.code).toBe("turn_failed");
    }
    const runPage = await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: "s-collab-4",
      turn_id: "ct-4-2",
    });
    if (runPage.type === "collab_turn_events") {
      expect(runPage.events.length).toBeGreaterThan(0);
      expect(runPage.events.some((e) => e.event.type === "turn_finished")).toBe(false);
    }

    // 回看未处理轮次 ct-2-2 绝不消费 handled_at，也不清除主会话 unread
    await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: "s-collab-2",
      turn_id: "ct-2-2",
    });
    const afterRead = await call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: null,
      limit: null,
    });
    if (afterRead.type !== "session_detail") throw new Error("expected session_detail");
    expect(afterRead.session.unread).toBe(true);
    expect(
      afterRead.collab?.find((c) => c.child_id === "s-collab-2")?.turns[1]?.handled_at,
    ).toBeNull();

    // mark_session_read 仅清 unread（幂等），不触碰 handled_at
    events.length = 0;
    const readReply = await call({ type: "mark_session_read", session_id: COLLAB_PARENT_ID });
    expect(readReply.type).toBe("session");
    if (readReply.type === "session") expect(readReply.unread).toBe(false);
    expect(events.filter((e) => e.event.type === "session_updated")).toHaveLength(1);
    await call({ type: "mark_session_read", session_id: COLLAB_PARENT_ID });
    expect(events.filter((e) => e.event.type === "session_updated")).toHaveLength(1);
    const afterMark = await call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: null,
      limit: null,
    });
    if (afterMark.type === "session_detail") {
      expect(
        afterMark.collab?.find((c) => c.child_id === "s-collab-2")?.turns[1]?.handled_at,
      ).toBeNull();
    }

    // 越权/非法查询遵守错误码契约
    await expectErrorCode(
      call({
        type: "get_collab_turn_events",
        parent_id: "s-collab-1",
        child_id: "s-collab-1",
        turn_id: "ct-1-1",
      }),
      "invalid_input",
    );
    await expectErrorCode(
      call({
        type: "get_collab_turn_events",
        parent_id: "s-cursor",
        child_id: "s-collab-1",
        turn_id: "ct-1-1",
      }),
      "not_found",
    );
    await expectErrorCode(
      call({
        type: "get_collab_turn_events",
        parent_id: "missing",
        child_id: "s-collab-1",
        turn_id: "ct-1-1",
      }),
      "not_found",
    );
    await expectErrorCode(call({ type: "mark_session_read", session_id: "missing" }), "not_found");
  });

  it("单独继续后旧父冻结快照与截止点，不泄露后续新内容且不受停止全部/归档影响", async () => {
    const { call, events } = await bootBridge("collaboration");
    const detached = await call({ type: "detach_session", session_id: "s-collab-4" });
    expect(detached.type).toBe("session");
    if (detached.type !== "session") return;
    expect(detached.parent_id).toBeNull();
    expect(detached.status).toBe("running");

    // 重复 detach 或对顶层会话 detach 报 invalid_input
    await expectErrorCode(
      call({ type: "detach_session", session_id: "s-collab-4" }),
      "invalid_input",
    );
    await expectErrorCode(
      call({ type: "detach_session", session_id: COLLAB_PARENT_ID }),
      "invalid_input",
    );
    await expectErrorCode(call({ type: "detach_session", session_id: "missing" }), "not_found");

    // 脱离时向父会话推送 collab_turn_updated（ct-4-2 定格为 interrupted 且固定 end_seq）
    const updatedTurn = events.find(
      (e) =>
        e.session_id === COLLAB_PARENT_ID &&
        e.event.type === "collab_turn_updated" &&
        e.event.turn.turn_id === "ct-4-2",
    );
    expect(updatedTurn).toBeDefined();
    const cutoff =
      updatedTurn?.event.type === "collab_turn_updated" ? updatedTurn.event.turn.end_seq : null;
    expect(cutoff).not.toBeNull();

    // 脱离后原主会话停止全部不会误停已独立会话，且无附属工作时返回 session_idle
    await expectErrorCode(
      call({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID }),
      "session_idle",
    );
    // 独立会话可单独停止、改名、发新消息
    await call({ type: "interrupt_session", session_id: "s-collab-4" });
    await call({ type: "rename_session", session_id: "s-collab-4", title: "独立排查新标题" });
    await call({
      type: "send_message",
      session_id: "s-collab-4",
      text: "脱离后的私密消息",
      images: [],
      steer: false,
    });

    // 旧父按轮回看绝不泄露脱离后新事件，协作快照仍保留脱离前标题与状态
    const oldTurnEvents = await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: "s-collab-4",
      turn_id: "ct-4-2",
    });
    expect(oldTurnEvents.type).toBe("collab_turn_events");
    if (oldTurnEvents.type === "collab_turn_events") {
      expect(oldTurnEvents.events.every((e) => e.seq <= (cutoff ?? 0))).toBe(true);
      expect(JSON.stringify(oldTurnEvents.events)).not.toContain("脱离后的私密消息");
    }
    const parentDetail = await call({
      type: "get_session",
      session_id: COLLAB_PARENT_ID,
      before_seq: null,
      limit: null,
    });
    if (parentDetail.type === "session_detail") {
      const c4 = parentDetail.collab?.find((c) => c.child_id === "s-collab-4");
      expect(c4?.detached).toBe(true);
      expect(c4?.title).toBe("归档与断连恢复压测");
      expect(c4?.status).toBe("idle");
    }

    // 归档/恢复原主会话级联附属子项，但不影响已脱离会话；附属子项不可单独归档
    await expectErrorCode(
      call({ type: "archive_session", session_id: "s-collab-1", archived: true }),
      "invalid_input",
    );
    await call({ type: "archive_session", session_id: COLLAB_PARENT_ID, archived: true });
    await expectErrorCode(
      call({ type: "detach_session", session_id: "s-collab-1" }),
      "session_archived",
    );
    const afterArch = await call({ type: "list_sessions" });
    if (afterArch.type === "sessions") {
      expect(afterArch.sessions.find((s) => s.id === "s-collab-1")?.archived).toBe(true);
      expect(afterArch.sessions.find((s) => s.id === "s-collab-4")?.archived).toBe(false);
    }
    await call({ type: "archive_session", session_id: COLLAB_PARENT_ID, archived: false });
    const afterRestore = await call({ type: "list_sessions" });
    if (afterRestore.type === "sessions") {
      expect(afterRestore.sessions.find((s) => s.id === "s-collab-1")?.archived).toBe(false);
    }
  });

  it("普通停止仅停自身，停止全部打断父空闲下的运行中附属子项", async () => {
    const { call, events } = await bootBridge("collaboration");
    // 父空闲而子 4 运行中：普通停止报 session_idle 且不伤子 4
    await expectErrorCode(
      call({ type: "interrupt_session", session_id: COLLAB_PARENT_ID }),
      "session_idle",
    );
    // 停止全部成功打断子 4 并广播 collab_turn_updated
    const res = await call({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID });
    expect(res).toEqual({ type: "ok" });
    expect(
      events.some(
        (e) =>
          e.session_id === COLLAB_PARENT_ID &&
          e.event.type === "collab_turn_updated" &&
          e.event.turn.turn_id === "ct-4-2" &&
          e.event.turn.status === "interrupted",
      ),
    ).toBe(true);
    const list = await call({ type: "list_sessions" });
    if (list.type === "sessions") {
      expect(list.sessions.find((s) => s.id === "s-collab-4")?.status).toBe("idle");
    }
    // 再次停止全部返回 session_idle；已归档会话返回 session_archived
    await expectErrorCode(
      call({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID }),
      "session_idle",
    );
    await expectErrorCode(
      call({ type: "interrupt_session_all", session_id: "s-old" }),
      "session_archived",
    );
  });
});
