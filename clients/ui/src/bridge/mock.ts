// 内存模拟桥：供纯浏览器 `npm run dev` 秒级预览全套 4 家 Agent 交互。

import type {
  Command,
  DeviceInfo,
  Event,
  EventEnvelope,
  ImageAttachment,
  QueuedMessage,
  Reply,
  Session,
} from "../protocol";
import type { BridgeEvent, ClientBridge, HostConnectionState, HostTarget, LocalDaemonStatus } from "./interface";
import {
  MOCK_DIRS,
  MOCK_HOME,
  MOCK_PROVIDERS,
  initialMockSessions,
  makeMockSession,
  seedMockEvents,
} from "./mockSeed";

const HOST = "local";

interface Job {
  mode: "run" | "stop" | "steer";
  steerText: string;
  decision: ((value: "allow" | "deny") => void) | null;
}

export function createMockBridge(): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  let seq = 0;
  let daemonOn = true;
  let connected = false;
  let devices: DeviceInfo[] = [
    { id: "link-mac", name: "MacBook Pro (本机)", level: "admin", paired_at: Date.now() - 86_400_000, last_seen_at: Date.now() },
  ];
  const sessions = initialMockSessions();
  const history: EventEnvelope[] = [];
  const queues = new Map<string, QueuedMessage[]>();
  const jobs = new Map<string, Job>();
  const loops = new Set<string>();
  const emit = (event: BridgeEvent) => listeners.forEach((listener) => listener(event));
  const push = (sessionId: string | null, event: Event) => {
    seq += 1;
    const envelope: EventEnvelope = { seq, ts: Date.now(), session_id: sessionId, event };
    history.push(envelope);
    emit({ kind: "envelope", hostId: HOST, envelope });
  };
  const find = (id: string) => sessions.find((item) => item.id === id);
  const patch = (id: string, partial: Partial<Session>) => {
    const current = find(id);
    if (!current) return;
    Object.assign(current, partial, { updated_at: Date.now() });
    push(id, { type: "session_updated", session: { ...current } });
  };
  const jobOf = (id: string): Job => {
    const found = jobs.get(id);
    if (found) return found;
    const created: Job = { mode: "run", steerText: "", decision: null };
    jobs.set(id, created);
    return created;
  };
  const link = (): HostConnectionState =>
    connected
      ? { state: "connected", server: { node_id: HOST, name: "MacBook Pro", version: "0.1.0", platform: "macos" }, latestSeq: seq, latencyMs: 6 }
      : { state: "disconnected" };
  const publish = () => emit({ kind: "state_changed", hostId: HOST, connection: link() });

  seedMockEvents(push);

  const answer = (command: Command): Reply => {
    switch (command.type) {
      case "ping":
        return { type: "pong", server_time: Date.now() };
      case "list_providers":
        return { type: "providers", providers: MOCK_PROVIDERS };
      case "list_devices":
        return { type: "devices", devices: [...devices] };
      case "create_pairing_code":
        return { type: "pairing_code", code: `MESH-${Math.random().toString(36).slice(2, 8).toUpperCase()}`, expires_at: Date.now() + 600_000 };
      case "revoke_device":
        devices = devices.filter((d) => d.id !== command.device_id);
        return { type: "ok" };
      case "list_dirs": {
        const current = command.path && command.path.length > 0 ? command.path : MOCK_HOME;
        const parent = current === MOCK_HOME ? null : current.slice(0, current.lastIndexOf("/")) || null;
        return { type: "dirs", current, parent, entries: MOCK_DIRS[current] ?? [] };
      }
      case "list_sessions":
        return { type: "sessions", sessions: [...sessions] };
      case "get_session": {
        const current = find(command.session_id);
        if (!current) return { type: "ok" };
        return {
          type: "session_detail",
          session: { ...current },
          events: history.filter((item) => item.session_id === command.session_id),
          queue: [...(queues.get(command.session_id) ?? [])],
          pending_approvals: [],
          pending_questions: [],
        };
      }
      case "create_session": {
        const info = MOCK_PROVIDERS.find((item) => item.kind === command.provider);
        const created = makeMockSession({
          id: `s-${Date.now()}`,
          title: command.title?.trim() || "新会话",
          provider: command.provider,
          model: command.model ?? info?.default_model ?? "grok-4.7",
          effort: command.effort,
          fast: command.fast,
          cwd: command.cwd,
          permission: command.permission ?? "auto",
          archived: false,
          context_used: 0,
        });
        sessions.unshift(created);
        push(created.id, { type: "session_updated", session: { ...created } });
        return { type: "session", ...created };
      }
      case "send_message":
        return send(command.session_id, command.text, command.images ?? [], command.steer);
      case "cancel_queued_message": {
        const list = (queues.get(command.session_id) ?? []).filter((item) => item.id !== command.queue_id);
        queues.set(command.session_id, list);
        push(command.session_id, { type: "queue_updated", queue: [...list] });
        return { type: "ok" };
      }
      case "interrupt_session": {
        const job = jobs.get(command.session_id);
        if (job) { job.mode = "stop"; job.decision?.("deny"); job.decision = null; }
        return { type: "ok" };
      }
      case "respond_approval": {
        push(command.session_id, { type: "approval_resolved", approval_id: command.approval_id, decision: command.decision, resolved_by: "human" });
        const job = jobs.get(command.session_id);
        job?.decision?.(command.decision);
        if (job) job.decision = null;
        return { type: "ok" };
      }
      case "set_session_model": {
        const cur = find(command.session_id);
        patch(command.session_id, { model: command.model, effort: command.effort, fast: command.fast ?? cur?.fast ?? false });
        push(command.session_id, { type: "model_changed", model: command.model, effort: command.effort, fast: command.fast ?? false });
        return { type: "ok" };
      }
      case "set_session_permission":
        patch(command.session_id, { permission: command.permission });
        return { type: "ok" };
      case "rename_session":
        patch(command.session_id, { title: command.title });
        return { type: "ok" };
      case "archive_session":
        patch(command.session_id, { archived: command.archived, status: command.archived ? "archived" : "idle" });
        return { type: "ok" };
      case "compact_session": {
        const current = find(command.session_id);
        const used = Math.round((current?.context_used ?? 0) * 0.45);
        patch(command.session_id, { context_used: used });
        push(command.session_id, { type: "context_updated", used, limit: current?.context_limit ?? null });
        push(command.session_id, { type: "notice", title: "已压缩", body: "上下文已缩短", level: "info" });
        return { type: "ok" };
      }
      case "clear_session": {
        const current = find(command.session_id);
        patch(command.session_id, { context_used: 0, external_id: null, status: "idle" });
        push(command.session_id, { type: "context_updated", used: 0, limit: current?.context_limit ?? null });
        push(command.session_id, { type: "session_cleared" });
        return { type: "ok" };
      }
      case "list_slash_commands":
        return {
          type: "slash_commands",
          commands: [
            { name: "/compact", description: "压缩当前会话上下文" },
            { name: "/clear", description: "清空当前对话上下文" },
            { name: "/model", description: "查看或切换模型" },
            { name: "/help", description: "显示可用斜杠命令" },
          ],
        };
      default:
        return { type: "ok" };
    }
  };

  function send(sessionId: string, text: string, images: ImageAttachment[], steer: boolean): Reply {
    const current = find(sessionId);
    if (!current) return { type: "ok" };
    const busy = current.status === "running" || current.status === "waiting_approval";
    if (busy && !steer) {
      const item: QueuedMessage = { id: `q-${Date.now()}`, text, images, queued_at: Date.now() };
      const list = [...(queues.get(sessionId) ?? []), item];
      queues.set(sessionId, list);
      push(sessionId, { type: "queue_updated", queue: list });
      return { type: "message_accepted", queued: true, queue_id: item.id };
    }
    push(sessionId, { type: "user_message", text, images });
    if (busy && steer) {
      const job = jobOf(sessionId);
      job.mode = "steer";
      job.steerText = text;
      job.decision?.("deny");
      return { type: "message_accepted", queued: false, queue_id: null };
    }
    if (!loops.has(sessionId)) {
      loops.add(sessionId);
      void run(sessionId, text).finally(() => loops.delete(sessionId));
    }
    return { type: "message_accepted", queued: false, queue_id: null };
  }

  async function run(sessionId: string, first: string) {
    let next: string | null = first;
    while (next) {
      const started = Date.now();
      const job = jobOf(sessionId);
      const turnId = `t-${started}`;
      job.mode = "run";
      patch(sessionId, { status: "running" });
      push(sessionId, { type: "turn_started", turn_id: turnId });
      await stream(sessionId, "thinking_delta", "分析上下文与当前文件边界，准备执行最小改动并验证测试。");
      if (jobOf(sessionId).mode === "run") {
        const callId = `${turnId}-tool`;
        push(sessionId, { type: "tool_started", call_id: callId, name: "shell", input_summary: "cargo test --workspace" });
        await new Promise<void>((r) => setTimeout(r, 320));
        push(sessionId, { type: "tool_finished", call_id: callId, ok: true, output_summary: "test result: ok. 87 passed; 0 failed" });
        await stream(sessionId, "text_delta", "## 已完成检查\n\n核心测试全部通过。\n\n```rust\npub fn ready() -> bool {\n    true\n}\n```");
      }
      const mode = jobOf(sessionId).mode;
      const cur = find(sessionId);
      push(sessionId, {
        type: "turn_finished",
        turn_id: turnId,
        ok: mode !== "stop",
        interrupted: mode === "stop",
        error: mode === "stop" ? "已打断" : null,
        duration_ms: Date.now() - started,
        wait_ms: 0,
        model: cur ? `${cur.model}${cur.effort ? ` · ${cur.effort}` : ""}` : null,
        usage: { input_tokens: 1420, output_tokens: 186, total_tokens: 1606 },
      });
      if (mode === "stop") break;
      if (mode === "steer") { next = job.steerText; job.mode = "run"; continue; }
      const list = [...(queues.get(sessionId) ?? [])];
      const item = list.shift();
      queues.set(sessionId, list);
      push(sessionId, { type: "queue_updated", queue: list });
      if (!item) break;
      push(sessionId, { type: "user_message", text: item.text, images: item.images });
      next = item.text;
    }
    if (find(sessionId)?.status !== "archived") patch(sessionId, { status: "idle" });
  }

  async function stream(sessionId: string, kind: "thinking_delta" | "text_delta", text: string) {
    for (let i = 0; i < text.length; i += 3) {
      if (jobOf(sessionId).mode !== "run") return;
      push(sessionId, { type: kind, text: text.slice(i, i + 3) });
      await new Promise<void>((r) => setTimeout(r, 35));
    }
  }

  return {
    capabilities: { canManageLocalDaemon: true, canNativeNotify: false },
    async connect(_target: HostTarget) { connected = true; publish(); },
    async disconnect() { connected = false; publish(); },
    async getHostState() { return link(); },
    async invoke(_hostId, command) { return answer(command); },
    subscribe(listener) { listeners.add(listener); return () => listeners.delete(listener); },
    async localDaemonStatus(): Promise<LocalDaemonStatus> {
      return daemonOn
        ? { supported: true, running: true, wsUrl: "ws://127.0.0.1:39771/ws", nodeName: "MacBook Pro" }
        : { supported: true, running: false, wsUrl: null, nodeName: null };
    },
    async startLocalDaemon() {
      daemonOn = true;
      return { hostId: HOST, name: "MacBook Pro", lanUrls: ["ws://127.0.0.1:39771/ws"], token: "mock-token" };
    },
    async stopLocalDaemon() { daemonOn = false; connected = false; publish(); },
  };
}
