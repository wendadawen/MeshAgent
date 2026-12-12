// 显式协作模拟场景（?scenario=collaboration）契约回归测试。

import { afterEach, describe, expect, it } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { COLLAB_PARENT_ID, type MockScenario } from "../src/bridge/mockCollab";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { Command, EventEnvelope } from "../src/protocol";

async function boot(scenario?: MockScenario) {
  const bridge = createMockBridge(scenario ? { scenario } : undefined);
  await bridge.pairHub("ma1-mock-first");
  await bridge.connect(MOCK_HUB_ID);
  const events: EventEnvelope[] = [];
  bridge.subscribe((ev) => ev.kind === "envelope" && events.push(ev.envelope));
  const call = (cmd: Command) => bridge.invoke(MOCK_HUB_ID, cmd);
  const fail = (cmd: Command, code: string) => expect(call(cmd)).rejects.toMatchObject({ code });
  const detail = async (id: string, before_seq: number | null = null) => {
    const r = await call({ type: "get_session", session_id: id, before_seq, limit: null });
    if (r.type !== "session_detail") throw new Error("expected session_detail");
    return r;
  };
  const turnEvs = async (
    cid: string,
    tid: string,
    extra?: { after_seq?: number; limit?: number },
  ) => {
    const r = await call({
      type: "get_collab_turn_events",
      parent_id: COLLAB_PARENT_ID,
      child_id: cid,
      turn_id: tid,
      ...extra,
    });
    if (r.type !== "collab_turn_events") throw new Error("expected collab_turn_events");
    return r;
  };
  const list = async () => {
    const r = await call({ type: "list_sessions" });
    if (r.type !== "sessions") throw new Error("expected sessions");
    return r.sessions;
  };
  return { call, fail, detail, turnEvs, list, events };
}

afterEach(() => window.history.replaceState({}, "", "/"));

describe("mockCollab 显式协作模拟场景", () => {
  it("默认 mock 纯净，?scenario=collaboration 生成 4 项 8 轮且回看/已读守约", async () => {
    const def = await boot();
    expect((await def.list()).every((s) => s.id !== COLLAB_PARENT_ID && !s.parent_id)).toBe(true);
    expect((await def.detail("s-cursor")).collab).toEqual([]);

    window.history.replaceState({}, "", "/?scenario=collaboration");
    const { call, fail, detail, turnEvs, events } = await boot();
    const d = await detail(COLLAB_PARENT_ID);
    const turns = d.collab?.flatMap((x) => x.turns) ?? [];
    expect([d.collab?.length, turns.length, d.session.unread]).toEqual([4, 8, true]);
    expect(turns.every((t) => t.summary === null && t.error === null)).toBe(true);
    expect(new Set(turns.map((t) => t.status))).toEqual(new Set(["done", "error", "running"]));
    expect(d.events.filter((e) => e.event.type === "user_message")).toHaveLength(1);
    expect((await detail(COLLAB_PARENT_ID, 999)).collab).toEqual([]);
    expect((await detail("s-collab-1")).collab).toEqual([]);

    const t1 = d.collab?.find((c) => c.child_id === "s-collab-1")?.turns[0];
    const p1 = await turnEvs("s-collab-1", "ct-1-1", { after_seq: 0, limit: 2 });
    const p2 = await turnEvs("s-collab-1", "ct-1-1", {
      after_seq: p1.events[p1.events.length - 1]?.seq,
      limit: 2,
    });
    expect([
      p1.has_more,
      p2.has_more,
      p1.events[0]?.seq,
      p2.events[p2.events.length - 1]?.seq,
    ]).toEqual([true, false, t1?.start_seq, t1?.end_seq]);
    expect((await turnEvs("s-collab-1", "ct-1-1", { after_seq: t1?.end_seq ?? 0 })).events).toEqual(
      [],
    );

    const errFin = (await turnEvs("s-collab-3", "ct-3-2")).events.find(
      (e) => e.event.type === "turn_finished",
    );
    expect(errFin?.event.type === "turn_finished" && errFin.event.error?.code).toBe("turn_failed");
    const runEvs = (await turnEvs("s-collab-4", "ct-4-2")).events;
    expect(runEvs.length > 0 && runEvs.every((e) => e.event.type !== "turn_finished")).toBe(true);

    // 展开回看与 mark_session_read 互不消费 handled_at，mark_session_read 幂等清 unread
    await turnEvs("s-collab-2", "ct-2-2");
    expect((await detail(COLLAB_PARENT_ID)).session.unread).toBe(true);
    events.length = 0;
    const read = await call({ type: "mark_session_read", session_id: COLLAB_PARENT_ID });
    expect(read.type === "session" && !read.unread).toBe(true);
    await call({ type: "mark_session_read", session_id: COLLAB_PARENT_ID });
    expect(events.filter((e) => e.event.type === "session_updated")).toHaveLength(1);
    expect(
      (await detail(COLLAB_PARENT_ID)).collab?.find((c) => c.child_id === "s-collab-2")?.turns[1]
        ?.handled_at,
    ).toBeNull();

    const errs: Array<[Command, string]> = [
      [
        {
          type: "get_collab_turn_events",
          parent_id: "s-collab-1",
          child_id: "s-collab-1",
          turn_id: "ct-1-1",
        },
        "invalid_input",
      ],
      [
        {
          type: "get_collab_turn_events",
          parent_id: "s-cursor",
          child_id: "s-collab-1",
          turn_id: "ct-1-1",
        },
        "not_found",
      ],
      [{ type: "mark_session_read", session_id: "missing" }, "not_found"],
    ];
    for (const [cmd, code] of errs) await fail(cmd, code);
  });

  it("单独继续冻结快照与截止点，停止全部与归档恢复遵守边界", async () => {
    const { call, fail, detail, turnEvs, list, events } = await boot("collaboration");
    const det = await call({ type: "detach_session", session_id: "s-collab-4" });
    expect(det.type === "session" && !det.parent_id && det.status === "running").toBe(true);
    const upd = events.find(
      (e) =>
        e.session_id === COLLAB_PARENT_ID &&
        e.event.type === "collab_turn_updated" &&
        e.event.turn.turn_id === "ct-4-2",
    );
    const cutoff = upd?.event.type === "collab_turn_updated" ? upd.event.turn.end_seq : null;
    expect(cutoff).not.toBeNull();

    await fail({ type: "detach_session", session_id: "s-collab-4" }, "invalid_input");
    await fail({ type: "detach_session", session_id: COLLAB_PARENT_ID }, "invalid_input");
    await fail({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID }, "session_idle");

    await call({ type: "interrupt_session", session_id: "s-collab-4" });
    await call({ type: "rename_session", session_id: "s-collab-4", title: "独立新标题" });
    await call({
      type: "send_message",
      session_id: "s-collab-4",
      text: "脱离后私密消息",
      images: [],
      steer: false,
    });

    const oldEvs = (await turnEvs("s-collab-4", "ct-4-2")).events;
    expect(oldEvs.every((e) => e.seq <= (cutoff ?? 0))).toBe(true);
    expect(JSON.stringify(oldEvs)).not.toContain("脱离后私密消息");
    expect(
      (await detail(COLLAB_PARENT_ID)).collab?.find((c) => c.child_id === "s-collab-4"),
    ).toMatchObject({ detached: true, title: "归档压测", status: "idle" });

    await fail(
      { type: "archive_session", session_id: "s-collab-1", archived: true },
      "invalid_input",
    );
    await call({ type: "archive_session", session_id: COLLAB_PARENT_ID, archived: true });
    await fail({ type: "detach_session", session_id: "s-collab-1" }, "session_archived");
    const s1 = await list();
    expect([
      s1.find((s) => s.id === "s-collab-1")?.archived,
      s1.find((s) => s.id === "s-collab-4")?.archived,
    ]).toEqual([true, false]);
    await call({ type: "archive_session", session_id: COLLAB_PARENT_ID, archived: false });
    expect((await list()).find((s) => s.id === "s-collab-1")?.archived).toBe(false);
  });

  it("普通停止仅停自身，停止全部打断运行中附属子项", async () => {
    const { call, fail, list, events } = await boot("collaboration");
    await fail({ type: "interrupt_session", session_id: COLLAB_PARENT_ID }, "session_idle");
    expect(await call({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID })).toEqual({
      type: "ok",
    });
    expect(
      events.some(
        (e) =>
          e.session_id === COLLAB_PARENT_ID &&
          e.event.type === "collab_turn_updated" &&
          e.event.turn.turn_id === "ct-4-2" &&
          e.event.turn.status === "interrupted",
      ),
    ).toBe(true);
    expect((await list()).find((s) => s.id === "s-collab-4")?.status).toBe("idle");
    await fail({ type: "interrupt_session_all", session_id: COLLAB_PARENT_ID }, "session_idle");
    await fail({ type: "interrupt_session_all", session_id: "s-old" }, "session_archived");
  });
});
