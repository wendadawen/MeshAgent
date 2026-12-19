// 离线缓存与漏帧恢复单测共享夹具：统一提供测试 Hub、延迟容器、会话/事件构造与假桥工厂。

import type { HubEntry } from "../../src/bridge/interface";
import type { Command, EventEnvelope, Reply, Session } from "../../src/protocol";
import type {
  HubShellSnapshot,
  OfflineCacheBackend,
  TimelineSnapshot,
} from "../../src/state/offlineCache";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./bridge";
import { deferred, testEnvelope, testSession } from "./domain";

export { deferred };

export const HUB_A: HubEntry = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:8787/ws"] });
export const HUB_B: HubEntry = testHub("hub-b", "Hub B", { lanUrls: ["ws://127.0.0.1:8788/ws"] });

export function sess(id: string, title = id, overrides: Partial<Session> = {}): Session {
  return testSession({ id, title, provider: "claude", model: "sonnet", ...overrides });
}

export function env(
  seq: number,
  sessionId: string | null,
  event: EventEnvelope["event"],
): EventEnvelope {
  return testEnvelope(seq, sessionId, event, 1000 + seq);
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

/** 供单测注入的内存缓存后端，完整模拟分层读写、分桶清理与 schemaVersion 升级场景。 */
export function createMemoryOfflineCacheBackend(): OfflineCacheBackend & {
  shells: Map<string, unknown>;
  timelines: Map<string, unknown>;
} {
  const shells = new Map<string, unknown>();
  const timelines = new Map<string, unknown>();
  const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
  return {
    shells,
    timelines,
    readShell: async (h) => (shells.has(h) ? (clone(shells.get(h)) as HubShellSnapshot) : null),
    writeShell: async (s) => void shells.set(s.hubId, clone(s)),
    readTimeline: async (h, s) => {
      const k = `${h}\0${s}`;
      return timelines.has(k) ? (clone(timelines.get(k)) as TimelineSnapshot) : null;
    },
    writeTimeline: async (s) => void timelines.set(s.key, clone(s)),
    listTimelineMeta: async (hubId) =>
      Array.from(timelines.values()).flatMap((raw) => {
        const r = raw && typeof raw === "object" ? (raw as Partial<TimelineSnapshot>) : null;
        if (!r || typeof r.key !== "string" || typeof r.hubId !== "string") return [];
        if (hubId && r.hubId !== hubId) return [];
        return [
          {
            key: r.key,
            hubId: r.hubId,
            sessionId: String(r.sessionId ?? ""),
            updatedAt: Number(r.updatedAt ?? 0),
          },
        ];
      }),
    deleteTimeline: async (k) => void timelines.delete(k),
    deleteShell: async (h) => void shells.delete(h),
    deleteHub: async (h) => {
      shells.delete(h);
      for (const k of Array.from(timelines.keys())) if (k.startsWith(`${h}\0`)) timelines.delete(k);
    },
    clearAll: async () => (shells.clear(), timelines.clear()),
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
      return defaultHubReply(cmd, {
        name: hubs.find((h) => h.hubId === hubId)?.name ?? "Hub",
        sessions: sessionsByHub[hubId] ?? [],
      });
    },
  });
  return t;
}
