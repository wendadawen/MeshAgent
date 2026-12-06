// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type {
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
} from "../bridge/interface";
import type { Command, EventEnvelope, Reply } from "../protocol";
import { errorText, fail, reportError } from "./errors";
import { usePrefs } from "./prefs";
import { ingest, loadingBuffers, sortSessions, toast, useMesh } from "./store";
import type { Alert } from "./types";
import { initUpdater, onUpdateEvent } from "./updater";

const BATCH_MS = 16;
const ALERT_TEXT: Record<Exclude<Alert["kind"], "failed">, string> = {
  done: "已完成",
  approval: "等待审批",
  question: "等待回答",
};
let bridge: ClientBridge | null = null;
let generation = 0;

export function hasBridge(): boolean {
  return bridge !== null;
}

export function capabilities() {
  return (
    bridge?.capabilities ?? {
      canStartLocalHub: false,
      canNativeNotify: false,
      canAutoUpdate: false,
      canScanQr: false,
    }
  );
}

/** 申请摄像头权限（供扫码前向宿主请求动态权限）。 */
export function requestCamera(): Promise<boolean> {
  return bridge ? bridge.requestCamera() : Promise.resolve(true);
}

/** 使用系统默认浏览器打开外部 HTTP(S) 链接。 */
export function openExternalUrl(url: string) {
  const clean = url.trim();
  if (!/^https?:\/\//i.test(clean)) return;
  if (!bridge) {
    window.open(clean, "_blank", "noopener,noreferrer");
    return;
  }
  void bridge.openExternal(clean).catch(reportError);
}

/** 地址指向本机回环的 Hub，就是与本 Link 同机的 Hub。 */
export function isOnThisMachine(hub: HubEntry | undefined): boolean {
  return (
    hub?.lanUrls.some((url) => /^wss?:\/\/(127\.0\.0\.1|localhost|\[::1\])[:/]/.test(url)) ?? false
  );
}

function requireBridge(): ClientBridge {
  if (!bridge) throw new Error("通信桥未就绪");
  return bridge;
}

/** 发送指令到当前 Hub。 */
export async function invoke(command: Command): Promise<Reply> {
  const hubId = useMesh.getState().hubId;
  if (!hubId) throw fail("disconnected");
  return requireBridge().invoke(hubId, command);
}

/** 启动连接，返回停止函数（重复启动时旧的一次自动作废）。 */
export function startConnection(b: ClientBridge): () => void {
  bridge = b;
  const gen = (generation += 1);
  const pending: EventEnvelope[] = [];
  let timer = 0;
  const off = b.subscribe((event) => {
    if (gen !== generation) return;
    if (event.kind === "update_changed") {
      onUpdateEvent(event.update);
      return;
    }
    if (event.hubId !== useMesh.getState().hubId) return;
    if (event.kind === "state_changed") {
      onConnection(event.connection);
      return;
    }
    pending.push(event.envelope);
    if (!timer) {
      timer = window.setTimeout(() => {
        timer = 0;
        announce(ingest(pending.splice(0)));
      }, BATCH_MS);
    }
  });
  const resumeReconnect = () => {
    if (gen !== generation) return;
    if (document.visibilityState === "hidden") return;
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    const shouldReconnect =
      connection.state === "reconnecting" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldReconnect) {
      void b.connect(hubId).catch(() => undefined);
    }
  };
  document.addEventListener("visibilitychange", resumeReconnect);
  window.addEventListener("mesh-host-resume", resumeReconnect);
  void bootstrap(b, gen);
  void initUpdater(b);
  return () => {
    document.removeEventListener("visibilitychange", resumeReconnect);
    window.removeEventListener("mesh-host-resume", resumeReconnect);
    off();
    if (timer) window.clearTimeout(timer);
    if (gen === generation) generation += 1;
  };
}

async function bootstrap(b: ClientBridge, gen: number) {
  try {
    await refreshLocalHub();
    const saved = await b.listHubs();
    if (gen !== generation) return;
    const hubs = saved.length > 0 ? saved : await adoptLocalHub();
    if (gen !== generation) return;
    useMesh.setState({ hubs });
    const lastId = usePrefs.getState().lastHubId;
    const target = hubs.find((h) => h.hubId === lastId) ?? hubs[0];
    if (target) await connectHub(target.hubId);
  } catch (err) {
    if (gen === generation) reportError(err);
  }
}

/** 本 Link 还没有任何 Hub、而同机 Hub 正在等待首次配对时，用首次配对码把本 Link 配对上。 */
async function adoptLocalHub(): Promise<HubEntry[]> {
  const code = useMesh.getState().localHub.pairingCode;
  if (!code) return [];
  await requireBridge().pairHub(code);
  return requireBridge().listHubs();
}

/** 清空归属当前 Hub 的状态（切换或移除当前 Hub 时调用，避免残留旧 Hub 数据与加载缓冲）。 */
function clearHubState() {
  loadingBuffers.clear();
  useMesh.setState({
    idleMinutes: null,
    enabledModels: {},
    relayUrl: null,
    proxies: [],
    accounts: [],
    quotas: [],
    currentLink: null,
    providers: [],
    links: [],
    processes: [],
    sessions: [],
    activeId: null,
    unread: {},
    queues: {},
    runStartedAt: {},
    timelines: {},
    lastSeq: 0,
  });
}

/** 选中并连接指定 Hub（切换时先断开旧 Hub，避免残留后台连接）。 */
export async function connectHub(hubId: string) {
  const b = requireBridge();
  const prevHubId = useMesh.getState().hubId;
  const entry = useMesh.getState().hubs.find((hub) => hub.hubId === hubId);
  if (prevHubId && prevHubId !== hubId) {
    await b.disconnect(prevHubId).catch(() => {});
    clearHubState();
  }
  usePrefs.getState().set({ lastHubId: hubId });
  useMesh.setState({
    hubId,
    hubName: entry?.name ?? "Hub",
    connection: { state: "connecting" },
  });
  await b.connect(hubId);
  onConnection(await b.getHubState(hubId));
}

/** 更新单个 Hub 在本 Link 保存的网络偏好，并刷新内存中的 Hub 列表。 */
export async function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  const b = requireBridge();
  const updated = await b.updateHubNetwork(hubId, patch);
  useMesh.setState((s) => ({
    hubs: s.hubs.map((item) => (item.hubId === hubId ? updated : item)),
  }));
  return updated;
}

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则立即重连当前 Hub（不等重连退避）。 */
export async function startLocalHub() {
  useMesh.setState({ localHubBusy: true });
  try {
    await requireBridge().startLocalHub();
    await refreshLocalHub();
    const { hubs, hubId } = useMesh.getState();
    if (hubId) {
      await connectHub(hubId);
      return;
    }
    const adopted = hubs.length > 0 ? hubs : await adoptLocalHub();
    useMesh.setState({ hubs: adopted });
    if (adopted[0]) await connectHub(adopted[0].hubId);
  } finally {
    useMesh.setState({ localHubBusy: false });
  }
}

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起并重连。 */
export async function restartLocalHub() {
  const b = requireBridge();
  useMesh.setState({ localHubBusy: true });
  try {
    await invoke({ type: "stop_hub" });
    const deadline = Date.now() + 5_000;
    while (Date.now() < deadline) {
      const status = await b.localHubStatus();
      if (!status.running) break;
      await new Promise<void>((resolve) => window.setTimeout(resolve, 100));
    }
    await b.startLocalHub();
    await refreshLocalHub();
    const hubId = useMesh.getState().hubId;
    if (hubId) await connectHub(hubId);
  } finally {
    useMesh.setState({ localHubBusy: false });
  }
}

/** 用配对码添加 Hub；本 Link 还没有当前 Hub 时直接连上它。 */
export async function pairHub(code: string): Promise<HubEntry> {
  const b = requireBridge();
  const entry = await b.pairHub(code);
  useMesh.setState({ hubs: await b.listHubs() });
  if (!useMesh.getState().hubId) await connectHub(entry.hubId);
  return entry;
}

export async function removeHub(hubId: string) {
  const b = requireBridge();
  const wasCurrent = useMesh.getState().hubId === hubId;
  await b.removeHub(hubId);
  const hubs = await b.listHubs();
  useMesh.setState({ hubs });
  if (wasCurrent) {
    clearHubState();
    useMesh.setState({
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
    });
    if (hubs[0]) await connectHub(hubs[0].hubId);
  }
}

/** 按本 Link 的通知开关决定是否弹系统通知、应用内提示与提示音。 */
function announce(alerts: Alert[]) {
  const native = bridge?.capabilities.canNativeNotify ? bridge : null;
  const prefs = usePrefs.getState().notify;
  let chimed = false;
  for (const alert of alerts) {
    const enabled =
      alert.kind === "done" ? prefs.done : alert.kind === "failed" ? prefs.failed : prefs.approval;
    if (!enabled) continue;
    const text =
      alert.kind === "failed"
        ? `出错：${errorText(alert.error ?? fail("turn_failed"))}`
        : ALERT_TEXT[alert.kind];
    if (native) void native.notify(alert.title, text).catch(reportError);
    if (alert.away) toast(`「${alert.title}」${text}`, alert.kind === "done" ? "check" : "alert");
    if (prefs.sound && !chimed) {
      chimed = true;
      playChime();
    }
  }
}

/** 用浏览器内置 Web Audio 播放轻柔提示音，无需附带音频文件。 */
function playChime() {
  try {
    const AudioCtx = window.AudioContext;
    if (!AudioCtx) return;
    const ctx = new AudioCtx();
    const osc = ctx.createOscillator();
    const gain = ctx.createGain();
    osc.type = "sine";
    osc.frequency.setValueAtTime(784, ctx.currentTime);
    gain.gain.setValueAtTime(0.06, ctx.currentTime);
    gain.gain.exponentialRampToValueAtTime(0.0001, ctx.currentTime + 0.18);
    osc.connect(gain);
    gain.connect(ctx.destination);
    osc.start();
    osc.stop(ctx.currentTime + 0.18);
    osc.onended = () => {
      void ctx.close();
    };
  } catch {
    // 忽略自动播放限制或无音频输出设备
  }
}

/** 重新查询同机 Hub 是否在运行（Hub 可能被某个 Link 停止或自行退出）。 */
async function refreshLocalHub() {
  const b = bridge;
  if (b?.capabilities.canStartLocalHub) useMesh.setState({ localHub: await b.localHubStatus() });
}

function onConnection(next: HubConnectionState) {
  const prev = useMesh.getState().connection.state;
  useMesh.setState({ connection: next });
  if (next.state !== "connected") {
    refreshLocalHub().catch(reportError);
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

/**
 * 连上 Hub 后拉取会话、厂商、Hub 设置与本 Link 身份。各项到了就各自生效，互不等待：
 * 厂商检测要跑各家 CLI 列模型，可能要几秒。某一项失败只提示一次。
 */
async function refreshHub() {
  const results = await Promise.allSettled([
    invoke({ type: "list_sessions", include_archived: true, query: null }).then((reply) => {
      if (reply.type !== "sessions") return;
      const sessions = sortSessions(reply.sessions);
      useMesh.setState((s) => ({
        sessions,
        activeId: s.activeId ?? sessions.find((x) => !x.archived)?.id ?? null,
      }));
    }),
    invoke({ type: "list_providers" }).then((reply) => {
      if (reply.type === "providers") useMesh.setState({ providers: reply.providers });
    }),
    invoke({ type: "get_hub_settings" }).then((reply) => {
      if (reply.type === "hub_settings")
        useMesh.setState({
          hubName: reply.name,
          idleMinutes: reply.idle_minutes,
          enabledModels: reply.enabled_models,
          relayUrl: reply.relay_url ?? null,
          proxies: reply.proxies ?? [],
        });
    }),
    invoke({ type: "list_accounts" }).then((reply) => {
      if (reply.type === "accounts") useMesh.setState({ accounts: reply.accounts });
    }),
    invoke({ type: "current_link" }).then((reply) => {
      if (reply.type !== "link") return;
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
    }),
  ]);
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
