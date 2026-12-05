// Hub 连接：订阅通信桥、本机 Hub 已在运行时直接连接（不自动启动）、连上后拉取会话、厂商与 Hub 设置、断线时复查 Hub 是否在运行。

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
      if (status.running) await connectLocal(b, gen);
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

/** 重新查询本机 Hub 是否在运行（Hub 可能被外部结束或自行退出）。 */
async function refreshDaemon() {
  const b = bridge;
  if (!b?.capabilities.canManageLocalDaemon) return;
  try {
    useMesh.setState({ daemon: await b.localDaemonStatus() });
  } catch (err) {
    toast(messageOf(err), "alert");
  }
}

function onConnection(next: HostConnectionState) {
  const prev = useMesh.getState().connection.state;
  useMesh.setState({ connection: next });
  if (next.state !== "connected") {
    void refreshDaemon();
    return;
  }
  useMesh.setState({ hubName: next.server.name });
  const lastSeq = useMesh.getState().lastSeq;
  if (prev === "reconnecting" && lastSeq > 0) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  useMesh.setState({ lastSeq: Math.max(lastSeq, next.latestSeq) });
  if (prev !== "connected") void refreshHub();
}

/** 连上 Hub 后拉取会话、厂商与 Hub 设置；三者互不牵连，某一项失败只提示一次。 */
async function refreshHub() {
  const [list, prov, settings] = await Promise.allSettled([
    invoke({ type: "list_sessions", include_archived: true, query: null }),
    invoke({ type: "list_providers" }),
    invoke({ type: "get_hub_settings" }),
  ]);
  if (list.status === "fulfilled" && list.value.type === "sessions") {
    const sessions = sortSessions(list.value.sessions);
    useMesh.setState((s) => ({
      sessions,
      activeId: s.activeId ?? sessions.find((x) => !x.archived)?.id ?? null,
    }));
  }
  if (prov.status === "fulfilled" && prov.value.type === "providers") useMesh.setState({ providers: prov.value.providers });
  if (settings.status === "fulfilled" && settings.value.type === "hub_settings") {
    useMesh.setState({ hubName: settings.value.name, idleMinutes: settings.value.idle_minutes });
  }
  const failed = [list, prov, settings].find((r) => r.status === "rejected");
  if (failed?.status === "rejected") toast(messageOf(failed.reason), "alert");
}
