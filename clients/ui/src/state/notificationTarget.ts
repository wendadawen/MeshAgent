// 通知点击定位：仅保留单条待定位目标，复用现有 Hub 代际号、会话列表就绪点与对话滚动。

import type { NotifyKind, NotifyTarget } from "../bridge/interface";
import { stashCurrentNewChat } from "./drafts";
import { alertError, toError } from "./errors";
import { cleanId } from "../lib/format";
import { dismissNotifyToastsForSession } from "./notifyToast";
import { usePrefs } from "./prefs";
import { ensureLoaded } from "./sessionLoad";
import { markSessionRead } from "./sessionRead";
import { toast, useMesh } from "./store";
import { touchTimeline } from "./timelineCache";
import { takePendingComposerInsert } from "./ui";

const VALID_KINDS = new Set<NotifyKind>(["done", "failed", "approval", "question"]);
const PERMANENT_CONNECT_ERRORS = new Set([
  "hub_not_found",
  "unauthorized",
  "forbidden",
  "protocol_mismatch",
  "hub_key_mismatch",
  "invalid_input",
  "unsupported",
  "pairing_code_invalid",
  "pairing_code_expired",
  "pairing_code_limit",
]);

/** 判断断连错误码是否属于不可自动恢复的永久鉴权/协议拒绝（瞬时断网/超时返回 false）。 */
export function isPermanentConnectError(code: string): boolean {
  return PERMANENT_CONNECT_ERRORS.has(code);
}

interface PendingTarget {
  id: number;
  target: NotifyTarget;
  /** 绑定所属 Hub 代际号；null 表示尚在启动阶段等待 hubs 列表。 */
  epoch: number | null;
  startedInSettings: boolean;
  startedSettingsPage: string | null;
  /** 目标会话首次未命中后已退化至列表页，后续等待列表或实时事件补齐时不重复复位视图。 */
  fallbackShown?: boolean;
}

let seq = 0;
let bootstrapped = false;
let pending: PendingTarget | null = null;
let sessionsLoadingEpoch = -1;

/** 仅提取白名单真实 ID，丢弃非法字段与额外属性（不含正文、路径或密钥）。 */
function normalizeNotifyTarget(raw: unknown): NotifyTarget | null {
  if (!raw || typeof raw !== "object") return null;
  const rec = raw as Record<string, unknown>;
  const hubId = cleanId(rec.hubId);
  const kind = rec.kind;
  if (!hubId || typeof kind !== "string" || !VALID_KINDS.has(kind as NotifyKind)) return null;
  const sessionId = cleanId(rec.sessionId);
  const turnId = cleanId(rec.turnId);
  const requestId = cleanId(rec.requestId);
  return {
    hubId,
    kind: kind as NotifyKind,
    ...(sessionId ? { sessionId } : {}),
    ...(turnId ? { turnId } : {}),
    ...(requestId ? { requestId } : {}),
  };
}

function sameTarget(a: NotifyTarget | null | undefined, b: NotifyTarget): boolean {
  return Boolean(
    a &&
    a.hubId === b.hubId &&
    a.kind === b.kind &&
    (a.sessionId ?? "") === (b.sessionId ?? "") &&
    (a.turnId ?? "") === (b.turnId ?? "") &&
    (a.requestId ?? "") === (b.requestId ?? ""),
  );
}

/** 连接重启或停止时清空待定位状态。 */
export function resetNotificationTarget() {
  bootstrapped = false;
  pending = null;
  sessionsLoadingEpoch = -1;
  if (useMesh.getState().notificationTarget !== null) {
    useMesh.setState({ notificationTarget: null });
  }
}

/** 切换、删除、新建或输入时显式取消待定位目标（传入 hubId 时仅取消归属该 Hub 的目标）。 */
export function clearNotificationTarget(hubId?: string) {
  if (!hubId || pending?.target.hubId === hubId) pending = null;
  const active = useMesh.getState().notificationTarget;
  if (active && (!hubId || active.hubId === hubId)) {
    useMesh.setState({ notificationTarget: null });
  }
}

/** 是否存在尚待落位消费的跨/同 Hub 通知定位目标（传入 hubId 时仅检查归属该 Hub 的目标）。 */
export function hasPendingNotification(hubId?: string): boolean {
  if (!pending) return false;
  return !hubId || pending.target.hubId === hubId;
}

/** 对话滚动器消费完一次性定位目标后清除，避免重连或流式输出重放。 */
export function consumeNotificationTarget(id: number) {
  if (useMesh.getState().notificationTarget?.id === id) {
    useMesh.setState({ notificationTarget: null });
  }
}

export function clearNotificationTargetForEpoch(epoch: number) {
  if (sessionsLoadingEpoch === epoch) sessionsLoadingEpoch = -1;
  if (pending?.epoch === epoch) pending = null;
}

/** 仅结束本次会话列表加载标记，保留待定位目标供重连或下一次列表成功时自动落位。 */
export function finishSessionsLoading(epoch: number) {
  if (sessionsLoadingEpoch === epoch) sessionsLoadingEpoch = -1;
}

export function markSessionsLoading(epoch: number) {
  sessionsLoadingEpoch = epoch;
}

function hasUserMovedAway(
  cur: PendingTarget,
  state: { mode: "chat" | "settings"; settingsPage: string | null },
): boolean {
  const userMovedToSettings = !cur.startedInSettings && state.mode === "settings";
  const userChangedSettingsPage =
    cur.startedInSettings &&
    state.mode === "settings" &&
    state.settingsPage !== cur.startedSettingsPage &&
    state.settingsPage !== null;
  return userMovedToSettings || userChangedSettingsPage;
}

/** 处理实时收到的 `notification_clicked` 事件；启动完成前仅暂存最新单条目标。 */
export function receiveNotificationClick(
  raw: unknown,
  connectHub: (hubId: string) => Promise<void>,
  currentEpoch: () => number,
): boolean {
  const target = normalizeNotifyTarget(raw);
  if (!target) return false;
  if (!bootstrapped) {
    const s = useMesh.getState();
    pending = {
      id: (seq += 1),
      target,
      epoch: null,
      startedInSettings: s.mode === "settings",
      startedSettingsPage: s.settingsPage,
    };
    return true;
  }
  return routeTarget(target, connectHub, currentEpoch);
}

/** 启动读完 hubs 与冷启动暂存后结算一次：早到实时事件优先于冷启动暂存，不重复执行。 */
export function resolveBootstrapNotification(
  rawCold: unknown,
  connectHub: (hubId: string) => Promise<void>,
  currentEpoch: () => number,
): boolean {
  bootstrapped = true;
  const early = pending?.epoch === null ? pending.target : null;
  pending = null;
  const target = early ?? normalizeNotifyTarget(rawCold);
  if (!target) return false;
  return routeTarget(target, connectHub, currentEpoch);
}

/** 复用现有 `list_sessions` 就绪点：校验代际号、配对有效性与用户后发操作后应用定位。 */
export function applyNotificationOnSessionsReady(
  hubId: string | null,
  epoch: number,
  isEpoch: (e: number) => boolean,
): string | null {
  if (sessionsLoadingEpoch === epoch) sessionsLoadingEpoch = -1;
  if (!pending || !hubId) return null;
  if (pending.target.hubId !== hubId || pending.epoch !== epoch || !isEpoch(epoch)) return null;
  const cur = pending;
  const state = useMesh.getState();
  if (hasUserMovedAway(cur, state)) {
    pending = null;
    return null;
  }
  return resolvePendingOnCurrentHub(cur, true);
}

/** 实时收到 `session_updated` 后复查暂未命中的待定位会话，出现后立即自动打开。 */
export function applyNotificationOnSessionsUpdated(
  hubId: string | null,
  epoch: number,
  isEpoch: (e: number) => boolean,
): string | null {
  if (!pending || !hubId || !pending.target.sessionId) return null;
  if (pending.target.hubId !== hubId || pending.epoch !== epoch || !isEpoch(epoch)) return null;
  const cur = pending;
  const state = useMesh.getState();
  if (hasUserMovedAway(cur, state)) {
    pending = null;
    return null;
  }
  return resolvePendingOnCurrentHub(cur, false);
}

function routeTarget(
  target: NotifyTarget,
  connectHub: (hubId: string) => Promise<void>,
  currentEpoch: () => number,
): boolean {
  const state = useMesh.getState();
  if (pending && hasUserMovedAway(pending, state)) pending = null;
  // 同一条点击仍在等待或尚未被对话视图消费时忽略重复触达；若已连上则兜底消费，若已退回断开且非永久错误则允许重试切 Hub。
  if (sameTarget(pending?.target, target)) {
    const epoch = currentEpoch();
    if (
      pending &&
      state.hubId === target.hubId &&
      state.connection.state === "connected" &&
      sessionsLoadingEpoch !== epoch &&
      pending.epoch === epoch
    ) {
      return resolvePendingOnCurrentHub(pending, true) !== null;
    }
    if (pending && state.connection.state === "disconnected") {
      if (
        state.connection.reason !== null &&
        isPermanentConnectError(state.connection.reason.code)
      ) {
        alertError(state.connection.reason);
        pending = null;
        return false;
      }
      startSwitch(pending, connectHub, currentEpoch);
      return true;
    }
    return false;
  }
  if (sameTarget(state.notificationTarget, target)) {
    // 用户在未消费定位目标时切去设置页或弹窗，再点同一通知时应带回对话视图而非死锁忽略。
    if (state.mode !== "chat" || state.dialog !== null || state.lightbox !== null) {
      useMesh.setState({
        mode: "chat",
        settingsPage: null,
        narrowView: "chat",
        dialog: null,
        lightbox: null,
      });
      return true;
    }
    return false;
  }
  if (!state.hubs.some((h) => h.hubId === target.hubId)) return false;

  const id = (seq += 1);
  if (state.hubId === target.hubId) {
    const epoch = currentEpoch();
    if (state.connection.state === "connected" && sessionsLoadingEpoch !== epoch) {
      const cur: PendingTarget = {
        id,
        target,
        epoch,
        startedInSettings: state.mode === "settings",
        startedSettingsPage: state.settingsPage,
      };
      pending = cur;
      resolvePendingOnCurrentHub(cur, true);
      return true;
    }
    if (
      state.connection.state === "disconnected" &&
      state.connection.reason !== null &&
      isPermanentConnectError(state.connection.reason.code)
    ) {
      alertError(state.connection.reason);
      pending = null;
      return false;
    }
    pending = {
      id,
      target,
      epoch,
      startedInSettings: state.mode === "settings",
      startedSettingsPage: state.settingsPage,
    };
    if (state.connection.state === "disconnected") startSwitch(pending, connectHub, currentEpoch);
    return true;
  }

  pending = {
    id,
    target,
    epoch: null,
    startedInSettings: state.mode === "settings",
    startedSettingsPage: state.settingsPage,
  };
  startSwitch(pending, connectHub, currentEpoch);
  return true;
}

function startSwitch(
  item: PendingTarget,
  connectHub: (hubId: string) => Promise<void>,
  currentEpoch: () => number,
) {
  const promise = connectHub(item.target.hubId);
  if (pending?.id === item.id) item.epoch = currentEpoch();
  void promise.catch((err) => {
    if (pending?.id !== item.id) return;
    // 瞬时断网/超时保留 pending 等自动重连；仅在未切入目标主机或永久鉴权/协议拒绝时清除。
    const switched = useMesh.getState().hubId === item.target.hubId;
    if (!switched || isPermanentConnectError(toError(err).code)) {
      pending = null;
    }
  });
}

function resolvePendingOnCurrentHub(cur: PendingTarget, allowListFallback: boolean): string | null {
  const state = useMesh.getState();
  const { id, target } = cur;
  if (state.hubId !== target.hubId || !state.hubs.some((h) => h.hubId === target.hubId)) {
    pending = null;
    return null;
  }
  const session = target.sessionId
    ? state.sessions.find((s) => s.id === target.sessionId)
    : undefined;
  if (!session) {
    if (!target.sessionId) {
      pending = null;
      if (allowListFallback) fallbackToList();
      return null;
    }
    if (allowListFallback && !cur.fallbackShown) {
      fallbackToList();
      toast("未找到目标会话", "alert");
      pending = {
        ...cur,
        startedInSettings: false,
        startedSettingsPage: null,
        fallbackShown: true,
      };
    }
    return null;
  }
  pending = null;
  touchTimeline(session.id);
  // 点击通知主动进入目标会话时与侧栏点选一致：撤回该会话通知条、退出最大化工作区并标已读，绝不自动审批、提问或发言。
  dismissNotifyToastsForSession(target.hubId, session.id);
  if (usePrefs.getState().panelMaximized) {
    usePrefs.getState().set({ panelMaximized: false });
  }
  const prev = useMesh.getState();
  const nextInsert =
    prev.activeId !== session.id && prev.composerInsert?.sessionId !== session.id
      ? takePendingComposerInsert(session.id)
      : undefined;
  useMesh.setState((s) => {
    const switching = s.activeId !== session.id;
    return {
      ...stashCurrentNewChat(s),
      activeId: session.id,
      newChat: null,
      mode: "chat",
      settingsPage: null,
      narrowView: "chat",
      dialog: null,
      lightbox: null,
      ...(switching && s.fileOpenRequest?.sessionId !== session.id
        ? { fileOpenRequest: null }
        : {}),
      ...(switching && s.gitCommitRequest?.sessionId !== session.id
        ? { gitCommitRequest: null }
        : {}),
      ...(nextInsert !== undefined ? { composerInsert: nextInsert } : {}),
      notificationTarget: { ...target, id, sessionId: session.id },
    };
  });
  void markSessionRead(session.id, { allowHidden: true });
  void ensureLoaded(session.id);
  return session.id;
}

function fallbackToList() {
  // 汇总通知或暂未出现在列表中的会话：先退化至会话列表，保留草稿，不自动创建或重开。
  useMesh.setState({
    mode: "chat",
    settingsPage: null,
    narrowView: "list",
    dialog: null,
    lightbox: null,
    notificationTarget: null,
  });
}
