// 浏览器模拟桥：按 Hub 的真实语义（排队、插话、审批、提问、压缩、自动标题）模拟四家 Agent。

import type {
  Command,
  Event,
  EventEnvelope,
  ImageAttachment,
  QueuedMessage,
  Reply,
  Session,
} from "../protocol";
import type { BridgeEvent, ClientBridge, HubConnectionState } from "./interface";
import { createMockCollab, resolveMockScenario, type MockScenario } from "./mockCollab";
import { DIRS, HOME, PROVIDERS, initialSessions, makeSession, seedEvents } from "./mockData";
import { MOCK_HUB_ID as HUB, createMockHub, mockError } from "./mockHub";
import { createMockWorkspaceHandler } from "./mockWorkspace";

interface Run {
  turnId: string;
  stopped: boolean;
  resolve: ((answer: string | null) => void) | null;
  promoted?: QueuedMessage;
}

export function createMockBridge(options?: { scenario?: MockScenario }): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  const sessions = initialSessions();
  let externalMcps: import("../protocol").ExternalMcpServer[] = [];
  const history: EventEnvelope[] = [];
  const queues = new Map<string, QueuedMessage[]>();
  const runs = new Map<string, Run>();
  let seq = 0;
  let connected = false;

  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
  const hub = createMockHub(() => emit({ kind: "state_changed", hubId: HUB, connection: state() }));
  const push = (sid: string | null, event: Event): number => {
    seq += 1;
    const envelope = { seq, ts: Date.now(), session_id: sid, event };
    history.push(envelope);
    emit({ kind: "envelope", hubId: HUB, envelope });
    return seq;
  };
  const pushEphemeral = (sid: string | null, event: Event) => {
    const envelope = { seq: 0, ts: Date.now(), session_id: sid, event };
    emit({ kind: "envelope", hubId: HUB, envelope });
  };
  const find = (id: string) => sessions.find((s) => s.id === id);
  const workspaceAnswer = createMockWorkspaceHandler({ find, push, pushEphemeral });
  const patch = (id: string, partial: Partial<Session>) => {
    const s = find(id);
    if (!s) return;
    Object.assign(s, partial, { updated_at: Date.now() });
    push(id, { type: "session_updated", session: { ...s } });
  };
  /** 连着的 Hub 被停止后，与真实连接引擎一样进入重连，Hub 再次启动后自动恢复。 */
  const state = (): HubConnectionState => {
    if (!connected) return { state: "disconnected", reason: null };
    if (!hub.running()) return { state: "reconnecting", attempt: 1 };
    const current = hub.listHubs().find((h) => h.hubId === HUB);
    if (current?.networkMode === "relay_only" && !current.relayUrl)
      return {
        state: "disconnected",
        reason: mockError("invalid_input", "仅中继模式未配置中继地址"),
      };
    return {
      state: "connected",
      server: hub.server(),
      latestSeq: seq,
      latencyMs: 6,
      via: current?.networkMode === "relay_only" ? "relay" : "lan",
    };
  };
  const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

  for (const { sessionId, event } of seedEvents()) push(sessionId, event);
  const collab = createMockCollab(
    { sessions, history, push, patch, stop },
    resolveMockScenario(options?.scenario),
  );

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

  async function wait(sid: string, run: Run, event: Event): Promise<string | null> {
    patch(sid, { status: "waiting_approval" });
    const result = await new Promise<string | null>((resolve) => {
      run.resolve = resolve;
      push(sid, event);
    });
    run.resolve = null;
    if (!run.stopped) patch(sid, { status: "running" });
    return result;
  }

  async function turn(sid: string, text: string) {
    const started = Date.now();
    const turnId = `t${started}`;
    const run: Run = { turnId, stopped: false, resolve: null };
    runs.set(sid, run);
    patch(sid, { status: "running", unread: false });
    push(sid, { type: "turn_started", turn_id: turnId, kind: "chat" });
    await stream(
      sid,
      run,
      "thinking_delta",
      `用户说「${text.slice(0, 20)}」。先看一下当前目录，再给出结论。`,
    );
    let ok = true;
    if (!run.stopped && find(sid)?.permission === "ask") {
      const id = `ap${started}`;
      const decision = await wait(sid, run, {
        type: "approval_requested",
        request: {
          id,
          session_id: sid,
          tool_name: "shell",
          summary: "ls -la",
          detail: "当前为需审批模式",
          created_at: Date.now(),
        },
      });
      ok = decision === "allow";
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
      const id = `q${started}`;
      const reply = await wait(sid, run, {
        type: "question_requested",
        request: {
          id,
          session_id: sid,
          prompt: "要继续修改文件吗？",
          options: [
            { id: "a", label: "继续修改" },
            { id: "b", label: "先不改" },
          ],
          items: [],
          deferred: false,
          awaiting_parent: false,
          created_at: Date.now(),
        },
      });
      await stream(sid, run, "text_delta", `收到：${reply ?? ""}。\n\n`);
    }
    const body = ok
      ? "## 结论\n\n目录结构清晰，入口在 `crates/server`：\n\n```12:15:crates/server/src/lib.rs\npub fn start() {}\n```\n\n- 共 4 个包\n- **没有**循环依赖"
      : "好的，已跳过该命令，**没有执行任何操作**。";
    await stream(sid, run, "text_delta", body);
    finish(sid, run, turnId, started);
  }

  function finish(sid: string, run: Run, turnId: string, started: number) {
    runs.delete(sid);
    const s = find(sid);
    const used = (s?.context_used ?? 0) + 2600;
    push(sid, { type: "context_updated", used, limit: s?.context_limit ?? 0 });
    push(sid, {
      type: "turn_finished",
      turn_id: turnId,
      ok: !run.stopped,
      interrupted: run.stopped,
      error: null,
      duration_ms: Date.now() - started,
      wait_ms: 0,
      model: s ? [s.model, s.effort, s.fast ? "fast" : null].filter(Boolean).join(" · ") : null,
      provider: s?.provider ?? null,
      usage: {
        input_tokens: 3200,
        output_tokens: 420,
        total_tokens: 3620,
        cache_read_tokens: 2400,
        cache_creation_tokens: 0,
      },
    });
    patch(sid, { status: "idle", context_used: used, unread: !run.stopped && !s?.parent_id });
    const next = run.promoted ?? (run.stopped ? undefined : queues.get(sid)?.shift());
    if (next) {
      if (!run.promoted) {
        push(sid, { type: "queue_updated", queue: [...(queues.get(sid) ?? [])] });
      }
      startTurn(sid, next.text, next.images);
    }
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
    const list = queues.get(sid) ?? [];
    queues.set(sid, [...list, item]);
    push(sid, { type: "queue_updated", queue: [...(queues.get(sid) ?? [])] });
    return { type: "message_accepted", queued: true, queue_id: item.id };
  }

  function stop(sid: string): boolean {
    const run = runs.get(sid);
    if (!run) return false;
    run.stopped = true;
    run.resolve?.(null);
    return true;
  }

  function answer(command: Command): Reply {
    switch (command.type) {
      case "list_providers":
        return { type: "providers", providers: PROVIDERS };
      case "list_sessions":
        return { type: "sessions", sessions: sessions.map((s) => ({ ...s })) };
      case "get_session": {
        const s = find(command.session_id);
        if (!s) throw mockError("not_found");
        const before = command.before_seq;
        const limit = command.limit ?? 300;
        const matched = history.filter(
          (e) => e.session_id === s.id && (before === null || e.seq < before),
        );
        const hasMore = matched.length > limit;
        const events = hasMore ? matched.slice(-limit) : matched;
        return {
          type: "session_detail",
          session: { ...s },
          events,
          has_more: hasMore,
          queue: [...(queues.get(s.id) ?? [])],
          pending_approvals: [],
          pending_questions: [],
          collab: before === null && !s.parent_id ? collab.listChildren(s.id) : [],
        };
      }
      case "create_session": {
        const info = PROVIDERS.find((p) => p.kind === command.provider);
        const model = command.model ?? info?.default_model ?? "default";
        const s = makeSession({
          id: `s${Date.now()}`,
          title: "",
          provider: command.provider,
          model,
          effort: command.effort,
          fast: command.fast,
          thinking: command.thinking,
          context_tier: command.context_tier ?? null,
          cwd: command.cwd,
          permission: command.permission ?? "auto",
          updated_at: Date.now(),
          created_at: Date.now(),
        });
        sessions.unshift(s);
        push(s.id, { type: "session_updated", session: { ...s } });
        return { type: "session", ...s };
      }
      case "switch_session_agent": {
        const s = find(command.session_id);
        if (!s) throw mockError("not_found");
        const info = PROVIDERS.find((p) => p.kind === command.provider);
        const saved = s.agent_profiles?.find((profile) => profile.provider === command.provider);
        const model = command.model ?? saved?.model ?? info?.default_model ?? "default";
        const fromProvider = s.provider;
        patch(s.id, {
          provider: command.provider,
          model,
          effort: command.effort,
          fast: command.fast,
          thinking: command.thinking,
          context_tier: command.context_tier ?? null,
          agent_profiles: [
            ...(s.agent_profiles ?? []).filter((profile) => profile.provider !== fromProvider),
            {
              provider: fromProvider,
              model: s.model,
              effort: s.effort,
              fast: s.fast,
              thinking: s.thinking,
              context_tier: s.context_tier,
              external_id: s.external_id,
              through_seq: 0,
            },
          ],
          external_id: saved?.external_id ?? null,
          context_used: null,
          context_limit: 0,
          status: "idle",
        });
        push(s.id, {
          type: "agent_switched",
          from_provider: fromProvider,
          to_provider: command.provider,
          to_model: model,
          handoff_path: null,
          resumed: Boolean(saved?.external_id),
        });
        return { type: "session", ...s };
      }
      case "send_message":
        return send(command.session_id, command.text, command.images, command.steer);
      case "promote_queued_message": {
        const list = queues.get(command.session_id) ?? [];
        const idx = list.findIndex((q) => q.id === command.queue_id);
        if (idx < 0) throw mockError("not_found");
        const [item] = list.splice(idx, 1);
        if (!item) throw mockError("not_found");
        queues.set(command.session_id, list);
        push(command.session_id, { type: "queue_updated", queue: [...list] });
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
        const list = prev.filter((q) => q.id !== command.queue_id);
        if (list.length === prev.length) throw mockError("not_found");
        queues.set(command.session_id, list);
        push(command.session_id, { type: "queue_updated", queue: [...list] });
        return { type: "ok" };
      }
      case "respond_approval":
      case "respond_question": {
        const isAppr = command.type === "respond_approval";
        push(
          command.session_id,
          isAppr
            ? {
                type: "approval_resolved",
                approval_id: command.approval_id,
                decision: command.decision,
                resolved_by: "human",
              }
            : {
                type: "question_resolved",
                question_id: command.question_id,
                answer: command.answer,
                resolved_by: "human",
              },
        );
        runs.get(command.session_id)?.resolve?.(isAppr ? command.decision : command.answer);
        return { type: "ok" };
      }
      case "set_session_model": {
        const cur = find(command.session_id);
        const fast = command.fast ?? cur?.fast ?? false;
        const thinking = command.thinking ?? (cur?.model === command.model ? cur.thinking : false);
        const context_tier =
          command.context_tier !== undefined
            ? command.context_tier || null
            : cur?.model === command.model
              ? cur.context_tier
              : null;
        patch(command.session_id, {
          model: command.model,
          effort: command.effort,
          fast,
          thinking,
          context_tier,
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
          push(command.session_id, { type: "session_updated", session: { ...s } });
        }
        return { type: "ok" };
      }
      case "mark_session_read": {
        const s = find(command.session_id);
        if (!s) throw mockError("not_found");
        if (s.unread) {
          s.unread = false;
          push(command.session_id, { type: "session_updated", session: { ...s } });
        }
        return { type: "session", ...s };
      }
      case "compact_session": {
        const sid = command.session_id;
        const turnId = `k${Date.now()}`;
        const used = Math.round((find(sid)?.context_used ?? 0) * 0.2);
        push(sid, { type: "turn_started", turn_id: turnId, kind: "compact" });
        push(sid, { type: "context_updated", used, limit: find(sid)?.context_limit ?? 0 });
        push(sid, {
          type: "turn_finished",
          turn_id: turnId,
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 900,
          wait_ms: 0,
          model: null,
          provider: find(sid)?.provider ?? null,
          usage: null,
        });
        patch(sid, { context_used: used });
        return { type: "ok" };
      }
      case "list_processes":
        return {
          type: "processes",
          processes: sessions
            .filter((s) => s.process_alive)
            .map((s, idx) => ({
              session_id: s.id,
              session_title: s.title,
              provider: s.provider,
              model: s.model,
              status: s.status,
              pid: 42000 + idx,
              memory_bytes: 128 * 1024 * 1024,
              last_active_at: s.updated_at,
              started_at: s.updated_at - 60_000,
            })),
        };
      case "wake_session": {
        const s = find(command.session_id);
        if (!s) return { type: "ok" };
        patch(s.id, { process_alive: true });
        return { type: "session", ...s };
      }
      case "sleep_session": {
        const s = find(command.session_id);
        if (!s) return { type: "ok" };
        patch(s.id, { process_alive: false });
        return { type: "session", ...s };
      }
      case "list_dirs": {
        const current = command.path || HOME;
        const parent = current === HOME ? null : current.slice(0, current.lastIndexOf("/")) || null;
        return {
          type: "dirs",
          current,
          parent,
          entries: DIRS[current] ?? [],
          selection_error: current === HOME ? "主目录包含 Hub 数据目录" : undefined,
        };
      }
      case "list_external_mcps":
        return { type: "external_mcps", servers: externalMcps };
      case "save_external_mcp": {
        const clean = command.server.name.trim();
        const lower = clean.toLowerCase();
        if (
          !clean ||
          lower === "mesh_team" ||
          lower.startsWith("mesh_team_") ||
          lower.startsWith("mesh_team-")
        ) {
          throw mockError("invalid_input", "mesh_team 为内置总控保留名称");
        }
        externalMcps = [
          ...externalMcps.filter((m) => m.name !== clean),
          { ...command.server, name: clean },
        ].sort((a, b) => a.name.localeCompare(b.name));
        push(null, { type: "hub_invalidated", scope: "mcps" });
        return { type: "external_mcps", servers: externalMcps };
      }
      case "delete_external_mcp": {
        const existed = externalMcps.some((m) => m.name === command.name);
        if (!existed) throw mockError("not_found");
        externalMcps = externalMcps.filter((m) => m.name !== command.name);
        push(null, { type: "hub_invalidated", scope: "mcps" });
        return { type: "external_mcps", servers: externalMcps };
      }
      default:
        return collab.answer(command) ?? workspaceAnswer(command) ?? { type: "ok" };
    }
  }

  let mockUpdateConfig = {
    mode: "auto" as "auto" | "direct" | "custom",
    customUrl: "",
    autoCheck: true,
    builtinMirrors: ["https://ghfast.top/", "https://gh-proxy.org/"],
  };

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
    async removeHub(hubId) {
      connected = false;
      hub.removeHub(hubId);
    },
    updateHubNetwork: async (hubId, patch) => hub.updateHubNetwork(hubId, patch),
    async connect() {
      connected = true;
      emit({ kind: "state_changed", hubId: HUB, connection: state() });
    },
    async disconnect() {
      connected = false;
      emit({ kind: "state_changed", hubId: HUB, connection: state() });
    },
    getHubState: async () => state(),
    async invoke(_hubId, command) {
      if (state().state !== "connected") throw mockError("disconnected");
      return hub.answer(command) ?? answer(command);
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    onBackRequest: () => () => undefined,
    onHostResume(handler) {
      const onVisible = () => {
        if (document.visibilityState !== "hidden") handler();
      };
      document.addEventListener("visibilitychange", onVisible);
      return () => document.removeEventListener("visibilitychange", onVisible);
    },
    localHubStatus: async () => hub.localHubStatus(),
    startLocalHub: async () => hub.startLocalHub(),
    notify: async () => undefined,
    takePendingNotification: async () => null,
    syncNotifyPrefs: async () => undefined,
    isIgnoringBatteryOptimizations: async () => true,
    requestIgnoreBatteryOptimizations: async () => undefined,
    requestCamera: async () => true,
    openExternal: async (url) => {
      window.open(url, "_blank", "noopener,noreferrer");
    },
    getUpdateState: async () => ({ status: "idle", current: "0.1.0" }),
    checkUpdate: async () => ({ status: "up_to_date", current: "0.1.0" }),
    installUpdate: async () => undefined,
    getUpdateConfig: async () => mockUpdateConfig,
    setUpdateConfig: async (input) => {
      mockUpdateConfig = { ...mockUpdateConfig, ...input };
      return mockUpdateConfig;
    },
  };
}
