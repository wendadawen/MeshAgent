// 浏览器模拟桥：按 Hub 语义模拟四家 Agent 的对话、排队、审批、提问与工作区交互。

import type {
  CollabChild,
  Command,
  Event,
  EventEnvelope,
  ImageAttachment,
  QueuedMessage,
  Reply,
  Session,
} from "../protocol";
import type { BridgeEvent, ClientBridge, HubConnectionState, UpdateConfig } from "./interface";
import {
  mockProcesses,
  DEMO_QUESTION_ITEMS,
  DEMO_REPLY_OK,
  DEMO_USAGE,
  DIRS,
  HOME,
  PROVIDERS,
  initialSessions,
  makeSession,
  seedEvents,
  turnDoneEvent,
} from "./mockData";
import { MOCK_HUB_ID as HUB, createMockHub, mockError, mockPending } from "./mockHub";
import { createMockWorkspaceHandler } from "./mockWorkspace";

type PendingEvent = Extract<Event, { type: "approval_requested" | "question_requested" }>;

interface Run {
  pending?: PendingEvent;
  snapshot: Session;
  waitMs: number;
  turnId: string;
  stopped: boolean;
  resolve: ((answer: string | null) => void) | null;
  promoted?: QueuedMessage;
}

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

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
const defaultModel = (kind: Session["provider"]) =>
  PROVIDERS.find((p) => p.kind === kind)?.default_model ?? "default";

export function createMockBridge(
  extend?: (ctx: MockBridgeContext) => MockBridgeExtension,
): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  const sessions = initialSessions();
  const history: EventEnvelope[] = [];
  const queues = new Map<string, QueuedMessage[]>();
  const runs = new Map<string, Run>();
  let seq = 0;
  let connected = false;
  let updateConfig: UpdateConfig = {
    mode: "auto",
    customUrl: "",
    autoCheck: true,
    builtinMirrors: ["https://ghfast.top/", "https://gh-proxy.org/"],
  };

  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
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
  const stop = (sid: string): boolean => {
    const run = runs.get(sid);
    if (!run) return false;
    run.stopped = true;
    run.resolve?.(null);
    return true;
  };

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

  async function stream(
    sid: string,
    run: Run,
    type: "text_delta" | "thinking_delta",
    text: string,
  ) {
    for (let i = 0; i < text.length && !run.stopped; i += 4) {
      push(sid, { type, text: text.slice(i, i + 4) });
      await sleep(30);
    }
  }

  async function wait(sid: string, run: Run, event: PendingEvent): Promise<string | null> {
    const start = Date.now();
    run.pending = event;
    patch(sid, { status: "waiting_approval" });
    const res = await new Promise<string | null>((resolve) => {
      run.resolve = resolve;
      push(sid, event);
    });
    run.waitMs += Date.now() - start;
    run.resolve = null;
    delete run.pending;
    if (!run.stopped) patch(sid, { status: "running" });
    return res;
  }

  async function turn(sid: string, text: string) {
    const started = Date.now();
    const turnId = `t${started}`;
    const run: Run = {
      turnId,
      stopped: false,
      resolve: null,
      snapshot: { ...need(sid) },
      waitMs: 0,
    };
    runs.set(sid, run);
    patch(sid, { status: "running", unread: false });
    push(sid, { type: "turn_started", turn_id: turnId, kind: "chat" });
    await stream(sid, run, "thinking_delta", `用户说「${text.slice(0, 20)}」。先看一下当前目录。`);

    let ok = true;
    if (!run.stopped && find(sid)?.permission === "ask") {
      const req = {
        id: `ap${started}`,
        session_id: sid,
        tool_name: "shell",
        summary: "ls -la",
        detail: "当前为需审批模式",
        created_at: Date.now(),
      };
      ok = (await wait(sid, run, { type: "approval_requested", request: req })) === "allow";
    }
    if (!run.stopped && ok) {
      push(sid, {
        type: "tool_started",
        call_id: `${turnId}-ls`,
        name: "shell",
        input_summary: "ls -la",
      });
      await sleep(400);
      push(sid, {
        type: "tool_finished",
        call_id: `${turnId}-ls`,
        ok: true,
        output_summary: "Cargo.toml\ncrates\nclients\ndocs",
      });
    }
    if (!run.stopped && text.includes("问我")) {
      const req = {
        id: `q${started}`,
        session_id: sid,
        items: DEMO_QUESTION_ITEMS,
        deferred: false,
        awaiting_parent: false,
        created_at: Date.now(),
      };
      const reply = await wait(sid, run, { type: "question_requested", request: req });
      await stream(sid, run, "text_delta", `收到：${reply ?? ""}。\n\n`);
    }
    await stream(
      sid,
      run,
      "text_delta",
      ok ? DEMO_REPLY_OK : "好的，已跳过该命令，**没有执行任何操作**。",
    );
    finish(sid, run, turnId, started);
  }

  function finish(sid: string, run: Run, turnId: string, started: number) {
    runs.delete(sid);
    const s = find(sid);
    const used = (s?.context_used ?? 0) + 2600;
    push(sid, { type: "context_updated", used, limit: s?.context_limit ?? 0 });
    push(
      sid,
      turnDoneEvent(turnId, run.snapshot, {
        ok: !run.stopped,
        interrupted: run.stopped,
        durationMs: Math.max(0, Date.now() - started - run.waitMs),
        waitMs: run.waitMs,
        usage: DEMO_USAGE,
      }),
    );
    patch(sid, { status: "idle", context_used: used, unread: !run.stopped && !s?.parent_id });
    const next = run.promoted ?? (run.stopped ? undefined : queues.get(sid)?.shift());
    if (!next) return;
    if (!run.promoted) push(sid, { type: "queue_updated", queue: [...(queues.get(sid) ?? [])] });
    startTurn(sid, next.text, next.images);
  }

  function startTurn(sid: string, text: string, images: ImageAttachment[]) {
    const s = find(sid);
    if (s && !s.title)
      patch(sid, { title: (text || images[0]?.name || "").replace(/\s+/g, " ").slice(0, 18) });
    push(sid, { type: "user_message", text, images });
    void turn(sid, text);
  }

  function send(sid: string, text: string, images: ImageAttachment[], steer: boolean): Reply {
    const run = runs.get(sid);
    if (!run) {
      startTurn(sid, text, images);
      return { type: "message_accepted", queued: false, queue_id: null };
    }
    const session = find(sid);
    if (
      steer &&
      session?.status === "running" &&
      !run.stopped &&
      PROVIDERS.find((p) => p.kind === session.provider)?.native_steer
    ) {
      push(sid, { type: "user_steered", turn_id: run.turnId, text, images });
      return { type: "message_accepted", queued: false, queue_id: null };
    }
    const item = { id: `q${Date.now()}`, text, images, queued_at: Date.now() };
    setQueue(sid, [...(queues.get(sid) ?? []), item]);
    return { type: "message_accepted", queued: true, queue_id: item.id };
  }

  function answer(command: Command): Reply {
    const extra = ext?.answer?.(command);
    if (extra) return extra;
    switch (command.type) {
      case "list_providers":
        return { type: "providers", providers: PROVIDERS };
      case "list_sessions":
        return { type: "sessions", sessions: sessions.map((s) => ({ ...s })) };
      case "list_pending":
        return mockPending(runs, (id) => find(id)?.archived ?? true);
      case "get_collab_snapshot":
        if (need(command.parent_id).parent_id) throw mockError("invalid_input");
        return { type: "collab_snapshot", collab: ext?.listCollab?.(command.parent_id) ?? [] };
      case "get_session": {
        const s = need(command.session_id);
        const pending = runs.get(s.id)?.pending;
        const before = command.before_seq;
        const limit = command.limit ?? 300;
        const matched = history.filter(
          (e) => e.session_id === s.id && (before === null || e.seq < before),
        );
        const hasMore = matched.length > limit;
        return {
          type: "session_detail",
          session: { ...s },
          events: hasMore ? matched.slice(-limit) : matched,
          has_more: hasMore,
          queue: [...(queues.get(s.id) ?? [])],
          pending_approvals: pending?.type === "approval_requested" ? [pending.request] : [],
          pending_questions: pending?.type === "question_requested" ? [pending.request] : [],
          collab: before === null && !s.parent_id ? (ext?.listCollab?.(s.id) ?? []) : [],
        };
      }
      case "create_session": {
        const now = Date.now();
        const s = makeSession({
          id: `s${now}`,
          title: "",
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
          run.promoted = item;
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
                answer: command.answer,
                resolved_by: "human",
              },
        );
        run.resolve(isAppr ? command.decision : command.answer);
        return { type: "ok" };
      }
      case "set_session_model": {
        const cur = find(command.session_id);
        const same = cur?.model === command.model;
        patch(command.session_id, {
          model: command.model,
          effort: command.effort,
          fast: command.fast ?? cur?.fast ?? false,
          thinking: command.thinking ?? (same ? cur.thinking : false),
          context_tier:
            command.context_tier !== undefined
              ? command.context_tier || null
              : same
                ? cur.context_tier
                : null,
        });
        return { type: "ok" };
      }
      case "set_session_permission":
        patch(command.session_id, { permission: command.permission });
        return { type: "ok" };
      case "rename_session":
        patch(command.session_id, { title: command.title });
        return { type: "ok" };
      case "pin_session": {
        const s = find(command.session_id);
        if (s && !s.archived && !s.parent_id) {
          s.pinned_at = command.pinned ? (s.pinned_at ?? Date.now()) : null;
          push(s.id, { type: "session_updated", session: { ...s } });
        }
        return { type: "ok" };
      }
      case "mark_session_read": {
        const s = need(command.session_id);
        if (s.unread) {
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
          if (command.archived) stop(s.id);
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
        const turnId = `k${Date.now()}`;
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
            usage: null,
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
        if (s.archived && command.type === "wake_session") throw mockError("session_archived");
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
      default:
        return workspaceAnswer(command) ?? { type: "ok" };
    }
  }

  const noop = async () => undefined;
  const okTrue = async () => true;

  return {
    capabilities: {
      platform: /macintosh|mac os x/i.test(navigator.userAgent) ? "macos" : "web",
      canStartLocalHub: true,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    },
    listHubs: async () => hub.listHubs(),
    pairHub: async (code) => hub.pairHub(code),
    removeHub: async (hubId) => ((connected = false), hub.removeHub(hubId)),
    updateHubNetwork: async (hubId, patchNet) => hub.updateHubNetwork(hubId, patchNet),
    connect: async () => (
      (connected = true),
      emit({ kind: "state_changed", hubId: HUB, connection: state() })
    ),
    disconnect: async () => (
      (connected = false),
      emit({ kind: "state_changed", hubId: HUB, connection: state() })
    ),
    getHubState: async () => state(),
    invoke: async (_hubId, command) => {
      if (state().state !== "connected") throw mockError("disconnected");
      return hub.answer(command) ?? answer(command);
    },
    subscribe: (listener) => (listeners.add(listener), () => listeners.delete(listener)),
    onBackRequest: () => () => undefined,
    onHostResume: (handler) => {
      const onVisible = () => document.visibilityState !== "hidden" && handler();
      document.addEventListener("visibilitychange", onVisible);
      return () => document.removeEventListener("visibilitychange", onVisible);
    },
    localHubStatus: async () => hub.localHubStatus(),
    startLocalHub: async () => hub.startLocalHub(),
    notify: noop,
    takePendingNotification: async () => null,
    syncNotifyPrefs: noop,
    isIgnoringBatteryOptimizations: okTrue,
    requestIgnoreBatteryOptimizations: noop,
    requestCamera: okTrue,
    openExternal: async (url) => void window.open(url, "_blank", "noopener,noreferrer"),
    getUpdateState: async () => ({ status: "idle", current: "0.1.0" }),
    checkUpdate: async () => ({ status: "up_to_date", current: "0.1.0" }),
    installUpdate: noop,
    getUpdateConfig: async () => updateConfig,
    setUpdateConfig: async (input) => (
      (updateConfig = { ...updateConfig, ...input }),
      updateConfig
    ),
  };
}
