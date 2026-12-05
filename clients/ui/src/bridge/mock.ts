// 内存模拟桥：浏览器里走通流式输出、审批、排队插话、目录与会话管理。

import type { Command, DirEntryInfo, Event, EventEnvelope, ProviderInfo, QueuedMessage, Reply, Session } from "../protocol";
import type { BridgeEvent, ClientBridge, HostConnectionState, HostTarget, LocalDaemonStatus } from "./interface";

const HOST = "local";
const HOME = "/Users/me";
const ROOT = `${HOME}/code/MeshAgent`;
const GROK = [
  { id: "grok-4.7-low", label: "Grok 4.7 Low" },
  { id: "grok-4.7-medium", label: "Grok 4.7 Medium" },
  { id: "grok-4.7-high", label: "Grok 4.7 High" },
];

interface Job {
  mode: "run" | "stop" | "steer";
  steerText: string;
  decision: ((value: "allow" | "deny") => void) | null;
}

const PROVIDERS: ProviderInfo[] = [
  { kind: "cursor", label: "Cursor", available: true, version: "1.0.0", default_model: "grok-4.7-medium", models: GROK },
  { kind: "mock", label: "Mock", available: true, version: "0.1.0", default_model: "mock-echo", models: [{ id: "mock-echo", label: "模拟" }] },
];

const DIRS: Record<string, DirEntryInfo[]> = {
  [HOME]: [{ name: "code", path: `${HOME}/code`, is_dir: true }, { name: "docs", path: `${HOME}/docs`, is_dir: true }],
  [`${HOME}/code`]: [{ name: "MeshAgent", path: ROOT, is_dir: true }],
  [ROOT]: [],
  [`${HOME}/docs`]: [],
};

function makeSession(partial: Pick<Session, "id" | "title" | "provider" | "model" | "archived"> & Partial<Session>): Session {
  const now = Date.now();
  return {
    cwd: ROOT, permission: "auto", status: partial.archived ? "archived" : "idle", external_id: partial.id,
    parent_id: null, context_used: 18400, context_limit: 128000, created_at: now - 86_400_000, updated_at: now - 3_600_000, ...partial,
  };
}

export function createMockBridge(): ClientBridge {
  const listeners = new Set<(event: BridgeEvent) => void>();
  let seq = 0;
  let daemonOn = true;
  let connected = false;
  const sessions = [
    makeSession({ id: "s-arch", title: "梳理通知接入", provider: "cursor", model: "grok-4.7-medium", archived: false }),
    makeSession({ id: "s-old", title: "旧的试验对话", provider: "mock", model: "mock-echo", archived: true }),
  ];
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
  const link = (): HostConnectionState => connected
    ? { state: "connected", server: { node_id: HOST, name: "本机", version: "0.1.0", platform: "macos" }, latestSeq: seq, latencyMs: 8 }
    : { state: "disconnected" };
  const publish = () => emit({ kind: "state_changed", hostId: HOST, connection: link() });

  seed(push);

  const answer = (command: Command): Reply => {
    switch (command.type) {
      case "ping":
        return { type: "pong", server_time: Date.now() };
      case "list_providers":
        return { type: "providers", providers: PROVIDERS };
      case "list_dirs": {
        const current = command.path && command.path.length > 0 ? command.path : HOME;
        const parent = current === HOME ? null : current.slice(0, current.lastIndexOf("/")) || null;
        return { type: "dirs", current, parent, entries: DIRS[current] ?? [] };
      }
      case "list_sessions":
        return { type: "sessions", sessions: filterSessions(sessions, command.include_archived, command.query) };
      case "get_session": {
        const current = find(command.session_id);
        if (!current) return { type: "ok" };
        return { type: "session_detail", session: { ...current }, events: history.filter((item) => item.session_id === command.session_id), queue: [...(queues.get(command.session_id) ?? [])], pending_approvals: [] };
      }
      case "create_session":
        return { type: "session", ...addSession(command.title?.trim() || "新会话", command.provider, command.model, command.cwd, command.permission ?? "auto", null) };
      case "send_message":
        return send(command.session_id, command.text, command.steer);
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
        push(command.session_id, { type: "approval_resolved", approval_id: command.approval_id, decision: command.decision });
        const job = jobs.get(command.session_id);
        job?.decision?.(command.decision);
        if (job) job.decision = null;
        return { type: "ok" };
      }
      case "set_session_model":
        patch(command.session_id, { model: command.model });
        return { type: "ok" };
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
      case "list_slash_commands":
        return { type: "slash_commands", commands: [{ name: "compact", description: "压缩上下文" }, { name: "model", description: "切换模型" }] };
      case "list_terminal_sessions":
        return { type: "terminal_sessions", candidates: [{ external_id: `${command.provider}-term-1`, provider: command.provider, cwd: ROOT, title: "终端里的架构讨论", updated_at: Date.now() - 7_200_000 }] };
      case "import_terminal_session": {
        const created = addSession(command.title?.trim() || "终端导入", command.provider, null, command.cwd, "auto", command.external_id);
        push(created.id, { type: "user_message", text: "（从本机终端导入）" });
        return { type: "session", ...created };
      }
      case "get_resume_command":
        return { type: "resume_command", command: `agent --resume ${find(command.session_id)?.external_id ?? command.session_id}` };
      default:
        return { type: "ok" };
    }
  };

  function addSession(title: string, provider: Session["provider"], model: string | null, cwd: string, permission: Session["permission"], externalId: string | null) {
    const info = PROVIDERS.find((item) => item.kind === provider);
    const created = makeSession({
      id: `s-${Date.now()}`, title, provider, model: model ?? info?.default_model ?? "grok-4.7-medium", archived: false,
      cwd, permission, external_id: externalId, context_used: externalId ? 4096 : 0,
    });
    sessions.unshift(created);
    push(created.id, { type: "session_updated", session: { ...created } });
    return created;
  }

  function send(sessionId: string, text: string, steer: boolean): Reply {
    const current = find(sessionId);
    if (!current) return { type: "ok" };
    const busy = current.status === "running" || current.status === "waiting_approval";
    if (busy && !steer) {
      const item = { id: `q-${Date.now()}`, text, queued_at: Date.now() };
      const list = [...(queues.get(sessionId) ?? []), item];
      queues.set(sessionId, list);
      push(sessionId, { type: "queue_updated", queue: list });
      return { type: "message_accepted", queued: true, queue_id: item.id };
    }
    push(sessionId, { type: "user_message", text });
    if (busy && steer) {
      const job = jobOf(sessionId);
      job.mode = "steer";
      job.steerText = text;
      job.decision?.("deny");
      job.decision = null;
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
      const outcome = await oneTurn(sessionId, next);
      const job = jobOf(sessionId);
      if (outcome === "stop") break;
      if (outcome === "steer") { next = job.steerText; job.mode = "run"; continue; }
      const list = [...(queues.get(sessionId) ?? [])];
      const item = list.shift();
      queues.set(sessionId, list);
      push(sessionId, { type: "queue_updated", queue: list });
      if (!item) break;
      push(sessionId, { type: "user_message", text: item.text });
      next = item.text;
    }
    if (find(sessionId)?.status !== "archived") patch(sessionId, { status: "idle" });
  }

  async function oneTurn(sessionId: string, text: string): Promise<"ok" | "stop" | "steer"> {
    const job = jobOf(sessionId);
    const turnId = `t-${Date.now()}`;
    const ask = text.includes("审批");
    job.mode = "run";
    patch(sessionId, { status: "running" });
    push(sessionId, { type: "turn_started", turn_id: turnId });
    await stream(sessionId, "thinking_delta", ask ? "这条操作会改环境，先等你点头。" : "先看约束，再给一段能直接用的写法。");
    if (jobOf(sessionId).mode === "run") await speak(sessionId, turnId, text, ask, job);
    const mode = jobOf(sessionId).mode;
    push(sessionId, { type: "turn_finished", turn_id: turnId, ok: mode !== "stop", error: mode === "stop" ? "已打断" : null });
    const current = find(sessionId);
    if (current) patch(sessionId, { context_used: Math.min((current.context_used ?? 0) + text.length * 4, current.context_limit ?? 128000) });
    if (mode === "stop") return "stop";
    if (mode === "steer") return "steer";
    return "ok";
  }

  async function speak(sessionId: string, turnId: string, text: string, ask: boolean, job: Job) {
    const callId = `${turnId}-tool`;
    push(sessionId, { type: "tool_started", call_id: callId, name: ask ? "shell" : "read_file", input_summary: ask ? text : "src/lib.ts" });
    if (!ask) {
      push(sessionId, { type: "tool_finished", call_id: callId, ok: true, output_summary: "已读取" });
      await stream(sessionId, "text_delta", "可以这样落：\n\n```ts\nexport const ready = true;\n```\n\n- 保持单向依赖\n- **界面**只通过桥通信");
      return;
    }
    push(sessionId, { type: "approval_requested", request: { id: callId, session_id: sessionId, tool_name: "shell", summary: text, detail: null, created_at: Date.now() } });
    patch(sessionId, { status: "waiting_approval" });
    const decision = await new Promise<"allow" | "deny">((resolve) => { job.decision = resolve; });
    job.decision = null;
    if (job.mode !== "run") {
      push(sessionId, { type: "approval_resolved", approval_id: callId, decision: "deny" });
      return;
    }
    const allow = decision === "allow";
    push(sessionId, { type: "tool_finished", call_id: callId, ok: allow, output_summary: allow ? "已执行" : "已拒绝" });
    patch(sessionId, { status: "running" });
    await stream(sessionId, "text_delta", allow ? "已按批准继续。\n\n```sh\necho ok\n```" : "已拒绝，未继续执行。");
  }

  async function stream(sessionId: string, kind: "thinking_delta" | "text_delta", text: string) {
    for (let index = 0; index < text.length; index += 2) {
      if (jobOf(sessionId).mode !== "run") return;
      push(sessionId, { type: kind, text: text.slice(index, index + 2) });
      await new Promise<void>((resolve) => setTimeout(resolve, 90));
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
        ? { supported: true, running: true, wsUrl: "ws://127.0.0.1:39771/ws", nodeName: "本机" }
        : { supported: true, running: false, wsUrl: null, nodeName: null };
    },
    async startLocalDaemon() {
      daemonOn = true;
      return { hostId: HOST, name: "本机", lanUrls: ["ws://127.0.0.1:39771/ws"], token: "mock-token" };
    },
    async stopLocalDaemon() { daemonOn = false; connected = false; publish(); },
  };
}

function filterSessions(sessions: Session[], includeArchived: boolean, query: string | null): Session[] {
  const needle = (query ?? "").trim().toLowerCase();
  return sessions.filter((item) => (includeArchived || !item.archived) && (needle.length === 0 || `${item.title} ${item.model} ${item.cwd}`.toLowerCase().includes(needle)));
}

function seed(push: (sessionId: string | null, event: Event) => void) {
  const id = "s-arch";
  const events: Event[] = [
    { type: "user_message", text: "通知该怎么接到系统？" },
    { type: "turn_started", turn_id: "t-seed" },
    { type: "thinking_delta", text: "走系统通知，文案保持一句，别卡住界面。" },
    { type: "tool_started", call_id: "c-seed", name: "read_file", input_summary: "notify.rs" },
    { type: "tool_finished", call_id: "c-seed", ok: true, output_summary: "已读" },
    { type: "text_delta", text: "用系统通知即可。\n\n```ts\nnotify(title, body)\n```\n\n- 转义引号\n- **不要**阻塞主线程" },
    { type: "turn_finished", turn_id: "t-seed", ok: true, error: null },
  ];
  for (const event of events) push(id, event);
}
