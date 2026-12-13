// 队列并发去重、归档清理、孤立新建草稿回收与更新竞态的状态回归测试。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  UpdateState,
} from "../src/bridge/interface";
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

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => (resolve = res));
  return { promise, resolve };
}

const HUB_A: HubEntry = {
  hubId: "hub-a",
  name: "Hub A",
  lanUrls: ["ws://127.0.0.1:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};
const HUB_B: HubEntry = {
  hubId: "hub-b",
  name: "Hub B",
  lanUrls: ["ws://192.168.1.9:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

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
        session_id: "s-cursor",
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
    const listeners = new Set<(e: BridgeEvent) => void>();
    const states = new Map<string, HubConnectionState>();
    const emit = (e: BridgeEvent) => listeners.forEach((fn) => fn(e));
    const base = createMockBridge();
    const bridge: ClientBridge = {
      ...base,
      capabilities: { ...base.capabilities, canAutoUpdate: true },
      listHubs: async () => [HUB_A, HUB_B],
      connect: async (hubId) => {
        const entry = hubId === HUB_B.hubId ? HUB_B : HUB_A;
        const st: HubConnectionState = {
          state: "connected",
          server: {
            node_id: entry.hubId,
            name: entry.name,
            version: "0.5.31",
            platform: "macos",
            data_dir: "/tmp/mesh",
            log_path: "/tmp/mesh/server.log",
          },
          latestSeq: 10,
          latencyMs: 2,
          via: "lan",
        };
        states.set(hubId, st);
        emit({ kind: "state_changed", hubId, connection: st });
      },
      disconnect: async () => undefined,
      getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
      subscribe: (fn) => (listeners.add(fn), () => listeners.delete(fn)),
      localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
      takePendingNotification: async () => null,
      invoke: async (hubId, cmd): Promise<Reply> => {
        if (cmd.type === "cancel_queued_message") return ((cancelN += 1), cancelD.promise);
        if (cmd.type === "list_sessions")
          return { type: "sessions", sessions: hubId === HUB_A.hubId ? [s1] : [] };
        if (cmd.type === "list_providers") return { type: "providers", providers: PROVIDERS };
        if (cmd.type === "get_hub_settings")
          return {
            type: "hub_settings",
            name: hubId,
            idle_minutes: 15,
            enabled_models: {},
            delegated_models: {},
            auto_compact: {},
            model_prefs: { by_provider: {} },
            relay_url: null,
          };
        if (cmd.type === "current_link")
          return {
            type: "link",
            id: "l1",
            name: "Mac",
            level: "admin",
            paired_at: 1,
            last_seen_at: 2,
          };
        if (cmd.type === "list_links") return { type: "links", links: [] };
        if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
        if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
        return { type: "ok" };
      },
    };
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const c1 = cancelQueued("s1", "q1");
    expect(await cancelQueued("s1", "q1")).toBe(false);
    expect(cancelN).toBe(1);
    cancelD.resolve({ type: "ok" });
    expect(await c1).toBe(true);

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
            prompt: "确认？",
            options: [],
            items: [],
            deferred: true,
            awaiting_parent: false,
            created_at: 1,
          },
        }),
        env(10, "s1", {
          type: "session_updated",
          session: makeSession({ id: "s1", archived: true }),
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
    const bridge = createMockBridge();
    const silentCheck = deferred<UpdateState>();
    let checkN = 0;
    const updBridge: ClientBridge = {
      ...bridge,
      capabilities: { ...bridge.capabilities, canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.5.31" }),
      getUpdateConfig: async () => ({
        mode: "auto",
        customUrl: "",
        autoCheck: true,
        builtinMirrors: [],
      }),
      checkUpdate: async () =>
        (checkN += 1) === 1
          ? silentCheck.promise
          : { status: "available", current: "0.5.31", version: "0.6.0", notes: "new" },
    };
    const pInit = initUpdater(updBridge);
    await waitFor(() => expect(checkN).toBe(1));
    await checkForUpdates();
    expect(useUpdater.getState().state.status).toBe("available");
    silentCheck.resolve({ status: "error", current: "0.5.31", message: "timeout" });
    await pInit;
    expect(useUpdater.getState().state.status).toBe("available");
  });
});
