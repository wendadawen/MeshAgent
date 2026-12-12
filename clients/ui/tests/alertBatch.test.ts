// 通知批次收敛、重连补齐静默与 connectHub 晚回包防串台回归测试。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, seedEvents } from "../src/bridge/mockData";
import type {
  ApprovalRequest,
  Event as MeshEvent,
  EventEnvelope,
  Reply,
  Session,
} from "../src/protocol";
import { createAlertBatcher } from "../src/state/alertBatch";
import { connectHub, startConnection } from "../src/state/connection";
import { ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Alert } from "../src/state/types";

const SAMPLE_APPROVAL: ApprovalRequest = (() => {
  const found = seedEvents().find(
    (
      entry,
    ): entry is { sessionId: string; event: Extract<MeshEvent, { type: "approval_requested" }> } =>
      entry.event.type === "approval_requested",
  );
  if (!found) throw new Error("mockData 缺少示例审批事件");
  return found.event.request;
})();

const BASE_TS = 1_700_000_000_000;
const SESSION_BASE = { provider: "cursor", model: "grok-4.7" } as const;
const testSession = (id: string, title: string, at: number, extra?: Partial<Session>) =>
  makeSession({ id, title, ...SESSION_BASE, created_at: at - 1_000, updated_at: at, ...extra });

const env = (seq: number, session_id: string, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

const approvalReq = (id: string, session_id: string): MeshEvent => ({
  type: "approval_requested",
  request: { ...SAMPLE_APPROVAL, id, session_id },
});

const approvalRes = (approval_id: string): MeshEvent => ({
  type: "approval_resolved",
  approval_id,
  decision: "allow",
  resolved_by: "human",
});

const questionReq = (
  id: string,
  session_id: string,
  deferred = false,
  awaiting_parent = false,
): MeshEvent => ({
  type: "question_requested",
  request: {
    id,
    session_id,
    prompt: "继续？",
    options: [],
    items: [],
    deferred,
    awaiting_parent,
    created_at: 1,
  },
});

const questionRes = (question_id: string): MeshEvent => ({
  type: "question_resolved",
  question_id,
  answer: "ok",
  resolved_by: "human",
});

const turnFin = (turn_id: string, ok = true, interrupted = false): MeshEvent => ({
  type: "turn_finished",
  turn_id,
  ok,
  interrupted,
  error: ok ? null : { code: "turn_failed", detail: "超时" },
  duration_ms: 50,
  wait_ms: 0,
  model: null,
  provider: null,
  usage: null,
});

const mkAlert = (hubId: string, sessionId: string, kind: Alert["kind"], id: string): Alert => ({
  title: sessionId,
  kind,
  error: kind === "failed" ? { code: "turn_failed", detail: "超时" } : null,
  away: true,
  target:
    kind === "done" || kind === "failed"
      ? { hubId, sessionId, kind, turnId: id }
      : { hubId, sessionId, kind, requestId: id },
});

const connected = (hubId: string, name: string, latestSeq: number): HubConnectionState => ({
  state: "connected",
  server: {
    node_id: `node-${hubId}`,
    name,
    version: "0.5.31",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "",
  },
  latestSeq,
  latencyMs: 3,
  via: "lan",
});

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function createBridgeHarness(hubs: HubEntry[], sessionsByHub: Record<string, Session[]>) {
  const base = createMockBridge();
  const listeners = new Set<(event: BridgeEvent) => void>();
  const states = new Map<string, HubConnectionState>(
    hubs.map((h) => [h.hubId, connected(h.hubId, h.name, 10)]),
  );
  const notify = vi.fn().mockResolvedValue(undefined);
  const invoked: Array<{ hubId: string; type: string }> = [];
  const getHubStateOverride = new Map<string, () => Promise<HubConnectionState>>();

  const bridge: ClientBridge = {
    ...base,
    capabilities: {
      ...base.capabilities,
      platform: "macos",
      canStartLocalHub: false,
      canNativeNotify: true,
    },
    listHubs: () => Promise.resolve(hubs),
    connect: (hubId) => Promise.resolve(void hubId),
    disconnect: () => Promise.resolve(),
    getHubState: (hubId) =>
      getHubStateOverride.get(hubId)?.() ??
      Promise.resolve(states.get(hubId) ?? { state: "disconnected", reason: null }),
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    invoke: async (hubId, command): Promise<Reply> => {
      invoked.push({ hubId, type: command.type });
      if (command.type === "list_sessions")
        return { type: "sessions", sessions: sessionsByHub[hubId] ?? [] };
      if (command.type === "list_providers") return { type: "providers", providers: [] };
      if (command.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
      if (command.type === "get_hub_settings") {
        const entry = hubs.find((h) => h.hubId === hubId);
        return {
          type: "hub_settings",
          name: entry?.name ?? "Hub",
          idle_minutes: 0,
          enabled_models: {},
          delegated_models: {},
          auto_compact: {},
          model_prefs: { last_provider: null, by_provider: {} },
          relay_url: null,
        };
      }
      if (command.type === "current_link") {
        return {
          type: "link",
          id: "l1",
          name: "Mac",
          level: "admin",
          created_at: 1,
          last_seen_at: 1,
          online: true,
        };
      }
      if (command.type === "list_links") return { type: "links", links: [] };
      if (command.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
      return { type: "ok" };
    },
    notify,
  };

  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
  return { bridge, emit, notify, invoked, states, getHubStateOverride };
}

describe("alertBatch 纯状态机收敛与隔离", () => {
  it("同批已解决、同批重复和跨批重复均不打扰，未解决事项保留真实定位 ID", () => {
    const batcher = createAlertBatcher();
    const batch = [
      env(1, "s1", approvalReq("ap-1", "s1")),
      env(2, "s1", approvalRes("ap-1")),
      env(3, "s1", questionReq("q-1", "s1")),
      env(4, "s1", questionRes("q-1")),
      env(5, "s2", approvalReq("ap-2", "s2")),
      env(6, "s2", approvalReq("ap-2", "s2")),
      env(7, "s2", { type: "request_escalated", request_id: "ap-2", is_question: false }),
      env(8, "s1", turnFin("t-1", true)),
      env(9, "s1", turnFin("t-1", true)),
    ];
    const raw = [
      mkAlert("hub-a", "s1", "approval", "ap-1"),
      mkAlert("hub-a", "s1", "question", "q-1"),
      mkAlert("hub-a", "s2", "approval", "ap-2"),
      mkAlert("hub-a", "s2", "approval", "ap-2"),
      mkAlert("hub-a", "s2", "approval", "ap-2"),
      mkAlert("hub-a", "s1", "done", "t-1"),
      mkAlert("hub-a", "s1", "done", "t-1"),
    ];

    const out = batcher.processBatch("hub-a", batch, raw);
    expect(out.map((a) => a.target)).toEqual([
      { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t-1" },
      { hubId: "hub-a", sessionId: "s2", kind: "approval", requestId: "ap-2" },
    ]);

    // 跨批重复 turn_finished 不重复响也不误取消新请求；跨批重复 request_escalated 不重复响
    const next = batcher.processBatch(
      "hub-a",
      [
        env(10, "s1", approvalReq("ap-open", "s1")),
        env(11, "s1", turnFin("t-1", true)),
        env(12, "s2", { type: "request_escalated", request_id: "ap-2", is_question: false }),
      ],
      [
        mkAlert("hub-a", "s1", "approval", "ap-open"),
        mkAlert("hub-a", "s1", "done", "t-1"),
        mkAlert("hub-a", "s2", "approval", "ap-2"),
      ],
    );
    expect(next.map((a) => a.target)).toEqual([
      { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-open" },
    ]);
  });

  it("按 Hub、会话和请求 ID 隔离，并保留正常结束轮次后的异步提问", () => {
    const batcher = createAlertBatcher();
    expect(
      batcher.processBatch(
        "hub-a",
        [env(1, "s1", approvalReq("ap-1", "s1")), env(2, "s1", approvalRes("ap-1"))],
        [mkAlert("hub-a", "s1", "approval", "ap-1")],
      ),
    ).toEqual([]);

    // 同 ID 在不同 Hub、不同会话、或同会话不同请求互不串扰
    expect(
      batcher
        .processBatch(
          "hub-b",
          [env(1, "s1", approvalReq("ap-1", "s1"))],
          [mkAlert("hub-b", "s1", "approval", "ap-1")],
        )
        .map((a) => a.target),
    ).toEqual([{ hubId: "hub-b", sessionId: "s1", kind: "approval", requestId: "ap-1" }]);

    expect(
      batcher
        .processBatch(
          "hub-a",
          [
            env(3, "s2", approvalReq("ap-1", "s2")),
            env(4, "s1", approvalReq("ap-2", "s1")),
            env(5, "s3", questionReq("q-def", "s3", true)),
            env(6, "s3", turnFin("t-def", true)),
          ],
          [
            mkAlert("hub-a", "s2", "approval", "ap-1"),
            mkAlert("hub-a", "s1", "approval", "ap-2"),
            mkAlert("hub-a", "s3", "question", "q-def"),
            mkAlert("hub-a", "s3", "done", "t-def"),
          ],
        )
        .map((a) => a.target),
    ).toEqual([
      { hubId: "hub-a", sessionId: "s3", kind: "done", turnId: "t-def" },
      { hubId: "hub-a", sessionId: "s2", kind: "approval", requestId: "ap-1" },
      { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-2" },
      { hubId: "hub-a", sessionId: "s3", kind: "question", requestId: "q-def" },
    ]);
  });

  it("重连补齐抑制历史完成与跨批已解决事项，保留未解决决策并支持同批跨界实时完成", () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 10, true);
    batcher.processBatch(
      "hub-a",
      [env(11, "s1", turnFin("t-live0", true))],
      [mkAlert("hub-a", "s1", "done", "t-live0")],
    );

    // 断线重连：服务端推进到 20，补齐跨越两批并同批衔接 seq=21 实时事件
    batcher.onConnected("hub-a", 20, true);
    const part1 = batcher.processBatch(
      "hub-a",
      [
        env(12, "s1", turnFin("t-old1", true)),
        env(13, "s2", turnFin("t-old2", false)),
        env(14, "s1", approvalReq("ap-resolved-later", "s1")),
        env(15, "child-1", approvalReq("ap-child", "child-1")),
      ],
      [
        mkAlert("hub-a", "s1", "done", "t-old1"),
        mkAlert("hub-a", "s2", "failed", "t-old2"),
        mkAlert("hub-a", "s1", "approval", "ap-resolved-later"),
        mkAlert("hub-a", "child-1", "approval", "ap-child"),
      ],
    );
    expect(part1).toEqual([]);

    const part2 = batcher.processBatch(
      "hub-a",
      [
        env(18, "s1", approvalRes("ap-resolved-later")),
        env(20, "s2", turnFin("t-old3", true)),
        env(21, "s1", turnFin("t-live1", true)),
      ],
      [mkAlert("hub-a", "s2", "done", "t-old3"), mkAlert("hub-a", "s1", "done", "t-live1")],
    );
    expect(part2.map((a) => a.target)).toEqual([
      { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t-live1" },
      { hubId: "hub-a", sessionId: "child-1", kind: "approval", requestId: "ap-child" },
    ]);

    // 广播漏帧时 flushCatchup 结算未决项；数据库重置（序号倒退）复位去重状态
    batcher.onConnected("hub-a", 30, true);
    expect(
      batcher.processBatch(
        "hub-a",
        [env(25, "s1", approvalReq("ap-lag", "s1"))],
        [mkAlert("hub-a", "s1", "approval", "ap-lag")],
      ),
    ).toEqual([]);
    expect(batcher.flushCatchup("hub-a").map((a) => a.target)).toEqual([
      { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-lag" },
    ]);

    batcher.onConnected("hub-a", 2, true);
    expect(
      batcher
        .processBatch(
          "hub-a",
          [env(3, "s1", approvalReq("ap-lag", "s1"))],
          [mkAlert("hub-a", "s1", "approval", "ap-lag")],
        )
        .map((a) => a.target),
    ).toEqual([{ hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-lag" }]);
  });

  it("按真实 ID 索引对应不卡后续无关审批，且补齐队列有界、结算后不重复发送", () => {
    // 前项无匹配或跨主机 alert 不得阻塞后续无关审批
    const batcher = createAlertBatcher();
    const matched = batcher.processBatch(
      "hub-a",
      [env(1, "s2", approvalReq("ap-real", "s2"))],
      [
        mkAlert("hub-a", "s-ghost", "approval", "ap-ghost"),
        mkAlert("hub-b", "s2", "approval", "ap-other"),
        mkAlert("hub-a", "s2", "approval", "ap-real"),
      ],
    );
    expect(matched.map((a) => a.target)).toEqual([
      { hubId: "hub-a", sessionId: "s2", kind: "approval", requestId: "ap-real" },
    ]);

    // 补齐队列受上限约束（淘汰最旧），且多次结算或重复到达均不重复发送
    const bounded = createAlertBatcher(2);
    bounded.onConnected("hub-a", 10, true);
    expect(
      bounded.processBatch(
        "hub-a",
        [
          env(1, "s1", approvalReq("ap-1", "s1")),
          env(2, "s1", approvalReq("ap-2", "s1")),
          env(3, "s1", approvalReq("ap-3", "s1")),
        ],
        [
          mkAlert("hub-a", "s1", "approval", "ap-1"),
          mkAlert("hub-a", "s1", "approval", "ap-2"),
          mkAlert("hub-a", "s1", "approval", "ap-3"),
        ],
      ),
    ).toEqual([]);
    expect(bounded.flushCatchup("hub-a").map((a) => a.target?.requestId)).toEqual(["ap-2", "ap-3"]);
    expect(bounded.flushCatchup("hub-a")).toEqual([]);
    expect(
      bounded.processBatch(
        "hub-a",
        [env(11, "s1", { type: "request_escalated", request_id: "ap-3", is_question: false })],
        [mkAlert("hub-a", "s1", "approval", "ap-3")],
      ),
    ).toEqual([]);
  });
});

describe("connection.ts 批处理集成与主机切换防串台", () => {
  let stop: (() => void) | null = null;

  beforeEach(() => {
    vi.useFakeTimers();
    useMesh.setState({
      hubs: [],
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      timelines: {},
      collabs: {},
      collabDirty: {},
      notificationTarget: null,
      lastSeq: 0,
      toasts: [],
    });
  });

  afterEach(() => {
    stop?.();
    stop = null;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("同批请求+解决不发通知但不丢 ingest 原始事件不改已读；重连补齐静默旧完成且子审批定位不受影响", async () => {
    const hub: HubEntry = {
      hubId: "hub-1",
      name: "主力机",
      lanUrls: ["ws://127.0.0.1:9000"],
      relayUrl: null,
      networkMode: "auto",
    };
    const main = testSession("s-main", "主会话", BASE_TS + 2_000, { unread: true });
    const child = testSession("s-child", "子协作", BASE_TS + 1_000, {
      parent_id: "s-main",
      unread: false,
    });
    const h = createBridgeHarness([hub], { "hub-1": [main, child] });

    stop = startConnection(h.bridge);
    await vi.advanceTimersByTimeAsync(0);
    useMesh.setState({
      activeId: "other-view",
      mode: "chat",
      timelines: { "s-main": { ...EMPTY_TIMELINE, loaded: true } },
    });
    ingest([env(10, "s-main", { type: "turn_started", turn_id: "t-init", kind: "chat" })]);

    // 1) 同批请求与解决：不弹系统通知，但时间线与 lastSeq 完整收到原始事件且不改 unread
    h.emit({
      kind: "envelope",
      hubId: "hub-1",
      envelope: env(11, "s-main", approvalReq("ap-same", "s-main")),
    });
    h.emit({
      kind: "envelope",
      hubId: "hub-1",
      envelope: env(12, "s-main", approvalRes("ap-same")),
    });
    await vi.advanceTimersByTimeAsync(20);

    expect(h.notify).not.toHaveBeenCalled();
    expect(useMesh.getState().lastSeq).toBe(12);
    const turn = useMesh.getState().timelines["s-main"]?.entries[0];
    expect(turn?.kind === "turn" ? turn.parts : []).toMatchObject([
      { kind: "approval", id: "ap-same", decision: "allow" },
    ]);
    expect(useMesh.getState().sessions.find((s) => s.id === "s-main")?.unread).toBe(true);
    expect(h.invoked.some((x) => x.type === "mark_session_read")).toBe(false);

    // 2) 断线重连补齐：旧完成不响，未解决子审批保留真实子会话与请求 ID，点击后能定位子审批
    h.emit({
      kind: "state_changed",
      hubId: "hub-1",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({ kind: "state_changed", hubId: "hub-1", connection: connected("hub-1", "主力机", 20) });
    h.emit({
      kind: "envelope",
      hubId: "hub-1",
      envelope: env(15, "s-main", turnFin("t-old", true)),
    });
    h.emit({
      kind: "envelope",
      hubId: "hub-1",
      envelope: env(18, "s-child", approvalReq("ap-child", "s-child")),
    });
    h.emit({
      kind: "envelope",
      hubId: "hub-1",
      envelope: env(20, "s-main", turnFin("t-old2", false)),
    });
    await vi.advanceTimersByTimeAsync(20);

    expect(h.notify).toHaveBeenCalledTimes(1);
    expect(h.notify).toHaveBeenCalledWith("子协作", "等待审批", {
      hubId: "hub-1",
      sessionId: "s-child",
      kind: "approval",
      requestId: "ap-child",
    });

    const target = h.notify.mock.calls[0]?.[2];
    h.emit({ kind: "notification_clicked", target });
    expect(useMesh.getState().activeId).toBe("s-child");
    expect(useMesh.getState().notificationTarget).toMatchObject({
      hubId: "hub-1",
      sessionId: "s-child",
      kind: "approval",
      requestId: "ap-child",
    });
    expect(h.invoked.some((x) => x.type === "mark_session_read")).toBe(false);
  });

  it("connectHub 最后一个 await getHubState 晚回包经 epoch 校验丢弃，不串到新主机", async () => {
    const hubA: HubEntry = {
      hubId: "hub-a",
      name: "主机 A",
      lanUrls: ["ws://127.0.0.1:9001"],
      relayUrl: null,
      networkMode: "auto",
    };
    const hubB: HubEntry = {
      hubId: "hub-b",
      name: "主机 B",
      lanUrls: ["ws://127.0.0.1:9002"],
      relayUrl: null,
      networkMode: "auto",
    };
    const h = createBridgeHarness([hubA, hubB], {
      "hub-a": [testSession("sa", "A 会话", BASE_TS + 1_000)],
      "hub-b": [testSession("sb", "B 会话", BASE_TS + 2_000)],
    });
    const staleHubAState = createDeferred<HubConnectionState>();
    h.getHubStateOverride.set("hub-a", () => staleHubAState.promise);
    h.states.set("hub-b", connected("hub-b", "主机 B", 42));

    stop = startConnection(h.bridge);
    await vi.advanceTimersByTimeAsync(0);
    // 此时 bootstrap 正在 connectHub("hub-a") 的 await getHubState("hub-a") 处挂起
    expect(useMesh.getState().hubId).toBe("hub-a");

    // 切换到主机 B 并连接成功
    await connectHub("hub-b");
    await vi.advanceTimersByTimeAsync(0);
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().hubName).toBe("主机 B");
    expect(useMesh.getState().lastSeq).toBe(42);

    // 主机 A 的旧 getHubState 晚回包到达：必须被 epoch 拦截，不得污染主机 B 状态
    staleHubAState.resolve(connected("hub-a", "主机 A 晚回包", 999));
    await vi.advanceTimersByTimeAsync(0);

    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().hubName).toBe("主机 B");
    expect(useMesh.getState().lastSeq).toBe(42);
    expect(useMesh.getState().sessions.map((s) => s.id)).toEqual(["sb"]);
  });
});
