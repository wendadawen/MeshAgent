// 队列并发去重、归档清理、孤立新建草稿回收与更新竞态的状态回归测试。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState, UpdateState } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { Event as MeshEvent, EventEnvelope, Reply } from "../src/protocol";
import { cancelQueued, openNewChat, selectSession } from "../src/state/actions";
import { createAlertBatcher } from "../src/state/alertBatch";
import { connectHub, startConnection } from "../src/state/connection";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { ingest, useMesh } from "../src/state/store";
import { setDraft } from "../src/state/ui";
import { checkForUpdates, initUpdater, useUpdater } from "../src/state/updater";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testLink,
} from "./fixtures/bridge";

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => (resolve = res));
  return { promise, resolve };
}

const HUB_A = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:4132/ws"] });
const HUB_B = testHub("hub-b", "Hub B", { lanUrls: ["ws://192.168.1.9:4132/ws"] });

const env = (seq: number, session_id: string | null, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

describe("client 队列、归档、草稿与更新边界回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    resetNotificationTarget();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    useMesh.setState({
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      newChat: null,
      queues: {},
      drafts: {},
      hubDrafts: {},
      toasts: [],
    });
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    resetNotificationTarget();
    vi.restoreAllMocks();
  });

  it("不存在的排队消息撤回时报错", async () => {
    const mockBridge = createMockBridge();
    await mockBridge.pairHub("ma1-mock-first");
    await mockBridge.connect(MOCK_HUB_ID);
    await expect(
      mockBridge.invoke(MOCK_HUB_ID, {
        type: "cancel_queued_message",
        session_id: "s-agy",
        queue_id: "missing-q",
      }),
    ).rejects.toMatchObject({ code: "not_found" });
  });

  it("并发撤回只发送一次，归档清队列，切 Hub 不保留失效草稿", async () => {
    const s1 = makeSession({
      id: "s1",
      title: "队列会话",
      provider: "codex",
      model: "gpt-5.6-sol",
    });
    const cancelD = deferred<Reply>();
    let cancelN = 0;
    const states = new Map<string, HubConnectionState>();
    const { bridge, emit } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      listHubs: async () => [HUB_A, HUB_B],
      connect: async (hubId) => {
        const entry = hubId === HUB_B.hubId ? HUB_B : HUB_A;
        const st = testConnectedState(entry.hubId, entry.name, {
          link: testLink("l1", "Mac", { last_seen_at: 2 }),
          latestSeq: 10,
          latencyMs: 2,
        });
        states.set(hubId, st);
        emit({ kind: "state_changed", hubId, connection: st });
      },
      getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
      invoke: async (hubId, cmd): Promise<Reply> => {
        if (cmd.type === "cancel_queued_message") return ((cancelN += 1), cancelD.promise);
        return defaultHubReply(cmd, {
          name: hubId,
          sessions: hubId === HUB_A.hubId ? [s1] : [],
          providers: PROVIDERS,
        });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const c1 = cancelQueued("s1", "q1");
    expect(await cancelQueued("s1", "q1")).toBeNull();
    expect(cancelN).toBe(1);
    const queuedMsg = { id: "q1", text: "待发", images: [], queued_at: 1 };
    cancelD.resolve({ type: "queued_message", message: queuedMsg });
    expect(await c1).toEqual(queuedMsg);

    useMesh.setState({ queues: { s1: [{ id: "q1", text: "待发", images: [], queued_at: 1 }] } });
    ingest([env(5, "s1", { type: "session_updated", session: { ...s1, archived: true } })]);
    expect(useMesh.getState().queues.s1 ?? []).toEqual([]);

    openNewChat({ dir: "/repo-1", noDir: false });
    const k1 = useMesh.getState().newChat!.key;
    setDraft(k1, { text: "旧新建", images: [] });
    selectSession("s1");
    openNewChat({ dir: "/repo-2", noDir: false });
    const k2 = useMesh.getState().newChat!.key;
    setDraft(k2, { text: "新新建", images: [] });
    await connectHub("hub-b");
    expect(useMesh.getState().hubDrafts["hub-a"]?.newChat?.key).toBe(k2);
    expect(useMesh.getState().hubDrafts["hub-a"]?.drafts[k1]).toBeUndefined();
  });

  it("补齐期间已归档的会话不再发出待决提醒", () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 10, true);
    const out = batcher.processBatch(
      "hub-a",
      [
        env(6, "s1", {
          type: "question_requested",
          request: {
            id: "q-def",
            session_id: "s1",
            items: [{ id: "q-0", prompt: "确认？", options: [], multi_select: false }],
            deferred: true,
            awaiting_parent: false,
            created_at: 1,
          },
        }),
        env(10, "s1", {
          type: "session_updated",
          session: makeSession({
            id: "s1",
            title: "队列会话",
            provider: "codex",
            model: "gpt-5.6-sol",
            archived: true,
          }),
        }),
      ],
      [
        {
          title: "队列会话",
          kind: "question",
          error: null,
          away: true,
          target: { hubId: "hub-a", sessionId: "s1", kind: "question", requestId: "q-def" },
        },
      ],
    );
    expect(out).toEqual([]);
  });

  it("手动检查到更新后，静默检查的迟到错误不能覆盖结果", async () => {
    const silentCheck = deferred<UpdateState>();
    let checkN = 0;
    const { bridge: updBridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => ({
        mode: "auto",
        customUrl: "",
        autoCheck: true,
        builtinMirrors: [],
      }),
      checkUpdate: async () =>
        (checkN += 1) === 1
          ? silentCheck.promise
          : { status: "available", current: "0.6.5", version: "0.7.0", notes: "new" },
    });
    const pInit = initUpdater(updBridge);
    await waitFor(() => expect(checkN).toBe(1));
    await checkForUpdates();
    expect(useUpdater.getState().state.status).toBe("available");
    silentCheck.resolve({ status: "error", current: "0.6.5", message: "timeout" });
    await pInit;
    expect(useUpdater.getState().state.status).toBe("available");
  });
});
