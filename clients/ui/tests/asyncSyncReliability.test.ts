// 前端异步消息可靠性回归测试：同 Hub 重连保批次、重试复用幂等键、通知点击保活与 sessionLoad 去重。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { HubConnectionState, HubEntry } from "../src/bridge/interface";
import { makeSession } from "../src/bridge/mockData";
import type { Command, Event as MeshEvent, EventEnvelope, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession, send, startChat } from "../src/state/actions";
import { connectHub, startConnection } from "../src/state/connection";
import { fail } from "../src/state/errors";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { ensureLoaded } from "../src/state/sessionLoad";
import {
  clearSessionMergeState,
  createEmptyHubState,
  ingest,
  loadingBuffers,
  useMesh,
} from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import { openSettings, setDraft } from "../src/state/ui";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";

const HUB_A = testHub("hub-a", "Hub A");
const HUB_B = testHub("hub-b", "Hub B");

const sess = (id: string, title: string, patch?: Partial<Session>): Session =>
  makeSession({
    id,
    title,
    provider: "claude",
    model: "sonnet",
    created_at: 1_000,
    updated_at: 2_000,
    ...patch,
  });

const env = (seq: number, session_id: string, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeHarness(options: {
  hubs?: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  states?: Record<string, HubConnectionState>;
  onConnect?: (hubId: string) => Promise<void> | void;
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined;
}) {
  const hubs = options.hubs ?? [HUB_A];
  const sessionsByHub = options.sessionsByHub ?? { "hub-a": [sess("s1", "会话 1")] };
  const states = new Map<string, HubConnectionState>(
    hubs.map((h) => [h.hubId, options.states?.[h.hubId] ?? testConnectedState(h.hubId, h.name)]),
  );
  const invoked: Array<{ hubId: string; cmd: Command }> = [];
  const { bridge, emit } = createTestBridge({
    listHubs: async () => hubs,
    connect: async (hubId) => {
      await options.onConnect?.(hubId);
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    invoke: async (hubId, cmd) => {
      invoked.push({ hubId, cmd });
      const custom = options.onInvoke?.(hubId, cmd);
      if (custom !== undefined) return await custom;
      const hub = hubs.find((h) => h.hubId === hubId);
      return defaultHubReply(cmd, {
        name: hub?.name ?? "Hub",
        sessions: sessionsByHub[hubId] ?? [],
      });
    },
  });
  return { bridge, emit, invoked, states };
}

let stopConn: (() => void) | null = null;

beforeEach(() => {
  loadingBuffers.clear();
  clearSessionMergeState();
  resetNotificationTarget();
  usePrefs.setState({ lastHubId: null, lastByHub: {} });
  useMesh.setState({
    ...createEmptyHubState(),
    hubs: [],
    hubId: null,
    hubName: "Hub",
    connection: { state: "disconnected", reason: null },
    newChat: null,
    mode: "chat",
    settingsPage: null,
    narrowView: "list",
    drafts: {},
    hubDrafts: {},
    dialog: null,
    lightbox: null,
    toasts: [],
  });
});

afterEach(() => {
  stopConn?.();
  stopConn = null;
  loadingBuffers.clear();
  clearSessionMergeState();
  resetNotificationTarget();
});

describe("前端异步消息与重连追赶可靠性", () => {
  it("同 Hub 再次 connectHub 前先刷空 16ms 待合并批次，不丢尾部增量与回合结束；跨 Hub 切换仍直接丢弃", async () => {
    const s1 = sess("s1", "会话 1");
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [s1], "hub-b": [sess("sb1", "B 会话")] },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["s1"]));

    useMesh.setState({
      timelines: {
        s1: {
          ...EMPTY_TIMELINE,
          loaded: true,
          lastSeq: 1,
          entries: [
            {
              kind: "turn",
              key: "t1",
              turnId: "t1",
              hasStart: true,
              ts: 10_001,
              parts: [{ kind: "text", id: "p1", text: "前半句" }],
              state: "live",
              error: null,
              finishedAt: null,
              durationMs: 0,
              waitMs: 0,
              provider: "claude",
              model: "sonnet",
              usage: null,
              retry: null,
              compactFrom: null,
              genMs: 0,
              genEstTokens: 0,
              lastStreamAt: null,
              streamSamples: [],
            },
          ],
          open: 0,
        },
      },
    });

    // 推入 16ms 批处理窗口内的尾部增量与回合结束，尚未到点前立刻触发同 Hub 重连
    h.states.set("hub-a", testConnectedState("hub-a", "Hub A", { latestSeq: 3 }));
    h.emit({
      kind: "envelope",
      hubId: "hub-a",
      envelope: env(2, "s1", { type: "text_delta", text: "后半句" }),
    });
    h.emit({
      kind: "envelope",
      hubId: "hub-a",
      envelope: env(3, "s1", {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 10,
        wait_ms: 0,
        model: "sonnet",
        provider: "claude",
        usage: null,
      }),
    });
    await connectHub("hub-a");

    const tl = useMesh.getState().timelines.s1;
    expect(useMesh.getState().lastSeq).toBe(3);
    expect(tl?.lastSeq).toBe(3);
    expect(tl?.open).toBeNull();
    expect(tl?.entries[0]?.kind === "turn" ? tl.entries[0].state : "").toBe("done");
    expect(
      tl?.entries[0]?.kind === "turn" && tl.entries[0].parts[0]?.kind === "text"
        ? tl.entries[0].parts[0].text
        : "",
    ).toBe("前半句后半句");

    // 若随后服务端重建库导致 latestSeq 倒退，统一走 invalidateLiveState 清空过期时间线并递增加载代际
    const genBeforeRollback = useMesh.getState().sessionLoadGen;
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 1 }),
    });
    expect(useMesh.getState().timelines.s1).toBeUndefined();
    expect(useMesh.getState().lastSeq).toBe(1);
    expect(useMesh.getState().sessionLoadGen).toBeGreaterThan(genBeforeRollback);

    // 跨 Hub 切换前若有滞留在 Hub A 的批次，必须丢弃而不污染 Hub B
    h.emit({
      kind: "envelope",
      hubId: "hub-a",
      envelope: env(4, "s1", { type: "text_delta", text: "串台" }),
    });
    await connectHub("hub-b");
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().timelines.s1).toBeUndefined();
  });

  it("send 与 startChat 在超时/断线回填草稿后重试复用同一 idempotency_key，编辑或业务拒绝后换新键", async () => {
    const s1 = sess("s1", "会话 1");
    const created = sess("s-new", "新建会话");
    const sendKeys: string[] = [];
    let mode: "timeout" | "invalid" | "ok" = "timeout";

    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [s1], "hub-b": [] },
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "send_message") {
          if (cmd.idempotency_key) sendKeys.push(cmd.idempotency_key);
          if (mode === "timeout") return Promise.reject(fail("timeout", "网络超时"));
          if (mode === "invalid") return Promise.reject(fail("invalid_input", "内容不合法"));
          return { type: "message_accepted", queued: false, queue_id: null };
        }
        if (cmd.type === "create_session") return { type: "session", ...created };
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["s1"]));

    // 1. 首次发送超时 -> 回填草稿保留幂等键，哪怕先切去 Hub B 再切回 Hub A 仍复用同一把键
    setDraft("s1", { text: "弱网消息", images: [] });
    const d1 = useMesh.getState().drafts.s1!;
    expect(await send("s1", d1.text, d1.images, false, d1)).toBe(false);
    await connectHub("hub-b");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const dRetry = useMesh.getState().drafts.s1!;
    expect(dRetry).toEqual({ text: "弱网消息", images: [] });
    mode = "ok";
    expect(await send("s1", dRetry.text, dRetry.images, true, dRetry)).toBe(true);
    expect(sendKeys).toHaveLength(2);
    expect(sendKeys[1]).toBe(sendKeys[0]);

    // 2. 超时回填后若用户改动正文，必须换新幂等键
    mode = "timeout";
    setDraft("s1", { text: "原句", images: [] });
    const d2 = useMesh.getState().drafts.s1!;
    expect(await send("s1", d2.text, d2.images, false, d2)).toBe(false);
    setDraft("s1", { text: "原句补充", images: [] });
    const dEdited = useMesh.getState().drafts.s1!;
    mode = "ok";
    expect(await send("s1", dEdited.text, dEdited.images, false, dEdited)).toBe(true);
    expect(sendKeys[3]).not.toBe(sendKeys[2]);

    // 3. 明确业务拒绝（invalid_input）回填草稿不保留旧幂等键
    mode = "invalid";
    setDraft("s1", { text: "被拒绝消息", images: [] });
    const d3 = useMesh.getState().drafts.s1!;
    expect(await send("s1", d3.text, d3.images, false, d3)).toBe(false);
    const dAfterReject = useMesh.getState().drafts.s1!;
    mode = "ok";
    expect(await send("s1", dAfterReject.text, dAfterReject.images, false, dAfterReject)).toBe(
      true,
    );
    expect(sendKeys[5]).not.toBe(sendKeys[4]);

    // 4. startChat 建会话成功但首条消息超时 -> 回填到新会话草稿重发复用首条消息的幂等键
    mode = "timeout";
    openNewChat({ noDir: true });
    const newKey = useMesh.getState().newChat!.key;
    const firstDraft = { text: "新建首句", images: [] };
    setDraft(newKey, firstDraft);
    expect(
      await startChat(
        newKey,
        {
          provider: "claude",
          model: "sonnet",
          effort: null,
          fast: false,
          thinking: false,
          dir: null,
          permission: "ask",
        },
        useMesh.getState().drafts[newKey]!,
      ),
    ).toBe(false);
    const createdDraft = useMesh.getState().drafts["s-new"]!;
    expect(createdDraft).toEqual(firstDraft);
    mode = "ok";
    expect(await send("s-new", createdDraft.text, createdDraft.images, false, createdDraft)).toBe(
      true,
    );
    expect(sendKeys[7]).toBe(sendKeys[6]);
  });

  it("通知点击在列表/建连瞬时失败与会话晚到场景保留 pending，到位后自动跳转，用户主动切走则取消", async () => {
    const sA = sess("sa", "A 会话");
    const sB1 = sess("sb1", "B 会话 1");
    const sBNew = sess("sb-new", "B 新会话", { updated_at: 3_000 });
    let failConnectBOnce = true;
    let failListBOnce = true;

    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [sA], "hub-b": [sB1] },
      onConnect: async (hubId) => {
        if (hubId === "hub-b" && failConnectBOnce) {
          failConnectBOnce = false;
          throw fail("transport", "网络切换中");
        }
      },
      onInvoke: (hubId, cmd) => {
        if (hubId === "hub-b" && cmd.type === "list_sessions" && failListBOnce) {
          failListBOnce = false;
          return Promise.reject(fail("timeout", "列表超时"));
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["sa"]));

    // 1. 点击 Hub B 上尚未出现在列表中的会话：首次 connect 瞬时失败 + 首次 list_sessions 超时均保留 pending
    h.emit({
      kind: "notification_clicked",
      target: { hubId: "hub-b", sessionId: "sb-new", kind: "done", turnId: "t-late" },
    });
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    // 模拟底层 connector 自动恢复连接，第一次 list_sessions 超时
    h.emit({
      kind: "state_changed",
      hubId: "hub-b",
      connection: testConnectedState("hub-b", "Hub B", { latestSeq: 2 }),
    });
    await waitFor(() =>
      expect(h.invoked.some((x) => x.hubId === "hub-b" && x.cmd.type === "list_sessions")).toBe(
        true,
      ),
    );
    // 重连再次拉列表成功，但此时 sb-new 还没在列表里 -> 先退化至列表页且继续保留 pending
    h.emit({
      kind: "state_changed",
      hubId: "hub-b",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-b",
      connection: testConnectedState("hub-b", "Hub B", { latestSeq: 3 }),
    });
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["sb1"]));
    expect(useMesh.getState().narrowView).toBe("list");
    expect(useMesh.getState().activeId).not.toBe("sb-new");

    // 随后实时 session_updated 把 sb-new 送达 -> 自动落位并设置 notificationTarget
    h.emit({
      kind: "envelope",
      hubId: "hub-b",
      envelope: env(4, "sb-new", { type: "session_updated", session: sBNew }),
    });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sb-new"));
    expect(useMesh.getState().notificationTarget?.turnId).toBe("t-late");

    // 2. 若等待晚到会话期间用户主动进入设置页或点别的会话，后续到达不再抢焦点
    h.emit({
      kind: "notification_clicked",
      target: { hubId: "hub-b", sessionId: "sb-ghost", kind: "approval", requestId: "ap-g" },
    });
    openSettings("general");
    h.emit({
      kind: "envelope",
      hubId: "hub-b",
      envelope: env(5, "sb-ghost", {
        type: "session_updated",
        session: sess("sb-ghost", "幽灵会话", { updated_at: 4_000 }),
      }),
    });
    await waitFor(() =>
      expect(useMesh.getState().sessions.some((x) => x.id === "sb-ghost")).toBe(true),
    );
    expect(useMesh.getState().mode).toBe("settings");
    expect(useMesh.getState().activeId).toBe("sb-new");

    // 切会话同样取消 pending
    selectSession("sb1");
    expect(useMesh.getState().notificationTarget).toBeNull();
  });

  it("ensureLoaded 加载期收到更新的 queue_updated 时保留 ingest 最新状态，不以旧 detail 覆写", async () => {
    const s1 = sess("s1", "会话 1");
    const detailReq = deferred<Reply>();
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1] },
      onInvoke: (_hubId, cmd) => (cmd.type === "get_session" ? detailReq.promise : undefined),
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["s1"]));

    const pLoad = ensureLoaded("s1");
    ingest([
      env(20, "s1", {
        type: "queue_updated",
        queue: [{ id: "q-live", text: "实时排队", images: [], queued_at: 20 }],
      }),
    ]);
    detailReq.resolve({
      type: "session_detail",
      session: s1,
      events: [env(10, "s1", { type: "user_message", text: "历史", images: [] })],
      has_more: false,
      queue: [],
      pending_approvals: [],
      pending_questions: [],
    });
    await pLoad;
    expect(useMesh.getState().queues.s1?.map((q) => q.id)).toEqual(["q-live"]);
  });

  it("同 Hub 带 since_seq 闪断重连跳过已完成的全量会话/厂商/设置拉取，序号回退与漏帧仍触发全量恢复", async () => {
    const s1 = sess("s1", "会话 1");
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1] },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["s1"]));
    await waitFor(() =>
      expect(h.invoked.some((x) => x.cmd.type === "list_external_mcps")).toBe(true),
    );

    const countCmd = (type: string) => h.invoked.filter((x) => x.cmd.type === type).length;
    expect(countCmd("list_sessions")).toBe(1);
    expect(countCmd("list_providers")).toBe(1);
    expect(countCmd("get_hub_settings")).toBe(1);

    // 1. 同 Hub 闪断重连（latestSeq 递增，since_seq 自动补齐）：跳过大体积控制面，只轻刷被清空的 links/mcps
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 12 }),
    });
    await waitFor(() => expect(countCmd("list_links")).toBe(2));
    expect(countCmd("list_sessions")).toBe(1);
    expect(countCmd("list_providers")).toBe(1);
    expect(countCmd("get_hub_settings")).toBe(1);

    // 2. stream_lagged 必须清空基线并全量重拉 sessions
    h.emit({ kind: "stream_lagged" });
    await waitFor(() => expect(countCmd("list_sessions")).toBe(2));

    // 3. 服务端序号回退（Hub 重建库）同样必须全量重拉 sessions
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 1 }),
    });
    await waitFor(() => expect(countCmd("list_sessions")).toBe(3));
  });
});
