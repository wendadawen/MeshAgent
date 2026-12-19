// 离线缓存与漏帧恢复单测共享夹具：统一提供测试 Hub、延迟容器、会话/事件构造与假桥工厂。

import { makeSession } from "../../src/bridge/mockData";
import type { HubEntry } from "../../src/bridge/interface";
import type { Command, EventEnvelope, Reply, Session } from "../../src/protocol";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./bridge";

export const HUB_A: HubEntry = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:8787/ws"] });
export const HUB_B: HubEntry = testHub("hub-b", "Hub B", { lanUrls: ["ws://127.0.0.1:8788/ws"] });

export function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export function sess(id: string, title = id, overrides: Partial<Session> = {}): Session {
  return makeSession({ id, title, provider: "claude", model: "sonnet", ...overrides });
}

export function env(
  seq: number,
  sessionId: string | null,
  event: EventEnvelope["event"],
): EventEnvelope {
  return { seq, ts: 1000 + seq, session_id: sessionId, event };
}

export function detailOf(session: Session, events: EventEnvelope[]): Reply {
  return {
    type: "session_detail",
    session,
    events,
    has_more: false,
    pending_approvals: [],
    pending_questions: [],
    queue: [],
  };
}

export function makeHarness(options: {
  hubs?: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined;
}) {
  const hubs = options.hubs ?? [HUB_A];
  const sessionsByHub = options.sessionsByHub ?? {};
  const t = createTestBridge({
    capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
    listHubs: async () => hubs,
    connect: async (hubId) => {
      const hub = hubs.find((h) => h.hubId === hubId) ?? HUB_A;
      t.emit({ kind: "state_changed", hubId, connection: testConnectedState(hubId, hub.name) });
    },
    disconnect: async () => undefined,
    getHubState: async (hubId) => {
      const hub = hubs.find((h) => h.hubId === hubId) ?? HUB_A;
      return testConnectedState(hubId, hub.name, { latestSeq: 10 });
    },
    invoke: async (hubId, cmd) => {
      const custom = options.onInvoke?.(hubId, cmd);
      if (custom !== undefined) return custom;
      if (cmd.type === "list_sessions") {
        return { type: "sessions", sessions: sessionsByHub[hubId] ?? [] };
      }
      if (cmd.type === "list_providers") return { type: "providers", providers: [] };
      if (cmd.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          ...testHubSettings(hubs.find((h) => h.hubId === hubId)?.name ?? "Hub"),
        };
      }
      if (cmd.type === "list_links") return { type: "links", links: [] };
      if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
      if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
      return { type: "ok" };
    },
  });
  return t;
}
