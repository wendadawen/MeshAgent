// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type {
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
} from "../bridge/interface";
import type { Command, EventEnvelope, HubScope, Reply } from "../protocol";
import { dispatchBack } from "./back";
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
/** 单调递增的 Hub 切换代际号：切 Hub 或移除 Hub 时立即递增，系统性作废所有在途旧回包。 */
let hubEpoch = 0;
/** 复用单个 AudioContext 实例，避免自动播放受限时反复创建泄露原生音频线程。 */
let sharedAudioCtx: AudioContext | null = null;
/** 切 Hub 时同步清空 16ms 事件批处理队列，杜绝旧定时器误丢新 Hub 事件。 */
let clearPendingBatch: () => void = () => undefined;

export function currentHubEpoch(): number {
  return hubEpoch;
}

export function isHubEpoch(epoch: number): boolean {
  return epoch === hubEpoch;
}

function advanceHubEpoch(): number {
  hubEpoch += 1;
  clearPendingBatch();
  return hubEpoch;
}

export function capabilities() {
  return (
    bridge?.capabilities ?? {
      platform: "web" as const,
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    }
  );
}

/** 查询宿主是否已豁免系统电池优化（不支持平台默认 true）。 */
export function isIgnoringBatteryOptimizations(): Promise<boolean> {
  return bridge ? bridge.isIgnoringBatteryOptimizations() : Promise.resolve(true);
}

/** 引导用户跳转系统设置放行后台保活。 */
export function requestIgnoreBatteryOptimizations(): Promise<void> {
  return bridge ? bridge.requestIgnoreBatteryOptimizations() : Promise.resolve();
}

/** 订阅宿主切回前台事件（用于从系统设置返回后刷新权限/保活状态）。 */
export function subscribeHostResume(handler: () => void): () => void {
  return bridge ? bridge.onHostResume(handler) : () => undefined;
}

/** 同步当前 Hub 名称到标题与已保存 Hub 列表，避免改名后侧栏/设置列表仍残留旧名。 */
export function applyHubName(hubId: string | null, name: string) {
  const clean = name.trim();
  if (!clean) return;
  useMesh.setState((s) => ({
    hubName: s.hubId === hubId ? clean : s.hubName,
    hubs: hubId
      ? s.hubs.map((item) =>
          item.hubId === hubId && item.name !== clean ? { ...item, name: clean } : item,
        )
      : s.hubs,
  }));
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
  clearPendingBatch = () => {
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
    pending.length = 0;
  };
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
      const epoch = hubEpoch;
      timer = window.setTimeout(() => {
        timer = 0;
        const batch = pending.splice(0);
        if (!isHubEpoch(epoch)) return;
        const scopes = new Set<HubScope>();
        const prevAlive = new Map<string, boolean>();
        if (useMesh.getState().settingsPage === "processes") {
          for (const s of useMesh.getState().sessions) prevAlive.set(s.id, s.process_alive);
        }
        let processChanged = false;
        for (const env of batch) {
          if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
          if (env.event.type === "session_updated" && prevAlive.size > 0) {
            const wasAlive = prevAlive.get(env.event.session.id) ?? false;
            if (wasAlive !== env.event.session.process_alive) processChanged = true;
          }
        }
        announce(ingest(batch));
        if (scopes.size > 0) void syncHubScopes(scopes, epoch);
        if (processChanged && useMesh.getState().settingsPage === "processes") {
          void syncProcessesQuiet(epoch);
        }
      }, BATCH_MS);
    }
  });
  const offBack = b.onBackRequest(dispatchBack);
  const offResume = b.onHostResume(() => {
    if (gen !== generation) return;
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    const shouldReconnect =
      connection.state === "reconnecting" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldReconnect) {
      void b.connect(hubId).catch(() => undefined);
    }
  });
  const pushNotifyPrefs = () => {
    const { done, failed, approval } = usePrefs.getState().notify;
    void b.syncNotifyPrefs({ done, failed, approval }).catch(() => undefined);
  };
  pushNotifyPrefs();
  const offPrefs = usePrefs.subscribe((state, prev) => {
    if (state.notify !== prev.notify) pushNotifyPrefs();
  });
  void bootstrap(b, gen);
  void initUpdater(b);
  return () => {
    offPrefs();
    offBack();
    offResume();
    off();
    clearPendingBatch();
    clearPendingBatch = () => undefined;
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

/** 清空归属当前 Hub 的状态（切换或移除当前 Hub 时调用，避免残留旧 Hub 数据、浮层与工作区白屏）。 */
function clearHubState() {
  loadingBuffers.clear();
  useMesh.setState((s) => ({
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
    lightbox: null,
    settingsPage: null,
    dialog: s.dialog?.kind === "addHub" ? s.dialog : null,
    narrowView: s.narrowView === "panel" ? "list" : s.narrowView,
  }));
}

/** 选中并连接指定 Hub（在首个 await 前同步递增代际号与切换上下文，杜绝连切 Hub 竞态串台）。 */
export async function connectHub(hubId: string) {
  const b = requireBridge();
  const prevHubId = useMesh.getState().hubId;
  const entry = useMesh.getState().hubs.find((hub) => hub.hubId === hubId);
  const epoch = advanceHubEpoch();
  if (prevHubId && prevHubId !== hubId) {
    clearHubState();
  }
  usePrefs.getState().set({ lastHubId: hubId });
  useMesh.setState({
    hubId,
    hubName: entry?.name ?? "Hub",
    connection: { state: "connecting" },
  });
  if (prevHubId && prevHubId !== hubId) {
    await b.disconnect(prevHubId).catch(() => {});
    if (!isHubEpoch(epoch)) return;
  }
  await b.connect(hubId);
  if (!isHubEpoch(epoch)) return;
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

/** 用配对码添加或重新配对 Hub：无当前 Hub 或重配当前 Hub（如被踢后重连）时立即用新凭证连接。 */
export async function pairHub(code: string): Promise<HubEntry> {
  const b = requireBridge();
  const entry = await b.pairHub(code);
  useMesh.setState({ hubs: await b.listHubs() });
  const currentHubId = useMesh.getState().hubId;
  if (!currentHubId || currentHubId === entry.hubId) {
    await connectHub(entry.hubId);
  }
  return entry;
}

export async function removeHub(hubId: string) {
  const b = requireBridge();
  const wasCurrent = useMesh.getState().hubId === hubId;
  const epoch = wasCurrent ? advanceHubEpoch() : currentHubEpoch();
  if (wasCurrent) {
    clearHubState();
    useMesh.setState({
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
    });
  }
  await b.removeHub(hubId);
  const hubs = await b.listHubs();
  useMesh.setState({ hubs });
  if (hubs.length === 0) {
    usePrefs.getState().set({ lastHubId: null });
  }
  if (wasCurrent && isHubEpoch(epoch) && hubs[0]) {
    await connectHub(hubs[0].hubId);
  }
}

/** 按本 Link 的通知开关决定是否弹系统通知、应用内提示与提示音。 */
function announce(alerts: Alert[]) {
  // 移动端由 Rust 原生层直接消费连接事件并发送系统通知，前端仅保留应用内 Toast 与提示音避免重复弹出。
  const native =
    bridge?.capabilities.canNativeNotify && !bridge.capabilities.nativeBackgroundNotify
      ? bridge
      : null;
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

/** 用浏览器内置 Web Audio 播放轻柔提示音，复用单实例避免自动播放受限时泄漏音频线程。 */
function playChime() {
  try {
    const AudioCtx = window.AudioContext;
    if (!AudioCtx) return;
    if (!sharedAudioCtx || sharedAudioCtx.state === "closed") {
      sharedAudioCtx = new AudioCtx();
    }
    const ctx = sharedAudioCtx;
    if (ctx.state === "suspended") {
      void ctx.resume().catch(() => undefined);
    }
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
  const lastSeq = useMesh.getState().lastSeq;
  // Hub 重建库导致服务端序号倒退时，清空旧时间线并重置游标，防止新事件被旧 seq 拦截。
  if (lastSeq > 0 && next.latestSeq < lastSeq) {
    loadingBuffers.clear();
    useMesh.setState({ timelines: {}, lastSeq: next.latestSeq });
  } else {
    useMesh.setState({ lastSeq: Math.max(lastSeq, next.latestSeq) });
  }
  if (prev === "reconnecting" && lastSeq > 0 && next.latestSeq >= lastSeq) {
    const missed = Math.max(0, next.latestSeq - lastSeq);
    toast(missed > 0 ? `已重连，补齐 ${missed} 条事件` : "已重连", "check");
  }
  if (prev !== "connected") {
    // 仅在刚建立连接时用握手名初始化并同步本地列表，避免每轮心跳覆盖改名后的状态。
    applyHubName(useMesh.getState().hubId, next.server.name);
    void refreshHub();
  }
}

/** 收到 Hub 控制面变更广播后按域轻量同步，并按代际号防串台。 */
async function syncHubScopes(scopes: Set<HubScope>, epoch: number) {
  const tasks: Promise<unknown>[] = [];
  if (scopes.has("links")) {
    tasks.push(
      invoke({ type: "current_link" }).then(async (reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "link") return;
        const { type: _, ...currentLink } = reply;
        useMesh.setState({ currentLink });
        if (currentLink.level === "admin") {
          const linksReply = await invoke({ type: "list_links" });
          if (isHubEpoch(epoch) && linksReply.type === "links") {
            useMesh.setState({ links: linksReply.links });
          }
        } else {
          useMesh.setState({ links: [] });
        }
      }),
    );
  }
  if (scopes.has("settings")) {
    tasks.push(
      invoke({ type: "get_hub_settings" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "hub_settings") return;
        applyHubName(useMesh.getState().hubId, reply.name);
        useMesh.setState({
          idleMinutes: reply.idle_minutes,
          enabledModels: reply.enabled_models,
          relayUrl: reply.relay_url ?? null,
          proxies: reply.proxies ?? [],
        });
      }),
    );
  }
  if (scopes.has("accounts")) {
    tasks.push(
      invoke({ type: "list_accounts" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "accounts") return;
        useMesh.setState({ accounts: reply.accounts });
      }),
    );
  }
  if (scopes.has("providers")) {
    tasks.push(
      invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "providers") return;
        useMesh.setState({ providers: reply.providers });
      }),
    );
  }
  await Promise.allSettled(tasks);
}

async function syncProcessesQuiet(epoch: number) {
  try {
    const reply = await invoke({ type: "list_processes" });
    if (isHubEpoch(epoch) && reply.type === "processes") {
      useMesh.setState({ processes: reply.processes });
    }
  } catch {
    // 静默跟随刷新失败不打断界面
  }
}

/**
 * 连上 Hub 后拉取会话、厂商、Hub 设置与本 Link 身份。各项到了就各自生效，互不等待：
 * 厂商检测要跑各家 CLI 列模型，可能要几秒。全部写入均校验 Hub 代际号，杜绝切 Hub 串台。
 */
async function refreshHub() {
  const epoch = currentHubEpoch();
  const results = await Promise.allSettled([
    invoke({ type: "list_sessions", include_archived: true, query: null }).then((reply) => {
      if (!isHubEpoch(epoch) || reply.type !== "sessions") return;
      const sessions = sortSessions(reply.sessions);
      useMesh.setState((s) => {
        const keepActive = s.activeId && sessions.some((x) => x.id === s.activeId);
        return {
          sessions,
          activeId: keepActive ? s.activeId : (sessions.find((x) => !x.archived)?.id ?? null),
        };
      });
    }),
    invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "providers") {
        useMesh.setState({ providers: reply.providers });
      }
    }),
    invoke({ type: "get_hub_settings" }).then((reply) => {
      if (!isHubEpoch(epoch) || reply.type !== "hub_settings") return;
      applyHubName(useMesh.getState().hubId, reply.name);
      useMesh.setState({
        idleMinutes: reply.idle_minutes,
        enabledModels: reply.enabled_models,
        relayUrl: reply.relay_url ?? null,
        proxies: reply.proxies ?? [],
      });
    }),
    invoke({ type: "list_accounts" }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "accounts") {
        useMesh.setState({ accounts: reply.accounts });
      }
    }),
    invoke({ type: "current_link" }).then(async (reply) => {
      if (!isHubEpoch(epoch) || reply.type !== "link") return;
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
      if (currentLink.level === "admin") {
        const linksReply = await invoke({ type: "list_links" });
        if (isHubEpoch(epoch) && linksReply.type === "links") {
          useMesh.setState({ links: linksReply.links });
        }
      } else {
        useMesh.setState({ links: [] });
      }
    }),
  ]);
  if (!isHubEpoch(epoch)) return;
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
