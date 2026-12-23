// Hub 数据与界面状态的唯一仓库，以及把实时事件批量合并进仓库的入口。

import { create } from "zustand";
import type { HubConnectionState, HubEntry, LocalHubStatus } from "../bridge/interface";
import type { CollabChild, EventEnvelope } from "../protocol";
import {
  applyCollabTurnUpdated,
  dropRunningCollabDetails,
  isCollabChild,
  patchCollabOnSessionUpdated,
  type CollabTurnEventsState,
} from "./collabModel";
import type { HubDraftCache, NewChatDraft } from "./drafts";
import { isNarrowViewport, titleOf } from "./format";
import { EMPTY_MODEL_PREFS } from "./modelPrefs";
import { clearAllPendingSends, consumePendingSend } from "./pendingSends";
import {
  applyQueueHeldUpdates,
  clearQueueHeld,
  isFreshQueueSeq,
  recordQueueSeq,
} from "./queueMeta";
import {
  applyTimelineBatch,
  forgetTimelines,
  invalidateSessionHydration,
  pruneTimelines,
  resumeTimeline,
  touchTimeline,
} from "./timelineCache";
import {
  applyContextWatermark,
  buildAlertTarget,
  mergeRestoredSessions,
  recordLocalSessionCreated,
  SessionBatch,
} from "./sessionIndex";
export {
  captureSessionListToken,
  clearSessionMergeState,
  recordLocalSessionCreated,
  upsertFreshSession,
} from "./sessionIndex";
import { emitWorkspaceEvent, isEphemeralWorkspaceEvent } from "./workspaceEvents";
import type {
  ActiveNotificationTarget,
  Alert,
  ExternalMcpServer,
  FileOpenRequest,
  GitCommitRequest,
  LinkInfo,
  ModelPrefs,
  Draft,
  NarrowView,
  PanelState,
  ProviderInfo,
  ProviderKind,
  ProviderQuota,
  QueuedMessage,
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
  /** Hub 上各厂商自定义的自动压缩策略（未包含某厂商键表示沿用 CLI 默认值）。 */
  autoCompact: Partial<Record<ProviderKind, string>>;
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
  /** 跨组件向指定会话输入框插入引用文本的脉冲信号。 */
  composerInsert: { sessionId: string; text: string; tick: number } | null;
  /** 跨组件请求在工作区「文件」标签页直接打开指定文件（可直达 Diff 审阅与本轮连续翻阅）或定位指定目录。 */
  fileOpenRequest: FileOpenRequest | null;
  /** 跨组件请求在工作区「Git」标签页打开指定提交详情并可选聚焦单个文件。 */
  gitCommitRequest: GitCommitRequest | null;
  /** 待对话视图消费的一次性通知定位目标（消费、切会话、切 Hub 或用户主动操作后清空）。 */
  notificationTarget: ActiveNotificationTarget | null;
  /** 漏帧恢复或重连刷新期间为 true（保留旧画面原地展示，不清空闪白）。 */
  liveRefreshing: boolean;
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
  toasts: Toast[];
}

export type Dialog = { kind: "addHub"; scan?: boolean };

/** 断线重建或漏帧时需清空的实时流与时间线瞬态切片。 */
export const EMPTY_LIVE_STATE: Pick<
  HubScopedState,
  | "timelines"
  | "sessionLoadErrors"
  | "collabs"
  | "collabDirty"
  | "collabTurnEvents"
  | "queues"
  | "runStartedAt"
> = {
  timelines: {},
  sessionLoadErrors: {},
  collabs: {},
  collabDirty: {},
  collabTurnEvents: {},
  queues: {},
  runStartedAt: {},
};

/** 构造空 Hub 作用域状态，确保初始化与切换 Hub 原子重置全部归属字段、绝不漏清串台。 */
export function createEmptyHubState(): HubScopedState {
  return {
    ...EMPTY_LIVE_STATE,
    idleMinutes: null,
    delegatedModels: {},
    autoCompact: {},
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
    composerInsert: null,
    fileOpenRequest: null,
    gitCommitRequest: null,
    notificationTarget: null,
    liveRefreshing: false,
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
  toasts: [],
}));

const TOAST_MS = 2000;
const ERROR_TOAST_MS = 4000;
const TOAST_MAX = 3;
let toastSeq = 0;

function appendCappedToast(list: Toast[], item: Toast): Toast[] {
  const next = [...list, item];
  while (next.length > TOAST_MAX) {
    const dropIdx = next.slice(0, -1).findIndex((entry) => !entry.action);
    next.splice(dropIdx >= 0 ? dropIdx : 0, 1);
  }
  return next;
}

/** 弹出提示；全局最多同屏显示 3 条（普通 + 通知合并封顶），带原始说明的错误不自动消失需手动关闭。 */
export function toast(
  text: string,
  icon: ToastIcon = "check",
  detail = "",
  tone: ToastTone = "info",
  action?: Toast["action"],
) {
  const id = (toastSeq += 1);
  const item = { id, text, icon, tone, detail, action };
  useMesh.setState((s) => ({ toasts: appendCappedToast(s.toasts, item) }));
  if (!detail && !action) {
    window.setTimeout(() => dismissToast(id), tone === "error" ? ERROR_TOAST_MS : TOAST_MS);
  }
  return id;
}

export function dismissToast(id: number) {
  useMesh.setState((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
}

/** 重连时合并会话列表：按 updated_at 保留较新元数据与在途新建会话，并让等待态或状态矛盾会话重拉详情。 */
export function restoreSessionList(list: Session[], listToken?: number) {
  const invalidatedIds = new Set<string>();
  const currentHubId = useMesh.getState().hubId;
  useMesh.setState((s) => {
    const { sessions, droppedIds } = mergeRestoredSessions(s.sessions, list, listToken);
    for (const id of droppedIds) invalidatedIds.add(id);
    const keepActive = s.activeId && sessions.some((x) => x.id === s.activeId);
    const timelines = { ...s.timelines };
    const collabDirty = { ...s.collabDirty };
    for (const session of [...s.sessions, ...sessions]) {
      const existing = timelines[session.id];
      const contradicted = Boolean(
        existing &&
        existing.loaded &&
        session.status !== "running" &&
        session.status !== "waiting_approval" &&
        (existing.open !== null || existing.userPending),
      );
      if (session.status === "waiting_approval" || contradicted) {
        if (existing?.entries.length) {
          timelines[session.id] = {
            ...existing,
            loaded: false,
            loadingMore: false,
            loadEarlierFailed: false,
          };
        } else delete timelines[session.id];
        invalidatedIds.add(session.id);
        const pending = loadingBuffers.get(session.id);
        if (pending) pending.stale = true;
      }
      if (session.parent_id && timelines[session.parent_id]?.loaded) {
        collabDirty[session.parent_id] = true;
      }
    }
    for (const parentId of Object.keys(s.collabs)) {
      if (timelines[parentId]?.loaded) collabDirty[parentId] = true;
    }
    return {
      sessions,
      timelines,
      collabDirty,
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
      pendingVersion: s.pendingVersion + 1,
      activeId:
        keepActive || s.newChat
          ? s.activeId
          : (sessions.find((x) => !x.archived && !x.parent_id)?.id ?? null),
    };
  });
  for (const sid of invalidatedIds) invalidateSessionHydration(currentHubId, sid);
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
  const next = resumeTimeline(id, tl);
  const timelines = pruneTimelines(next === tl ? s.timelines : { ...s.timelines, [id]: next }, id);
  if (timelines !== s.timelines) useMesh.setState({ timelines });
}

/** 未加载完成期间到达的实时 user_message 暂存，待时间线 loaded 后补消乐观发送气泡。 */
const deferredPendingConsumes = new Map<string, Array<{ text: string; imageCount: number }>>();

useMesh.subscribe((s, prev) => {
  if (s.hubId !== prev.hubId) {
    forgetTimelines();
    clearQueueHeld();
    clearAllPendingSends();
    deferredPendingConsumes.clear();
  } else if (s.timelines !== prev.timelines) {
    forgetTimelines(s.timelines);
    for (const [sid, list] of deferredPendingConsumes) {
      if (!s.timelines[sid]?.loaded || prev.timelines[sid]?.loaded) continue;
      deferredPendingConsumes.delete(sid);
      for (const item of list) consumePendingSend(sid, item.text, item.imageCount);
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

/** 把一批实时事件合并进仓库，返回其中值得提醒用户的动静。 */
export function ingest(batch: EventEnvelope[]): Alert[] {
  const alerts: Alert[] = [];
  if (batch.length === 0) return alerts;
  const regular: EventEnvelope[] = [];
  for (const env of batch) {
    if (isEphemeralWorkspaceEvent(env)) {
      emitWorkspaceEvent(env);
    } else {
      regular.push(env);
    }
  }
  if (regular.length === 0) return alerts;
  const activeHubId = useMesh.getState().hubId;
  const consumedPending: Array<{ sid: string; text: string; imageCount: number }> = [];
  const heldUpdates: Array<{ sid: string; held: boolean }> = [];
  for (const env of regular) {
    if (
      env.event.type === "session_updated" &&
      (env.event.session.status === "waiting_approval" || env.event.session.archived)
    ) {
      invalidateSessionHydration(activeHubId, env.event.session.id);
    }
  }
  useMesh.setState((s) => {
    const batchSessions = new SessionBatch(s.sessions);
    let {
      queues,
      runStartedAt,
      timelines,
      collabs,
      collabDirty,
      collabTurnEvents,
      lastSeq,
      pendingVersion,
      sessionLoadGen,
    } = s;
    const bySession = new Map<string, EventEnvelope[]>();
    const settledSessions = new Set<string>();
    const pushAlert = (
      sid: string,
      kind: Alert["kind"],
      error: Alert["error"],
      ids: { turnId?: string; requestId?: string },
    ) => {
      alerts.push({
        title: titleOf(batchSessions.get(sid)),
        kind,
        error,
        away: !isViewingSession(s, sid),
        target: buildAlertTarget(s.hubId, sid, kind, ids),
      });
    };
    for (const env of regular) {
      if (env.seq > 0) lastSeq = Math.max(lastSeq, env.seq);
      const ev = env.event;
      const sid = env.session_id;
      if (ev.type === "session_updated") {
        if (batchSessions.upsert(ev.session)) {
          recordLocalSessionCreated(ev.session.id);
        }
        if (ev.session.status !== "running" && ev.session.status !== "waiting_approval") {
          settledSessions.add(ev.session.id);
        } else {
          settledSessions.delete(ev.session.id);
        }
        const patched = patchCollabOnSessionUpdated(
          collabs,
          timelines,
          ev.session,
          s.hubId,
          collabTurnEvents,
        );
        collabs = patched.collabs;
        collabTurnEvents = patched.collabTurnEvents;
        if (ev.session.archived) {
          heldUpdates.push({ sid: ev.session.id, held: false });
          if (queues[ev.session.id]?.length) {
            const { [ev.session.id]: _cleared, ...restQueues } = queues;
            queues = restQueues;
          }
        }
      }
      if (ev.type === "collab_turn_updated") {
        if (sid) loadingBuffers.get(sid)?.events.push(env);
        const updated = applyCollabTurnUpdated(
          {
            hubId: s.hubId,
            sessions: batchSessions.sessions,
            collabs,
            collabDirty,
            collabTurnEvents,
            findSession: batchSessions.get,
          },
          sid,
          ev.turn,
        );
        collabs = updated.collabs;
        collabDirty = updated.collabDirty;
        collabTurnEvents = updated.collabTurnEvents;
        continue;
      }
      if (!sid) continue;
      loadingBuffers.get(sid)?.events.push(env);
      const tl = timelines[sid];
      if (tl?.loaded) {
        const pending = bySession.get(sid);
        if (pending) pending.push(env);
        else bySession.set(sid, [env]);
      }
      if (ev.type === "user_message") {
        if (tl?.loaded) consumedPending.push({ sid, text: ev.text, imageCount: ev.images.length });
        else {
          const item = { text: ev.text, imageCount: ev.images.length };
          const list = deferredPendingConsumes.get(sid);
          if (list) list.push(item);
          else deferredPendingConsumes.set(sid, [item]);
        }
      } else if (ev.type === "queue_updated") {
        if (isFreshQueueSeq(sid, env.seq)) {
          recordQueueSeq(sid, env.seq);
          queues = { ...queues, [sid]: ev.queue };
          heldUpdates.push({ sid, held: Boolean(ev.held && ev.queue.length > 0) });
        }
      } else if (ev.type === "context_updated") {
        const session = batchSessions.get(sid);
        if (session) batchSessions.upsert(applyContextWatermark(session, ev));
      } else if (ev.type === "turn_started") {
        if (!(tl?.loaded && env.seq > 0 && env.seq <= tl.lastSeq)) {
          runStartedAt = { ...runStartedAt, [sid]: env.ts };
        }
      } else if (ev.type === "turn_finished") {
        const { [sid]: _done, ...rest } = runStartedAt;
        runStartedAt = rest;
        pendingVersion += 1;
        if (
          !ev.interrupted &&
          !isCollabChild(batchSessions.sessions, collabs, sid, batchSessions.get) &&
          (!ev.ok ||
            (!ev.suppress_notify && !queues[sid]?.length && !batchSessions.hasBusyChild(sid)))
        ) {
          pushAlert(sid, ev.ok ? "done" : "failed", ev.error, { turnId: ev.turn_id });
        }
      } else if (ev.type === "approval_requested") {
        collabTurnEvents = dropRunningCollabDetails(collabs, collabTurnEvents, s.hubId, sid);
        pendingVersion += 1;
        pushAlert(sid, "approval", null, { requestId: ev.request.id });
      } else if (ev.type === "question_requested") {
        pendingVersion += 1;
        if (!ev.request.awaiting_parent) {
          pushAlert(sid, "question", null, { requestId: ev.request.id });
        }
      } else if (ev.type === "approval_resolved" || ev.type === "question_resolved") {
        if (ev.type === "approval_resolved") {
          collabTurnEvents = dropRunningCollabDetails(collabs, collabTurnEvents, s.hubId, sid);
        }
        pendingVersion += 1;
      } else if (ev.type === "request_escalated") {
        pendingVersion += 1;
        pushAlert(sid, "question", null, { requestId: ev.request_id });
      }
    }
    let invalidatedAny = false;
    for (const [id, events] of bySession) {
      const tl = timelines[id];
      if (!tl) continue;
      const next = applyTimelineBatch(id, tl, events, isViewingSession(s, id));
      if (next === tl) continue;
      if (timelines === s.timelines) timelines = { ...timelines };
      timelines[id] = next;
      if (tl.loaded && !next.loaded) invalidatedAny = true;
    }
    // 元数据已明确进入非忙态但本地已加载时间线仍挂着未闭合回合时，自动标脏触发静默重拉对账。
    for (const sid of settledSessions) {
      const tl = timelines[sid];
      if (tl?.loaded && tl.open !== null) {
        if (timelines === s.timelines) timelines = { ...timelines };
        timelines[sid] = { ...tl, loaded: false, loadingMore: false, loadEarlierFailed: false };
        invalidatedAny = true;
      }
    }
    if (invalidatedAny) sessionLoadGen += 1;
    if (bySession.size) timelines = pruneTimelines(timelines, s.activeId);
    const sessions = batchSessions.finish();
    if (
      sessions === s.sessions &&
      queues === s.queues &&
      runStartedAt === s.runStartedAt &&
      timelines === s.timelines &&
      collabs === s.collabs &&
      collabDirty === s.collabDirty &&
      collabTurnEvents === s.collabTurnEvents &&
      lastSeq === s.lastSeq &&
      pendingVersion === s.pendingVersion &&
      sessionLoadGen === s.sessionLoadGen
    )
      return s;
    return {
      sessions,
      queues,
      runStartedAt,
      timelines,
      collabs,
      collabDirty,
      collabTurnEvents,
      lastSeq,
      pendingVersion,
      sessionLoadGen,
    };
  });
  applyQueueHeldUpdates(heldUpdates);
  for (const item of consumedPending) {
    consumePendingSend(item.sid, item.text, item.imageCount);
  }
  return alerts;
}

// 状态仓库被热更新替换会丢掉已建立的连接与状态，开发模式下直接整页刷新重连。
if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
