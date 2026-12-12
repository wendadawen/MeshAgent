// Hub 连接：连接本 Link 保存的 Hub（还没有 Hub 时用同机 Hub 的首次配对码自动配对）、
// 连上后拉取会话、厂商、Hub 设置与本 Link 身份，断线时复查同机 Hub 是否在运行。

import type {
  ClientBridge,
  HubConnectionState,
  HubEntry,
  HubNetworkPatch,
  SaveFileInput,
  WorkspaceEditor,
} from "../bridge/interface";
import type { Command, EventEnvelope, HubScope, ProviderKind, Reply } from "../protocol";
import { dispatchBack } from "./back";
import { fail, reportError } from "./errors";
import { announceAlerts } from "./notify";
import { usePrefs } from "./prefs";
import { ingest, loadingBuffers, restoreSessionList, toast, useMesh } from "./store";
import { initUpdater, onUpdateEvent } from "./updater";

const BATCH_MS = 16;
let bridge: ClientBridge | null = null;
let generation = 0;
/** 单调递增的 Hub 切换代际号：切 Hub 或移除 Hub 时立即递增，系统性作废所有在途旧回包。 */
let hubEpoch = 0;
/** 切 Hub 时同步清空 16ms 事件批处理队列，杜绝旧定时器误丢新 Hub 事件。 */
let clearPendingBatch: () => void = () => undefined;

export const currentHubEpoch = () => hubEpoch;
export const isHubEpoch = (epoch: number) => epoch === hubEpoch;
const advanceHubEpoch = () => {
  hubEpoch += 1;
  clearPendingBatch();
  return hubEpoch;
};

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

export const isIgnoringBatteryOptimizations = () =>
  bridge ? bridge.isIgnoringBatteryOptimizations() : Promise.resolve(true);
export const requestIgnoreBatteryOptimizations = () =>
  bridge ? bridge.requestIgnoreBatteryOptimizations() : Promise.resolve();
export const subscribeHostResume = (handler: () => void) =>
  bridge ? bridge.onHostResume(handler) : () => undefined;
export const requestCamera = () => (bridge ? bridge.requestCamera() : Promise.resolve(true));
export const canOpenLocalPath = () => Boolean(bridge?.openLocalPath);
export const canOpenWorkspaceEditor = () => Boolean(bridge?.openWorkspaceEditor);
export const saveNativeFile = (input: SaveFileInput): Promise<string | null> =>
  bridge?.saveFile ? bridge.saveFile(input) : Promise.resolve(null);
export const writeNativeClipboard = (text: string): Promise<boolean | null> =>
  bridge?.writeClipboard ? bridge.writeClipboard(text) : Promise.resolve(null);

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

/** 使用系统默认浏览器打开外部 HTTP(S) 链接（阻断控制字符、内嵌凭证与无效主机名）。 */
export function openExternalUrl(url: string) {
  const clean = url.trim();
  if (!clean || /[\u0000-\u001f\u007f]/.test(clean)) return;
  try {
    const u = new URL(clean);
    const bad = !/^https?:$/.test(u.protocol) || u.username || u.password;
    if (bad || !u.hostname.replace(/\.$/, "").trim()) return;
    if (!bridge) window.open(u.href, "_blank", "noopener,noreferrer");
    else void bridge.openExternal(u.href).catch(reportError);
  } catch {
    // 非法 URL 静默拒绝，避免交给宿主外部打开。
  }
}

/** 在系统文件管理器中打开同机 Hub 数据目录或选中其中文件。 */
export function openLocalPath(path: string) {
  const clean = path.trim();
  if (!clean || !bridge?.openLocalPath) return;
  void bridge.openLocalPath(clean).catch(reportError);
}

export function openWorkspaceEditor(
  sessionId: string,
  editor: WorkspaceEditor,
  relativePath?: string,
) {
  const hubId = useMesh.getState().hubId;
  if (hubId && bridge?.openWorkspaceEditor)
    void bridge.openWorkspaceEditor(hubId, sessionId, editor, relativePath).catch(reportError);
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
    if (event.kind === "stream_lagged") {
      onStreamLagged();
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
        const finishedProviders = new Set<ProviderKind>();
        for (const env of batch) {
          if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
          if (env.event.type === "turn_finished" && env.event.ok && env.event.provider) {
            finishedProviders.add(env.event.provider);
          }
        }
        announceAlerts(bridge, ingest(batch));
        if (scopes.size > 0) void syncHubScopes(scopes, epoch);
        for (const provider of finishedProviders) {
          void probeQuotasSilent(epoch, provider);
        }
      }, BATCH_MS);
    }
  });
  const offBack = b.onBackRequest(dispatchBack);
  const offResume = b.onHostResume(() => {
    if (gen !== generation) return;
    const { hubId, connection } = useMesh.getState();
    if (!hubId) return;
    const shouldWake =
      connection.state === "reconnecting" ||
      connection.state === "connected" ||
      (connection.state === "disconnected" && connection.reason === null);
    if (shouldWake) {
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
    delegatedModels: {},
    autoCompact: {},
    relayUrl: null,
    quotas: [],
    currentLink: null,
    externalMcps: [],
    providers: [],
    links: [],
    processes: [],
    sessions: [],
    activeId: null,
    newChat: null,
    queues: {},
    runStartedAt: {},
    timelines: {},
    drafts: {},
    panels: {},
    composerInsert: null,
    fileOpenRequest: null,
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
  try {
    await b.connect(hubId);
  } catch (err) {
    if (isHubEpoch(epoch)) {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    }
    throw err;
  }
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

/** 重新查询同机 Hub 是否在运行（Hub 可能被某个 Link 停止或自行退出）。 */
async function refreshLocalHub() {
  const b = bridge;
  if (b?.capabilities.canStartLocalHub) useMesh.setState({ localHub: await b.localHubStatus() });
}

function onConnection(next: HubConnectionState) {
  const prev = useMesh.getState().connection.state;
  // 重连须重新确认 Link 权限，不能用掉线前的管理员身份审批。
  if (next.state === "connected" && prev !== "connected") useMesh.setState({ currentLink: null });
  useMesh.setState({ connection: next });
  if (next.state !== "connected") {
    refreshLocalHub().catch(reportError);
    return;
  }
  const lastSeq = useMesh.getState().lastSeq;
  // Hub 重建库导致服务端序号倒退时，清空旧时间线与瞬态并重置游标，防止新事件被旧 seq 拦截。
  if (lastSeq > 0 && next.latestSeq < lastSeq) {
    clearPendingBatch();
    loadingBuffers.clear();
    useMesh.setState({
      timelines: {},
      queues: {},
      runStartedAt: {},
      lastSeq: next.latestSeq,
    });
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

/** 桥接广播溢出导致漏帧时，清空本地过期时间线并触发活跃会话重拉，杜绝界面永久冻结。 */
function onStreamLagged() {
  if (!useMesh.getState().hubId) return;
  clearPendingBatch();
  loadingBuffers.clear();
  useMesh.setState({ timelines: {}, runStartedAt: {}, queues: {} });
  void refreshHub();
}

/** 将 `hub_settings` 回包统一写入状态并按需同步本地中继地址。 */
export function applyHubSettingsReply(
  hubId: string | null,
  reply: Extract<Reply, { type: "hub_settings" }>,
  syncRelay = true,
) {
  applyHubName(hubId, reply.name);
  if (syncRelay) syncHubRelay(hubId, reply.relay_url ?? null);
  useMesh.setState({
    idleMinutes: reply.idle_minutes,
    enabledModels: reply.enabled_models,
    delegatedModels: reply.delegated_models ?? {},
    autoCompact: reply.auto_compact ?? {},
    relayUrl: reply.relay_url ?? null,
  });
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
          const [linksReply, mcpsReply] = await Promise.all([
            invoke({ type: "list_links" }),
            invoke({ type: "list_external_mcps" }),
          ]);
          if (isHubEpoch(epoch)) {
            useMesh.setState({
              ...(linksReply.type === "links" ? { links: linksReply.links } : {}),
              ...(mcpsReply.type === "external_mcps" ? { externalMcps: mcpsReply.servers } : {}),
            });
          }
        } else {
          useMesh.setState({ links: [], externalMcps: [] });
        }
      }),
    );
  }
  if (scopes.has("settings")) {
    tasks.push(
      invoke({ type: "get_hub_settings" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "hub_settings") return;
        applyHubSettingsReply(useMesh.getState().hubId, reply);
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
  if (scopes.has("mcps") && useMesh.getState().currentLink?.level === "admin") {
    tasks.push(
      invoke({ type: "list_external_mcps" }).then((reply) => {
        if (!isHubEpoch(epoch) || reply.type !== "external_mcps") return;
        useMesh.setState({ externalMcps: reply.servers });
      }),
    );
  }
  await Promise.allSettled(tasks);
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
      restoreSessionList(reply.sessions);
    }),
    invoke({ type: "list_providers", force_refresh: false }).then((reply) => {
      if (isHubEpoch(epoch) && reply.type === "providers") {
        useMesh.setState({ providers: reply.providers });
      }
    }),
    invoke({ type: "get_hub_settings" }).then((reply) => {
      if (!isHubEpoch(epoch) || reply.type !== "hub_settings") return;
      applyHubSettingsReply(useMesh.getState().hubId, reply);
    }),
    invoke({ type: "current_link" }).then(async (reply) => {
      if (!isHubEpoch(epoch) || reply.type !== "link") return;
      const { type: _, ...currentLink } = reply;
      useMesh.setState({ currentLink });
      if (currentLink.level === "admin") {
        const [linksReply, mcpsReply] = await Promise.all([
          invoke({ type: "list_links" }),
          invoke({ type: "list_external_mcps" }),
        ]);
        if (isHubEpoch(epoch)) {
          useMesh.setState({
            ...(linksReply.type === "links" ? { links: linksReply.links } : {}),
            ...(mcpsReply.type === "external_mcps" ? { externalMcps: mcpsReply.servers } : {}),
          });
        }
      } else {
        useMesh.setState({ links: [], externalMcps: [] });
      }
    }),
  ]);
  if (!isHubEpoch(epoch)) return;
  const failed = results.find((r) => r.status === "rejected");
  if (failed?.status === "rejected") reportError(failed.reason);
  // 后台静默预热全厂商额度，不阻塞首屏且失败不打扰用户，确保对话顶栏胶囊立即可见。
  void probeQuotasSilent(epoch);
}

const QUOTA_THROTTLE_MS = 120_000;
const lastQuotaProbe = new Map<string, number>();

async function probeQuotasSilent(epoch: number, provider?: ProviderKind) {
  const key = `${epoch}:${provider ?? "all"}`;
  const now = Date.now();
  if (now - (lastQuotaProbe.get(key) ?? 0) < QUOTA_THROTTLE_MS) return;
  lastQuotaProbe.set(key, now);
  try {
    const reply = await invoke({
      type: "probe_provider_quotas",
      provider: provider ?? null,
    });
    if (!isHubEpoch(epoch) || reply.type !== "quotas") return;
    if (provider) {
      useMesh.setState((s) => {
        const next = new Map(reply.quotas.map((q) => [q.provider, q]));
        const merged = s.quotas.map((q) => next.get(q.provider) ?? q);
        for (const q of reply.quotas) {
          if (!merged.some((x) => x.provider === q.provider)) merged.push(q);
        }
        return { quotas: merged };
      });
    } else {
      useMesh.setState({ quotas: reply.quotas });
    }
  } catch {
    // 后台预拉额度失败静默忽略，用户点击弹层刷新时仍可显式报错。
  }
}

// 连接模块持有通信桥单例，热更新替换会清空通信桥导致界面卡在假离线，开发模式下直接整页刷新。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}

/** 将 Hub 广播/拉取到的脱敏中继地址自动落盘到本 Link 的本地 Hub 列表，确保已配对手机出局域网后可直接走中继。 */
function syncHubRelay(hubId: string | null, rawRelay: string | null) {
  if (!hubId) return;
  const clean = (rawRelay ?? "").split("?")[0]?.replace(/\/+$/, "") ?? "";
  const saved = useMesh.getState().hubs.find((h) => h.hubId === hubId)?.relayUrl ?? "";
  if (clean === saved) return;
  void updateHubNetwork(hubId, { relayUrl: clean }).catch(() => undefined);
}
