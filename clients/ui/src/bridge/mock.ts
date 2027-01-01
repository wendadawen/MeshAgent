// 浏览器模拟桥：按 Hub 语义模拟三家 Agent（Antigravity、Codex、Claude Code）的对话、排队、审批、提问与工作区交互。

import { parseSafeHttpUrl, sliceUtf16Safe } from "../lib/format";
import type {
  CollabChild,
  Command,
  Event,
  EventEnvelope,
  QueuedMessage,
  Reply,
  Session,
} from "../protocol";
import {
  localHostError,
  registerHostResume,
  type BridgeEvent,
  type ClientBridge,
  type HubConnectionState,
  type UpdateConfig,
} from "./interface";
import {
  mockProcesses,
  DIRS,
  HOME,
  PROVIDERS,
  initialSessions,
  makeSession,
  seedEvents,
  turnDoneEvent,
} from "./mockData";
import {
  MOCK_HUB_ID as HUB,
  createMockHub,
  mockError,
  mockPending,
  mockHistoryPage,
} from "./mockHub";
import { createMockRunner } from "./mockRunner";
import { createMockWorkspaceHandler } from "./mockWorkspace";

export interface MockBridgeContext {
  sessions: Session[];
  history: EventEnvelope[];
  push: (sid: string | null, event: Event) => number;
  patch: (id: string, partial: Partial<Session>) => void;
  stop: (id: string) => boolean;
}

export interface MockBridgeExtension {
  listCollab?: (parentId: string) => CollabChild[];
  answer?: (command: Command) => Reply | null;
}

const defaultModel = (kind: Session["provider"]) =>
  PROVIDERS.find((p) => p.kind === kind)?.default_model ?? "default";

export function createMockBridge(
  extend?: (ctx: MockBridgeContext) => MockBridgeExtension,
): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  const sessions = initialSessions();
  const history: EventEnvelope[] = [];
  const queues = new Map<string, QueuedMessage[]>();
  let seq = 0;
  let idSeq = 0;
  let connected = false;
  let updateConfig: UpdateConfig = {
    mode: "auto",
    customUrl: "",
    autoCheck: true,
  };

  const emit = (event: BridgeEvent) => {
    for (const fn of [...listeners]) {
      try {
        fn(event);
      } catch {
        // 隔离单个监听器异常，避免阻塞其余订阅者。
      }
    }
  };
  const push = (sid: string | null, event: Event): number => {
    seq += 1;
    const envelope = { seq, ts: Date.now(), session_id: sid, event };
    history.push(envelope);
    emit({ kind: "envelope_batch", hubId: HUB, envelopes: [envelope] });
    return seq;
  };
  const pushEphemeral = (sid: string | null, event: Event) =>
    emit({
      kind: "envelope",
      hubId: HUB,
      envelope: { seq: 0, ts: Date.now(), session_id: sid, event },
    });
  const hub = createMockHub(
    () => emit({ kind: "state_changed", hubId: HUB, connection: state() }),
    (scope) => push(null, { type: "hub_invalidated", scope }),
  );
  const find = (id: string) => sessions.find((s) => s.id === id);
  const need = (id: string) => {
    const s = find(id);
    if (!s) throw mockError("not_found");
    return s;
  };
  const patch = (id: string, partial: Partial<Session>) => {
    const s = find(id);
    if (!s) return;
    Object.assign(s, partial, { updated_at: Date.now() });
    push(id, { type: "session_updated", session: { ...s } });
  };
  const setQueue = (sid: string, list: QueuedMessage[]) => {
    queues.set(sid, list);
    push(sid, { type: "queue_updated", queue: [...list] });
  };
  const { runs, stop, send } = createMockRunner({ find, need, patch, push, queues, setQueue });

  const workspaceAnswer = createMockWorkspaceHandler({ find, pushEphemeral });
  for (const { sessionId, event } of seedEvents()) push(sessionId, event);
  const ext = extend?.({ sessions, history, push, patch, stop });

  const state = (): HubConnectionState => {
    if (!connected) return { state: "disconnected", reason: null };
    if (!hub.running()) return { state: "reconnecting", attempt: 1 };
    const current = hub.listHubs().find((h) => h.hubId === HUB);
    if (current?.networkMode === "relay_only" && !current.relayUrl) {
      return {
        state: "disconnected",
        reason: mockError("invalid_input", "仅中继模式未配置中继地址"),
      };
    }
    return {
      state: "connected",
      server: hub.server(),
      link: hub.currentLink(),
      latestSeq: seq,
      latencyMs: 6,
      via: current?.networkMode === "relay_only" ? "relay" : "lan",
    };
  };

  function answer(command: Command): Reply {
    const extra = ext?.answer?.(command);
    if (extra) return extra;
    switch (command.type) {
      case "list_providers":
        return { type: "providers", providers: PROVIDERS };
      case "set_focus":
        return { type: "ok" };
      case "search_sessions": {
        const q = command.query.trim().toLowerCase();
        if (!q) return { type: "search_sessions", hits: [] };
        const limit = command.limit ?? 20;
        const safeLimit = Number.isFinite(limit) && limit > 0 ? Math.floor(limit) : 0;
        const hits = sessions
          .filter((s) => !s.parent_id && (command.include_archived || !s.archived))
          .map((s) => {
            const matchEv = history.find(
              (e) =>
                e.session_id === s.id &&
                ((e.event.type === "user_message" && e.event.text.toLowerCase().includes(q)) ||
                  (e.event.type === "text_delta" && e.event.text.toLowerCase().includes(q))),
            );
            const metaText = `${s.title} ${s.cwd ?? ""}`;
            if (!matchEv && !metaText.toLowerCase().includes(q)) return null;
            const snippet =
              matchEv?.event.type === "user_message" || matchEv?.event.type === "text_delta"
                ? sliceUtf16Safe(matchEv.event.text, 120)
                : metaText.trim();
            return {
              session_id: s.id,
              title: s.title,
              cwd: s.cwd,
              archived: s.archived,
              snippet,
              updated_at: s.updated_at,
            };
          })
          .filter((x): x is NonNullable<typeof x> => x !== null)
          .slice(0, safeLimit);
        return { type: "search_sessions", hits };
      }
      case "list_sessions": {
        const query = command.query?.trim().toLowerCase() ?? "";
        const filtered = sessions.filter((s) => {
          if (!command.include_archived && s.archived) return false;
          if (!query) return true;
          return (
            s.title.toLowerCase().includes(query) || (s.cwd?.toLowerCase().includes(query) ?? false)
          );
        });
        return { type: "sessions", sessions: filtered.map((s) => ({ ...s })) };
      }
      case "list_pending":
        return mockPending(runs, (id) => find(id)?.archived ?? true);
      case "get_collab_snapshot":
        if (need(command.parent_id).parent_id) throw mockError("invalid_input");
        return { type: "collab_snapshot", collab: ext?.listCollab?.(command.parent_id) ?? [] };
      case "get_collab_turn_events":
        need(command.child_id);
        return {
          type: "collab_turn_events",
          events: history.filter((e) => e.session_id === command.child_id),
          has_more: false,
        };
      case "get_session_history":
        need(command.session_id);
        return {
          type: "session_history_page",
          ...mockHistoryPage(history, command.session_id, command.before_seq, command.limit ?? 300),
        };
      case "get_session": {
        const s = need(command.session_id);
        const pending = runs.get(s.id)?.pending;
        const page = mockHistoryPage(history, s.id, null, command.limit ?? 300);
        return {
          type: "session_detail",
          session: { ...s },
          ...page,
          queue: [...(queues.get(s.id) ?? [])],
          pending_approvals: pending?.type === "approval_requested" ? [pending.request] : [],
          pending_questions: pending?.type === "question_requested" ? [pending.request] : [],
          collab: !s.parent_id ? (ext?.listCollab?.(s.id) ?? []) : [],
        };
      }
      case "create_session": {
        const now = Date.now();
        idSeq += 1;
        const s = makeSession({
          id: `s${now}-${idSeq}`,
          title: command.title ?? "",
          provider: command.provider,
          model: command.model ?? defaultModel(command.provider),
          effort: command.effort,
          fast: command.fast,
          thinking: command.thinking,
          context_tier: command.context_tier ?? null,
          cwd: command.cwd,
          permission: command.permission ?? "auto",
          created_at: now,
          updated_at: now,
        });
        sessions.unshift(s);
        push(s.id, { type: "session_updated", session: { ...s } });
        return { type: "session", ...s };
      }
      case "switch_session_agent": {
        const s = need(command.session_id);
        const saved = s.agent_models?.[command.provider];
        const model = command.model ?? saved?.model ?? defaultModel(command.provider);
        patch(s.id, {
          provider: command.provider,
          model,
          effort: command.effort,
          fast: command.fast,
          thinking: command.thinking,
          context_tier: command.context_tier ?? null,
          agent_models: {
            ...(s.agent_models ?? {}),
            [s.provider]: {
              model: s.model,
              effort: s.effort,
              fast: s.fast,
              thinking: s.thinking,
              context_tier: s.context_tier,
            },
          },
          external_id: null,
          context_used: null,
          context_limit: 0,
          status: "idle",
        });
        push(s.id, {
          type: "agent_switched",
          to_provider: command.provider,
          to_model: model,
          resumed: Boolean(saved),
        });
        return { type: "session", ...s };
      }
      case "send_message":
        return send(need(command.session_id).id, command.text, command.images, command.steer);
      case "promote_queued_message": {
        const list = [...(queues.get(command.session_id) ?? [])];
        const idx = list.findIndex((q) => q.id === command.queue_id);
        const [item] = idx >= 0 ? list.splice(idx, 1) : [];
        if (!item) throw mockError("not_found");
        setQueue(command.session_id, list);
        const run = runs.get(command.session_id);
        if (run) {
          run.promoted.push(item);
          stop(command.session_id);
          return { type: "message_accepted", queued: false, queue_id: null };
        }
        return send(command.session_id, item.text, item.images, false);
      }
      case "cancel_queued_message": {
        const prev = queues.get(command.session_id) ?? [];
        const removed = prev.find((q) => q.id === command.queue_id);
        if (!removed) throw mockError("not_found");
        setQueue(
          command.session_id,
          prev.filter((q) => q.id !== command.queue_id),
        );
        return { type: "queued_message", message: removed };
      }
      case "update_queued_message": {
        const prev = queues.get(command.session_id) ?? [];
        const exists = prev.some((q) => q.id === command.queue_id);
        if (!exists) throw mockError("not_found");
        setQueue(
          command.session_id,
          prev.map((q) => (q.id === command.queue_id ? { ...q, text: command.text.trim() } : q)),
        );
        return { type: "ok" };
      }
      case "resume_queue":
        return { type: "ok" };
      case "respond_approval":
      case "respond_question": {
        const isAppr = command.type === "respond_approval";
        const run = runs.get(command.session_id);
        const pending = run?.pending;
        if (
          !run?.resolve ||
          !pending ||
          pending.type !== (isAppr ? "approval_requested" : "question_requested") ||
          pending.request.id !== (isAppr ? command.approval_id : command.question_id)
        )
          throw mockError("not_found");
        const reply = isAppr
          ? command.decision
          : command.answer
              .flatMap((a) => {
                const item =
                  pending.type === "question_requested"
                    ? pending.request.items.find((i) => i.id === a.item_id)
                    : undefined;
                return [
                  ...a.option_ids.map((id) => item?.options.find((o) => o.id === id)?.label),
                  a.text,
                ].filter(Boolean);
              })
              .join("、");
        delete run.pending;
        push(
          command.session_id,
          isAppr
            ? {
                type: "approval_resolved",
                approval_id: command.approval_id,
                decision: command.decision,
              }
            : {
                type: "question_resolved",
                question_id: command.question_id,
                answer: reply,
                resolved_by: "human",
              },
        );
        run.resolve(reply);
        return { type: "ok" };
      }
      case "set_session_model": {
        const cur = need(command.session_id);
        const same = cur.model === command.model;
        patch(command.session_id, {
          model: command.model,
          effort: command.effort,
          fast: command.fast ?? cur.fast,
          thinking: command.thinking ?? (same ? cur.thinking : false),
          context_tier:
            command.context_tier !== undefined
              ? command.context_tier || null
              : same
                ? cur.context_tier
                : null,
        });
        return { type: "session", ...cur };
      }
      case "set_session_permission":
      case "rename_session": {
        const s = need(command.session_id);
        patch(
          s.id,
          command.type === "rename_session"
            ? { title: command.title }
            : { permission: command.permission },
        );
        return { type: "session", ...s };
      }
      case "pin_session": {
        const s = need(command.session_id);
        if (!s.archived && !s.parent_id) {
          s.pinned_at = command.pinned ? (s.pinned_at ?? Date.now()) : null;
          push(s.id, { type: "session_updated", session: { ...s } });
        }
        return { type: "session", ...s };
      }
      case "reorder_pinned_sessions": {
        const current = [...sessions.values()]
          .filter((s) => !s.archived && !s.parent_id && s.pinned_at !== null)
          .sort((a, b) => (b.pinned_at ?? 0) - (a.pinned_at ?? 0));
        const pinnedIds = new Set(current.map((s) => s.id));
        const ordered: string[] = [];
        const seen = new Set<string>();
        for (const id of command.session_ids) {
          if (pinnedIds.has(id) && !seen.has(id)) {
            seen.add(id);
            ordered.push(id);
          }
        }
        for (const s of current) {
          if (!seen.has(s.id)) {
            seen.add(s.id);
            ordered.push(s.id);
          }
        }
        const maxExisting = current.reduce((m, s) => Math.max(m, s.pinned_at ?? 0), 0);
        const top = Math.max(Date.now(), maxExisting, ordered.length);
        const updated = [];
        for (let i = 0; i < ordered.length; i += 1) {
          const s = find(ordered[i]!);
          if (!s) continue;
          const target = top - i;
          if (s.pinned_at !== target) {
            s.pinned_at = target;
            push(s.id, { type: "session_updated", session: { ...s } });
          }
          updated.push({ ...s });
        }
        return { type: "sessions", sessions: updated };
      }
      case "mark_session_read": {
        const s = need(command.session_id);
        if (s.unread && s.updated_at === command.updated_at) {
          s.unread = false;
          push(s.id, { type: "session_updated", session: { ...s } });
        }
        return { type: "session", ...s };
      }
      case "interrupt_session":
      case "interrupt_session_all": {
        const s = need(command.session_id);
        if (s.archived) throw mockError("session_archived");
        if (!stop(s.id)) throw mockError("session_idle");
        return { type: "ok" };
      }
      case "archive_session": {
        const s = need(command.session_id);
        if (s.parent_id !== null) throw mockError("invalid_input", "子会话随主会话一起归档或恢复");
        if (command.archived !== s.archived) {
          if (command.archived) {
            const run = runs.get(s.id);
            if (run) run.promoted = [];
            stop(s.id);
          }
          patch(s.id, {
            archived: command.archived,
            status: "idle",
            unread: false,
            ...(command.archived ? { pinned_at: null } : {}),
          });
        }
        return { type: "session", ...s };
      }
      case "compact_session": {
        const sid = command.session_id;
        const turnId = `k${Date.now()}-${++idSeq}`;
        const cur = find(sid);
        const used = Math.round((cur?.context_used ?? 0) * 0.2);
        push(sid, { type: "turn_started", turn_id: turnId, kind: "compact" });
        push(sid, {
          type: "context_updated",
          used,
          limit: cur?.context_limit ?? 0,
          measured: true,
          reset: "compact",
        });
        push(
          sid,
          turnDoneEvent(turnId, cur, {
            ok: true,
            interrupted: false,
            durationMs: 900,
            model: null,
          }),
        );
        patch(sid, { context_used: used });
        return { type: "ok" };
      }
      case "list_processes":
        return mockProcesses(sessions);
      case "wake_session":
      case "sleep_session": {
        const s = need(command.session_id);
        if (s.archived) throw mockError("session_archived");
        patch(s.id, { process_alive: command.type === "wake_session" });
        return { type: "session", ...s };
      }
      case "list_dirs": {
        const current = command.path || HOME;
        return {
          type: "dirs",
          current,
          parent: current === HOME ? null : current.slice(0, current.lastIndexOf("/")) || null,
          entries: DIRS[current] ?? [],
          selection_error: current === HOME ? "主目录包含 Hub 数据目录" : undefined,
        };
      }
      default: {
        const ws = workspaceAnswer(command);
        if (ws) return ws;
        throw mockError("unsupported", command.type);
      }
    }
  }

  const noop = async () => undefined;
  const okTrue = async () => true;
  const setConn = async (v: boolean) => {
    connected = v;
    emit({ kind: "state_changed", hubId: HUB, connection: state() });
  };

  return {
    capabilities: {
      platform:
        /macintosh|mac os x/i.test(navigator.userAgent) && !(navigator.maxTouchPoints > 1)
          ? "macos"
          : "web",
      canStartLocalHub: true,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
      canNativeBrowser: false,
    },
    listHubs: async () => hub.listHubs(),
    pairHub: async (code) => hub.pairHub(code),
    removeHub: async (hubId) => {
      hub.removeHub(hubId);
      if (hubId === HUB && connected) {
        connected = false;
        emit({ kind: "state_changed", hubId: HUB, connection: state() });
      }
    },
    updateHubNetwork: async (hubId, patchNet) => hub.updateHubNetwork(hubId, patchNet),
    connect: () => setConn(true),
    disconnect: () => setConn(false),
    getHubState: async () => state(),
    diagnoseHubNetwork: async (hubId) => ({
      hubId,
      networkMode: "auto",
      activeVia: connected ? "lan" : undefined,
      udpDiscovered: ["127.0.0.1:39771"],
      routes: [{ via: "lan", target: "127.0.0.1:39771", status: "ok", latencyMs: 3 }],
      summary: "局域网直连正常（3 ms）",
    }),
    invoke: async (_hubId, command) => {
      if (state().state !== "connected") throw mockError("disconnected");
      return hub.answer(command) ?? answer(command);
    },
    subscribe: (listener) => (listeners.add(listener), () => listeners.delete(listener)),
    onBackRequest: () => () => undefined,
    onHostResume: (handler) => registerHostResume(handler),
    localHubStatus: async () => hub.localHubStatus(),
    startLocalHub: async () => hub.startLocalHub(),
    notify: noop,
    takePendingNotification: async () => null,
    syncNotifyPrefs: noop,
    isIgnoringBatteryOptimizations: okTrue,
    requestIgnoreBatteryOptimizations: noop,
    requestCamera: okTrue,
    openExternal: async (url) => {
      const parsed = parseSafeHttpUrl(url);
      if (!parsed) {
        throw localHostError(
          "仅支持打开安全的 HTTP(S) 外部链接",
          "无法打开外部链接",
          "invalid_input",
        );
      }
      window.open(parsed.href, "_blank", "noopener,noreferrer");
    },
    getUpdateState: async () => ({ status: "idle", current: hub.server().version }),
    checkUpdate: async () => ({ status: "up_to_date", current: hub.server().version }),
    installUpdate: noop,
    cancelDeferredUpdate: noop,
    getUpdateConfig: async () => updateConfig,
    setUpdateConfig: async (input) => (
      (updateConfig = { ...updateConfig, ...input }),
      updateConfig
    ),
  };
}
