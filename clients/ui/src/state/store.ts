// Hub 数据与界面状态的唯一仓库，以及 Toast、可见时间线恢复与实时事件入库入口。

import { create } from "zustand";
import type { HubConnectionState, HubEntry, LocalHubStatus } from "../bridge/interface";
import type { CollabChild, EventEnvelope } from "../protocol";
import type { CollabTurnEventsState } from "./collabModel";
import type { HubDraftCache, NewChatDraft } from "./drafts";
import { isNarrowViewport } from "../lib/format";
import { runIngest, runRestoreSessionList, type DeferredPendingItem } from "./ingest";
import { EMPTY_MODEL_PREFS } from "./modelPrefs";
import { scheduleShellCacheWrite, scheduleTimelineCacheWrite } from "./offlineCache";
import {
  clearAllPendingSends,
  computePendingImageDigest,
  consumePendingSend,
  hasPendingSends,
  onPendingSendRemoved,
} from "./pendingSends";
import { clearQueueHeld } from "./queueMeta";
import { appendCappedToast } from "./sessionIndex";
import { isSessionStreamWatched } from "./streamWatch";
import {
  forgetTimelines,
  hasPendingStreamBody,
  pruneTimelines,
  resumeTimeline,
  touchTimeline,
} from "./timelineCache";
import type {
  ActiveNotificationTarget,
  Alert,
  ClaudeCacheTtlConfig,
  Draft,
  ExternalMcpServer,
  FileOpenRequest,
  GitCommitRequest,
  LinkInfo,
  ModelPrefs,
  NarrowView,
  PanelState,
  ProviderInfo,
  ProviderKind,
  ProviderQuota,
  QueuedMessage,
  ReturnPoint,
  Session,
  SessionProcessInfo,
  Timeline,
  Toast,
  ToastIcon,
  ToastTone,
} from "./types";

/** 归属单台 Hub 的全部会话与控制面状态切片（切 Hub 时由 createEmptyHubState 原子清零）。 */
interface HubScopedState {
  /** Hub 空闲休眠分钟数（0 表示不休眠），连上并拉取设置前为 null。 */
  idleMinutes: number | null;
  /** Hub 上全局允许主 Agent 调度的模型 ID 表（默认空表示全部拒绝）。 */
  delegatedModels: Partial<Record<ProviderKind, string[]>>;
  /** 单会话同时运行（含等待审批）的子代理上限，同步前为 null。 */
  maxRunningChildren: number | null;
  /** Hub 上各厂商自定义的自动压缩策略（未包含某厂商键表示沿用 CLI 默认值）。 */
  autoCompact: Partial<Record<ProviderKind, string>>;
  /** Claude Code 主会话与子代理 Prompt Cache TTL 策略（默认主 1h / 子 5m）。 */
  claudeCacheTtl: ClaudeCacheTtlConfig;
  /** 是否默认挂载内置隔离浏览器 MCP（由 Hub 设置同步，默认开启）。 */
  browserMcpEnabled: boolean;
  /** 当前 Hub 按 Agent 隔离的跨端模型偏好（随 Hub 切换清空，由 Hub 设置同步）。 */
  modelPrefs: ModelPrefs;
  /** Hub 配置的远程 WSS 中继地址（未配置为 null）。 */
  relayUrl: string | null;
  /** 各厂商本机登录态、官方剩余额度与本地统计。 */
  quotas: ProviderQuota[];
  /** 本 Link 在当前 Hub 上的身份。 */
  currentLink: LinkInfo | null;
  providers: ProviderInfo[];
  links: LinkInfo[];
  externalMcps: ExternalMcpServer[];
  processes: SessionProcessInfo[];
  sessions: Session[];
  activeId: string | null;
  queues: Record<string, QueuedMessage[]>;
  runStartedAt: Record<string, number>;
  /** 只为打开过的会话维护时间线。 */
  timelines: Record<string, Timeline>;
  /** 会话首次加载失败原因（按 sessionId 记录，重试或重连时清零）。 */
  sessionLoadErrors: Record<string, string>;
  /** 会话加载代际号（重连或重试递增，驱使 ChatView 重新触发加载）。 */
  sessionLoadGen: number;
  /** 顶层会话的对话内协作快照（按 parentId 归属，切 Hub 清空）。 */
  collabs: Record<string, CollabChild[]>;
  /** 重连或未知子会话到达时需有限补取一次协作快照的 parentId 集合。 */
  collabDirty: Record<string, true>;
  /** 按 Hub + 父子 + 轮次归属缓存的只读协作过程事件。 */
  collabTurnEvents: Record<string, CollabTurnEventsState>;
  panels: Record<string, PanelState>;
  /** 手机会话间跳转的来路，末尾是上一处；空表示返回首页。 */
  returnStack: ReturnPoint[];
  /** 跨组件向指定会话输入框插入引用文本的脉冲信号。 */
  composerInsert: { sessionId: string; text: string; tick: number } | null;
  /** 跨组件请求在工作区「文件」标签页直接打开指定文件（可直达 Diff 审阅与本轮连续翻阅）或定位指定目录。 */
  fileOpenRequest: FileOpenRequest | null;
  /** 跨组件请求在工作区「Git」标签页打开指定提交详情并可选聚焦单个文件。 */
  gitCommitRequest: GitCommitRequest | null;
  /** 待对话视图消费的一次性通知定位目标（消费、切会话、切 Hub 或用户主动操作后清空）。 */
  notificationTarget: ActiveNotificationTarget | null;
  lastSeq: number;
}

export interface ReconnectGrace {
  via: "lan" | "relay";
  meta: string;
}

export interface MeshState extends HubScopedState {
  /** 本 Link 保存的 Hub（按添加顺序）。 */
  hubs: HubEntry[];
  /** 当前所选 Hub；还没有任何 Hub 时为 null。 */
  hubId: string | null;
  connection: HubConnectionState;
  /** 已连上后的首次闪断宽限快照：短时内隐藏横幅、稳住状态灯与发信按钮并抑制“已重连”提示。 */
  reconnectGrace: ReconnectGrace | null;
  /** 当前 Hub 的名称（连上后以 Hub 设置为准，断线后仍保留）。 */
  hubName: string;
  /** 同机 Hub 状态（只有能在本机启动 Hub 的平台才有意义）。 */
  localHub: LocalHubStatus;
  localHubBusy: boolean;
  newChat: NewChatDraft | null;
  mode: "chat" | "settings";
  settingsPage: string | null;
  narrowView: NarrowView;
  drafts: Record<string, Draft>;
  /** 仅存内存、按 Hub 隔离的本地草稿缓存（切离主机的草稿及当前主机暂离的新建草稿元信息）。 */
  hubDrafts: Record<string, HubDraftCache>;
  dialog: Dialog | null;
  lightbox: string | null;
  /** 每次递增都让输入框获得焦点。 */
  focusTick: number;
  /** 每次审批/提问/上报/解决事件递增，驱动全局「待处理」实时刷新。 */
  pendingVersion: number;
  /** 全局单调递增的外部 MCP 同步代际（线上拉取/写入/切 Hub 重置时推进，供 McpPage 结束等待）。 */
  mcpsSyncedRev: number;
  toasts: Toast[];
}

export type Dialog = { kind: "addHub"; scan?: boolean };

type LiveStateKey =
  | "timelines"
  | "sessionLoadErrors"
  | "collabs"
  | "collabDirty"
  | "collabTurnEvents"
  | "queues"
  | "runStartedAt";

/** 断线重建或漏帧时需清空的实时流与时间线瞬态切片。 */
export const EMPTY_LIVE_STATE: Pick<HubScopedState, LiveStateKey> = {
  timelines: {},
  sessionLoadErrors: {},
  collabs: {},
  collabDirty: {},
  collabTurnEvents: {},
  queues: {},
  runStartedAt: {},
};

export const DEFAULT_CLAUDE_CACHE_TTL: ClaudeCacheTtlConfig = {
  main: "1h",
  subagent: "5m",
};

/** 构造空 Hub 作用域状态，确保初始化与切换 Hub 原子重置全部归属字段、绝不漏清串台。 */
export function createEmptyHubState(): HubScopedState {
  return {
    ...EMPTY_LIVE_STATE,
    idleMinutes: null,
    delegatedModels: {},
    maxRunningChildren: null,
    autoCompact: {},
    claudeCacheTtl: DEFAULT_CLAUDE_CACHE_TTL,
    browserMcpEnabled: true,
    modelPrefs: EMPTY_MODEL_PREFS,
    relayUrl: null,
    quotas: [],
    currentLink: null,
    providers: [],
    links: [],
    externalMcps: [],
    processes: [],
    sessions: [],
    activeId: null,
    sessionLoadGen: 0,
    panels: {},
    returnStack: [],
    composerInsert: null,
    fileOpenRequest: null,
    gitCommitRequest: null,
    notificationTarget: null,
    lastSeq: 0,
  };
}

export const useMesh = create<MeshState>()(() => ({
  ...createEmptyHubState(),
  hubs: [],
  hubId: null,
  connection: { state: "disconnected", reason: null },
  reconnectGrace: null,
  hubName: "Hub",
  localHub: { supported: false, running: false, pairingCode: null },
  localHubBusy: false,
  newChat: null,
  mode: "chat",
  settingsPage: null,
  narrowView: "list",
  drafts: {},
  hubDrafts: {},
  dialog: null,
  lightbox: null,
  focusTick: 0,
  pendingVersion: 0,
  mcpsSyncedRev: 0,
  toasts: [],
}));

const TOAST_MS = 2000;
const ERROR_TOAST_MS = 2800;
const ACTION_TOAST_MS = 4000;
let toastSeq = 0;
const toastTimers = new Map<number, number>();

function clearToastTimer(id: number) {
  const timer = toastTimers.get(id);
  if (timer !== undefined) {
    window.clearTimeout(timer);
    toastTimers.delete(id);
  }
}

function scheduleToastDismiss(id: number, ms: number) {
  clearToastTimer(id);
  const timer = window.setTimeout(() => {
    toastTimers.delete(id);
    dismissToast(id);
  }, ms);
  toastTimers.set(id, timer);
}

/** 弹出轻提示；全局最多同屏显示 3 条，相同提示再次触发时续期，仅 pinned 的提示常驻。 */
export function toast(
  text: string,
  icon: ToastIcon = "check",
  detail = "",
  tone: ToastTone = "info",
  action?: Toast["action"],
  pinned = false,
) {
  const cleanDetail = detail.trim() ? detail : "";
  const ttl = action ? ACTION_TOAST_MS : tone === "error" ? ERROR_TOAST_MS : TOAST_MS;
  if (!action) {
    const existing = useMesh
      .getState()
      .toasts.find(
        (t) =>
          !t.action &&
          t.text === text &&
          t.detail === cleanDetail &&
          t.tone === tone &&
          t.icon === icon,
      );
    if (existing) {
      scheduleToastDismiss(existing.id, ttl);
      return existing.id;
    }
  }
  const id = (toastSeq += 1);
  const item: Toast = {
    id,
    text,
    icon,
    tone,
    detail: cleanDetail,
    action,
    ...(pinned ? { pinned: true } : {}),
  };
  useMesh.setState((s) => {
    const next = appendCappedToast(s.toasts, item);
    if (toastTimers.size > 0) {
      const alive = new Set(next.map((t) => t.id));
      for (const tid of [...toastTimers.keys()]) {
        if (!alive.has(tid)) clearToastTimer(tid);
      }
    }
    return { toasts: next };
  });
  if (!pinned) scheduleToastDismiss(id, ttl);
  return id;
}

export function dismissToast(id: number) {
  clearToastTimer(id);
  useMesh.setState((s) => {
    if (!s.toasts.some((t) => t.id === id)) return s;
    return { toasts: s.toasts.filter((t) => t.id !== id) };
  });
}

export interface LoadingBuffer {
  events: EventEnvelope[];
  stale: boolean;
}

/** 正在加载历史的会话：先缓存期间到达的实时事件，历史到齐后再补上；stale 表示需丢弃旧回包并重拉。 */
export const loadingBuffers = new Map<string, LoadingBuffer>();

/** 判断本设备当前是否正在前台直视指定会话（窄屏处于列表页或窗口隐藏时均不算正在查看）。 */
export function isViewingSession(
  s: Pick<MeshState, "activeId" | "mode" | "narrowView">,
  sid: string,
): boolean {
  if (s.mode !== "chat" || s.activeId !== sid) return false;
  if (typeof document !== "undefined" && document.hidden) return false;
  if (isNarrowViewport()) {
    return s.narrowView === "chat";
  }
  return true;
}

/** 窄屏列表返回、通知跳转和宿主恢复都可能绕过 selectSession。 */
export function resumeVisibleTimeline() {
  const s = useMesh.getState();
  const id = s.activeId;
  if (!id || !isViewingSession(s, id)) return;
  const tl = s.timelines[id];
  if (!tl) return;
  touchTimeline(id);
  const canPersist = isSessionStreamWatched(id) || hasPendingStreamBody(id);
  const next = resumeTimeline(id, tl);
  const timelines = pruneTimelines(next === tl ? s.timelines : { ...s.timelines, [id]: next }, id);
  if (timelines !== s.timelines) useMesh.setState({ timelines });
  const kept = timelines[id];
  if (s.hubId && canPersist && next !== tl && kept?.loaded) {
    scheduleTimelineCacheWrite(s.hubId, id, kept);
  }
}

/** 仅对存在本地待消乐观发送的会话暂存未加载完成期的 user_message，待时间线 loaded 后补消气泡。 */
const deferredPendingConsumes = new Map<string, DeferredPendingItem[]>();

function deferPendingConsume(sid: string, item: DeferredPendingItem) {
  const list = deferredPendingConsumes.get(sid);
  if (list) list.push(item);
  else deferredPendingConsumes.set(sid, [item]);
}

onPendingSendRemoved((sid, item) => {
  const list = deferredPendingConsumes.get(sid);
  if (!list?.length) return;
  if (!hasPendingSends(sid)) {
    deferredPendingConsumes.delete(sid);
    return;
  }
  const digest = computePendingImageDigest(item.images);
  const idx = list.findIndex(
    (x) =>
      x.text === item.text &&
      x.imageCount === item.images.length &&
      (x.imageDigest === undefined || x.imageDigest === digest),
  );
  if (idx >= 0) {
    list.splice(idx, 1);
    if (list.length === 0) deferredPendingConsumes.delete(sid);
  }
});

useMesh.subscribe((s, prev) => {
  if (s.hubId !== prev.hubId) {
    forgetTimelines();
    clearQueueHeld();
    clearAllPendingSends();
    deferredPendingConsumes.clear();
  } else {
    if (s.timelines !== prev.timelines) {
      forgetTimelines(s.timelines);
      for (const [sid, list] of deferredPendingConsumes) {
        if (!hasPendingSends(sid)) {
          deferredPendingConsumes.delete(sid);
          continue;
        }
        if (!s.timelines[sid]?.loaded || prev.timelines[sid]?.loaded) continue;
        deferredPendingConsumes.delete(sid);
        for (const item of list) {
          consumePendingSend(sid, item.text, item.imageCount, undefined, item.imageDigest);
        }
      }
    }
    if (
      s.hubId &&
      s.connection.state === "connected" &&
      s.sessions.length > 0 &&
      (s.sessions !== prev.sessions || (s.activeId !== prev.activeId && s.activeId !== null))
    ) {
      scheduleShellCacheWrite(s.hubId, s.sessions, s.activeId);
    }
  }
  if (
    s.activeId !== prev.activeId ||
    s.narrowView !== prev.narrowView ||
    s.mode !== prev.mode ||
    s.notificationTarget !== prev.notificationTarget
  )
    resumeVisibleTimeline();
});

/** 重连时合并会话列表：按 updated_at 保留较新元数据与在途新建会话，并让等待态或状态矛盾会话重拉详情。 */
export function restoreSessionList(list: Session[], listToken?: number) {
  runRestoreSessionList(useMesh, loadingBuffers, list, listToken);
}

/** 把一批实时事件合并进仓库，返回其中值得提醒用户的动静。 */
export function ingest(batch: EventEnvelope[]): Alert[] {
  return runIngest(useMesh, loadingBuffers, isViewingSession, deferPendingConsume, batch);
}

// 状态仓库被热更新替换会丢掉已建立的连接与状态，开发模式下直接整页刷新重连。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
