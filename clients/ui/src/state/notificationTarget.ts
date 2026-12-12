// 通知点击定位：仅保留单条待定位目标，复用现有 Hub 代际号、会话列表就绪点与对话滚动。

import type { NotifyKind, NotifyTarget } from "../bridge/interface";
import { stashCurrentNewChat } from "./drafts";
import { useMesh } from "./store";

const VALID_KINDS = new Set<NotifyKind>(["done", "failed", "approval", "question"]);

interface PendingTarget {
  id: number;
  target: NotifyTarget;
  /** 绑定所属 Hub 代际号；null 表示尚在启动阶段等待 hubs 列表。 */
  epoch: number | null;
  startedInSettings: boolean;
  startedSettingsPage: string | null;
}

let seq = 0;
let bootstrapped = false;
let pending: PendingTarget | null = null;
let sessionsLoadingEpoch = -1;

function cleanId(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

/** 仅提取白名单真实 ID，丢弃非法字段与额外属性（不含正文、路径或密钥）。 */
export function normalizeNotifyTarget(raw: unknown): NotifyTarget | null {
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

export function markSessionsLoading(epoch: number) {
  sessionsLoadingEpoch = epoch;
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
  pending = null;
  const state = useMesh.getState();
  const userMovedToSettings = !cur.startedInSettings && state.mode === "settings";
  const userChangedSettingsPage =
    cur.startedInSettings &&
    state.mode === "settings" &&
    state.settingsPage !== cur.startedSettingsPage &&
    state.settingsPage !== null;
  if (userMovedToSettings || userChangedSettingsPage) return null;
  return applyToCurrentHub(cur.id, cur.target);
}

function routeTarget(
  target: NotifyTarget,
  connectHub: (hubId: string) => Promise<void>,
  currentEpoch: () => number,
): boolean {
  // 同一条点击仍在等待或尚未被对话视图消费时忽略重复触达；不设时间窗阻止用户后续重开。
  if (
    sameTarget(pending?.target, target) ||
    sameTarget(useMesh.getState().notificationTarget, target)
  ) {
    return false;
  }
  const state = useMesh.getState();
  if (!state.hubs.some((h) => h.hubId === target.hubId)) return false;

  const id = (seq += 1);
  if (state.hubId === target.hubId) {
    const epoch = currentEpoch();
    if (state.connection.state === "connected" && sessionsLoadingEpoch !== epoch) {
      pending = null;
      applyToCurrentHub(id, target);
      return true;
    }
    if (state.connection.state === "disconnected" && state.connection.reason !== null) {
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
  void promise.catch(() => {
    if (pending?.id === item.id) pending = null;
  });
}

function applyToCurrentHub(id: number, target: NotifyTarget): string | null {
  const state = useMesh.getState();
  if (state.hubId !== target.hubId || !state.hubs.some((h) => h.hubId === target.hubId)) {
    return null;
  }
  const session = target.sessionId
    ? state.sessions.find((s) => s.id === target.sessionId)
    : undefined;
  if (!session) {
    // 汇总通知或已不存在的会话：退化至会话列表，保留草稿，不自动创建或重开。
    useMesh.setState({
      mode: "chat",
      settingsPage: null,
      narrowView: "list",
      dialog: null,
      lightbox: null,
      notificationTarget: null,
    });
    return null;
  }
  // 纯导航：复用 ChatView 既有加载与滚动逻辑，不标已读、不改草稿、不自动审批或发言。
  useMesh.setState((s) => ({
    ...stashCurrentNewChat(s),
    activeId: session.id,
    newChat: null,
    mode: "chat",
    settingsPage: null,
    narrowView: "chat",
    dialog: null,
    lightbox: null,
    notificationTarget: { ...target, id, sessionId: session.id },
  }));
  return session.id;
}
