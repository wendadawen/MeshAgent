// Hub 连接：订阅通信桥、自动拉起并连接本机 Hub、连上后拉取会话与厂商、断线重连后提示补齐条数。

import type { ClientBridge, HostConnectionState } from "../bridge/interface";
import type { Command, EventEnvelope, Reply } from "../protocol";
import { ingest, sortSessions, toast, useMesh } from "./store";

const BATCH_MS = 16;
let bridge: ClientBridge | null = null;
let generation = 0;

export function messageOf(err: unknown): string {
  if (err instanceof Error && err.message) return err.message;
  if (typeof err === "string" && err) return err;
  return "操作失败";
}

export function hasBridge(): boolean {
  return bridge !== null;
}

export function capabilities() {
  return bridge?.capabilities ?? { canManageLocalDaemon: false, canNativeNotify: false };
}

/** 发送指令到当前 Hub；未连接时直接报错。 */
export async function invoke(command: Command): Promise<Reply> {
  const b = bridge;
  if (!b) throw new Error("通信桥未就绪");
  return b.invoke(useMesh.getState().hostId, command);
}

/** 启动连接，返回停止函数（重复启动时旧的一次自动作废）。 */
export function startLink(b: ClientBridge): () => void {
  bridge = b;
  const gen = (generation += 1);
  const pending: EventEnvelope[] = [];
  let timer = 0;
  const off = b.subscribe((event) => {
    if (gen !== generation || event.hostId !== useMesh.getState().hostId) return;
    if (event.kind === "state_changed") {
      onConnection(event.connection);
      return;
    }
    pending.push(event.envelope);
    if (!timer) {
      timer = window.setTimeout(() => {
        timer = 0;
        ingest(pending.splice(0));
      }, BATCH_MS);
    }
  });
  void bootstrap(b, gen);
  return () => {
    off();
    if (timer) window.clearTimeout(timer);
    if (gen === generation) generation += 1;
  };
}

async function bootstrap(b: ClientBridge, gen: number) {
  try {
    const status = await b.localDaemonStatus();
    if (gen !== generation) return;
    useMesh.setState({ daemon: status });
    if (status.supported) {
      await connectLocal(b, gen);
    } else if (status.running && status.wsUrl) {
      const hostId = useMesh.getState().hostId;
      await b.connect({ hostId, name: status.nodeName ?? "本机 Hub", lanUrls: [status.wsUrl] });
      if (gen === generation) onConnection(await b.getHostState(hostId));
    }
  } catch (err) {
    if (gen === generation) toast(messageOf(err), "alert");
  }
}

/** 拉起（或复用）本机 Hub 服务并连接。 */
export async function connectLocal(b: ClientBridge = requireBridge(), gen = generation) {
  useMesh.setState({ daemonBusy: true });
  try {
    const target = await b.startLocalDaemon();
    if (gen !== generation) return;
    useMesh.setState({ hostId: target.hostId });
    await b.connect(target);
    const [status, state] = await Promise.all([b.localDaemonStatus(), b.getHostState(target.hostId)]);
    if (gen !== generation) return;
    useMesh.setState({ daemon: status });
    onConnection(state);
  } finally {
    useMesh.setState({ daemonBusy: false });
  }
}

export async function stopLocal() {
  const b = requireBridge();
  useMesh.setState({ daemonBusy: true });
  try {
    await b.stopLocalDaemon();
    useMesh.setState({ daemon: await b.localDaemonStatus(), connection: { state: "disconnected" } });
  } finally {
    useMesh.setState({ daemonBusy: false });
  }
}

function requireBridge(): ClientBridge {
  if (!bridge) throw new Error("通信桥未就绪");
  return bridge;
}

function onConnection(next: HostConnectionState) {
  const prev = useMesh.getState().connection.state;
  useMesh.setState({ connection: next });
  if (next.state !== "connected") return;
  useMesh.setState({ hubName: next.server.name });
  if (prev === "reconnecting") {
    const missed = Math.max(0, next.latestSeq - useMesh.getState().lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected") void refreshHub();
}

/** 连上 Hub 后拉取会话列表、厂商信息与 Hub 设置。 */
async function refreshHub() {
  try {
    const [list, prov, settings] = await Promise.all([
      invoke({ type: "list_sessions", include_archived: true, query: null }),
      invoke({ type: "list_providers" }),
      invoke({ type: "get_hub_settings" }),
    ]);
    if (settings.type === "hub_settings") useMesh.setState({ hubName: settings.name, idleMinutes: settings.idle_minutes });
    if (list.type === "sessions") {
      const sessions = sortSessions(list.sessions);
      useMesh.setState((s) => ({
        sessions,
        activeId: s.activeId ?? sessions.find((x) => !x.archived)?.id ?? null,
      }));
    }
    if (prov.type === "providers") useMesh.setState({ providers: prov.providers });
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}
