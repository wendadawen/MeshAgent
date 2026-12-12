// 通知点击定位调度：校验已配对 Hub、去重冷启动/事件重复触达、等待切换与会话就绪、安全退化并让位给用户后发选择。

import type { ClientBridge, NotifyKind, NotifyTarget } from "../bridge/interface";
import { useMesh, type MeshState } from "./store";

const VALID_KINDS = new Set<NotifyKind>(["done", "failed", "approval", "question"]);
const DEDUP_WINDOW_MS = 2_000;

export interface NotificationNavDeps {
  connectHub: (hubId: string) => Promise<void>;
  openSession: (sessionId: string) => void;
  currentHubEpoch: () => number;
  isHubEpoch: (epoch: number) => boolean;
}

interface PendingNavigation {
  token: number;
  key: string;
  target: NotifyTarget;
  expectedEpoch: number | null;
}

let navSeq = 0;
let bootstrapped = false;
let earlyTarget: NotifyTarget | null = null;
let pendingNav: PendingNavigation | null = null;
let sessionsLoadingEpoch = -1;
let suppressStoreWatch = false;
let stopStoreWatch: (() => void) | null = null;
const recentlyHandled = new Map<string, number>();

function cleanId(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

/** 仅提取白名单真实 ID 字段，丢弃非法类型与任何额外字段（杜绝正文、路径或密钥进入状态）。 */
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

function targetKey(target: NotifyTarget): string {
  return JSON.stringify([
    target.hubId,
    target.sessionId ?? "",
    target.kind,
    target.turnId ?? "",
    target.requestId ?? "",
  ]);
}

function pruneRecent(now: number) {
  for (const [key, at] of recentlyHandled) {
    if (now - at >= DEDUP_WINDOW_MS) recentlyHandled.delete(key);
  }
}

function isDuplicate(key: string): boolean {
  if (pendingNav?.key === key) return true;
  const now = Date.now();
  pruneRecent(now);
  const prev = recentlyHandled.get(key);
  return prev !== undefined && now - prev < DEDUP_WINDOW_MS;
}

function recordHandled(key: string) {
  const now = Date.now();
  pruneRecent(now);
  recentlyHandled.set(key, now);
}

function withSuppressedWatch<T>(fn: () => T): T {
  const prev = suppressStoreWatch;
  suppressStoreWatch = true;
  try {
    return fn();
  } finally {
    suppressStoreWatch = prev;
  }
}

function syncStoreWatcher(isHubEpoch?: (epoch: number) => boolean) {
  const needed = pendingNav !== null || useMesh.getState().notificationTarget !== null;
  if (!needed) {
    stopStoreWatch?.();
    stopStoreWatch = null;
    return;
  }
  if (stopStoreWatch) return;
  stopStoreWatch = useMesh.subscribe((state, prev) => {
    if (suppressStoreWatch) return;
    handleUserStoreChange(state, prev, isHubEpoch);
  });
}

function handleUserStoreChange(
  state: MeshState,
  prev: MeshState,
  isHubEpoch?: (epoch: number) => boolean,
) {
  if (pendingNav) {
    const { target, expectedEpoch } = pendingNav;
    const hubRemoved = !state.hubs.some((h) => h.hubId === target.hubId);
    const epochChanged =
      expectedEpoch !== null && isHubEpoch !== undefined && !isHubEpoch(expectedEpoch);
    const enteredSettings = prev.mode !== "settings" && state.mode === "settings";
    const pickedSettingsPage =
      state.mode === "settings" &&
      state.settingsPage !== prev.settingsPage &&
      state.settingsPage !== null;
    const openedNewChat = state.newChat !== prev.newChat && state.newChat !== null;
    const pickedSessionManually =
      state.sessions === prev.sessions &&
      state.activeId !== prev.activeId &&
      state.activeId !== null;
    const leftChatView =
      state.mode === "chat" && prev.narrowView === "chat" && state.narrowView !== "chat";

    if (
      hubRemoved ||
      epochChanged ||
      enteredSettings ||
      pickedSettingsPage ||
      openedNewChat ||
      pickedSessionManually ||
      leftChatView
    ) {
      cancelNotificationNavigation();
      return;
    }
  }

  const activeTarget = state.notificationTarget;
  if (activeTarget) {
    const mismatchedHub =
      state.hubId !== activeTarget.hubId || !state.hubs.some((h) => h.hubId === activeTarget.hubId);
    const leftSession =
      state.mode !== "chat" ||
      state.newChat !== null ||
      state.activeId !== activeTarget.sessionId ||
      (prev.narrowView === "chat" && state.narrowView !== "chat");
    if (mismatchedHub || leftSession) {
      withSuppressedWatch(() => {
        useMesh.setState({ notificationTarget: null });
      });
      syncStoreWatcher(isHubEpoch);
    }
  }
}

/** 连接重启或停止时清空所有通知导航状态，防止跨连接周期串台。 */
export function resetNotificationNavigation() {
  bootstrapped = false;
  earlyTarget = null;
  pendingNav = null;
  sessionsLoadingEpoch = -1;
  recentlyHandled.clear();
  stopStoreWatch?.();
  stopStoreWatch = null;
  if (useMesh.getState().notificationTarget !== null) {
    withSuppressedWatch(() => {
      useMesh.setState({ notificationTarget: null });
    });
  }
}

/** 用户主动选择会话、新建、切 Hub 或切进设置时立即取消未完成的通知定位。 */
export function cancelNotificationNavigation() {
  pendingNav = null;
  if (useMesh.getState().notificationTarget !== null) {
    withSuppressedWatch(() => {
      useMesh.setState({ notificationTarget: null });
    });
  }
  syncStoreWatcher();
}

/** 移除指定 Hub 时取消归属该 Hub 的待执行或待消费定位，绝不落到默认主机。 */
export function cancelNotificationNavigationForHub(hubId: string) {
  if (earlyTarget?.hubId === hubId) earlyTarget = null;
  if (pendingNav?.target.hubId === hubId) pendingNav = null;
  if (useMesh.getState().notificationTarget?.hubId === hubId) {
    withSuppressedWatch(() => {
      useMesh.setState({ notificationTarget: null });
    });
  }
  syncStoreWatcher();
}

/** 指定连接代际失败或被拒时取消该代际等待中的定位，防止未来重连误重放。 */
export function cancelNotificationNavigationForEpoch(epoch: number) {
  if (pendingNav && pendingNav.expectedEpoch === epoch) {
    pendingNav = null;
    syncStoreWatcher();
  }
}

/** 对话滚动器消费完一次性定位目标后清除状态，避免流式输出或重连重放。 */
export function consumeNotificationTarget(id: number) {
  if (useMesh.getState().notificationTarget?.id !== id) return;
  withSuppressedWatch(() => {
    useMesh.setState({ notificationTarget: null });
  });
  syncStoreWatcher();
}

/** 标记指定代际正在拉取会话列表。 */
export function markHubSessionsLoading(epoch: number) {
  sessionsLoadingEpoch = epoch;
}

/** 会话列表拉取失败时释放该代际的待定位状态，避免悬空等待或重连误重放。 */
export function markHubSessionsFailed(epoch: number) {
  if (sessionsLoadingEpoch === epoch) sessionsLoadingEpoch = -1;
  cancelNotificationNavigationForEpoch(epoch);
}

/** 会话列表拉取完成后，若当前正等待该 Hub 就绪则立即执行定位。 */
export function markHubSessionsSynced(
  hubId: string | null,
  epoch: number,
  deps: NotificationNavDeps,
) {
  if (sessionsLoadingEpoch === epoch) sessionsLoadingEpoch = -1;
  if (!hubId || !pendingNav) return;
  if (pendingNav.target.hubId !== hubId) return;
  if (pendingNav.expectedEpoch !== epoch || !deps.isHubEpoch(epoch)) return;
  applyNavigationTarget(pendingNav, deps);
}

/** 启动完成后读取冷启动暂存目标并与早到事件去重；若接管首次 Hub 连接则返回 true。 */
export async function handleBootstrapNotification(
  b: ClientBridge,
  isCurrentGen: () => boolean,
  deps: NotificationNavDeps,
): Promise<boolean> {
  const rawCold = await b.takePendingNotification?.().catch(() => null);
  if (!isCurrentGen()) return false;
  bootstrapped = true;
  const cold = normalizeNotifyTarget(rawCold);
  const chosen = earlyTarget ?? cold;
  earlyTarget = null;
  if (!chosen) return false;
  return dispatchNotificationTarget(chosen, deps);
}

/** 处理实时收到的 `notification_clicked` 桥接事件。 */
export function handleNotificationClick(raw: unknown, deps: NotificationNavDeps): boolean {
  const target = normalizeNotifyTarget(raw);
  if (!target) return false;
  if (!bootstrapped) {
    earlyTarget = target;
    return true;
  }
  return dispatchNotificationTarget(target, deps);
}

function dispatchNotificationTarget(target: NotifyTarget, deps: NotificationNavDeps): boolean {
  const key = targetKey(target);
  if (isDuplicate(key)) return false;

  const state = useMesh.getState();
  if (!state.hubs.some((h) => h.hubId === target.hubId)) {
    // 已移除或未知来源：静默忽略且记入去重窗口，绝不打开错误主机，也不影响当前设置/草稿。
    recordHandled(key);
    return false;
  }

  recordHandled(key);
  const token = (navSeq += 1);
  const nav: PendingNavigation = { token, key, target, expectedEpoch: null };
  pendingNav = nav;
  syncStoreWatcher(deps.isHubEpoch);

  const sameHub = state.hubId === target.hubId;
  if (sameHub) {
    const epoch = deps.currentHubEpoch();
    nav.expectedEpoch = epoch;
    if (state.connection.state === "connected" && sessionsLoadingEpoch !== epoch) {
      applyNavigationTarget(nav, deps);
      return true;
    }
    if (state.connection.state === "disconnected") {
      if (state.connection.reason !== null) {
        pendingNav = null;
        syncStoreWatcher(deps.isHubEpoch);
        return false;
      }
      startHubSwitch(nav, deps);
      return true;
    }
    // 正在连接、重连或拉取当前 Hub 会话列表：等待真实会话就绪事件。
    return true;
  }

  startHubSwitch(nav, deps);
  return true;
}

function startHubSwitch(nav: PendingNavigation, deps: NotificationNavDeps) {
  const promise = withSuppressedWatch(() => deps.connectHub(nav.target.hubId));
  if (pendingNav?.token === nav.token) {
    nav.expectedEpoch = deps.currentHubEpoch();
  }
  void promise.catch(() => {
    if (pendingNav?.token === nav.token) {
      pendingNav = null;
      syncStoreWatcher(deps.isHubEpoch);
    }
  });
}

function applyNavigationTarget(nav: PendingNavigation, deps: NotificationNavDeps) {
  if (pendingNav?.token === nav.token) pendingNav = null;

  const state = useMesh.getState();
  const { target } = nav;
  if (state.hubId !== target.hubId || !state.hubs.some((h) => h.hubId === target.hubId)) {
    syncStoreWatcher(deps.isHubEpoch);
    return;
  }

  const session = target.sessionId
    ? state.sessions.find((s) => s.id === target.sessionId)
    : undefined;

  if (!session) {
    // 汇总通知或已不存在的会话：退化至会话列表，不自动创建/重开，不丢草稿。
    withSuppressedWatch(() => {
      useMesh.setState({
        mode: "chat",
        settingsPage: null,
        narrowView: "list",
        dialog: null,
        lightbox: null,
        notificationTarget: null,
      });
    });
    syncStoreWatcher(deps.isHubEpoch);
    return;
  }

  // 纯导航：写入一次性定位目标并复用既有会话选择与加载，不标已读、不改草稿、不自动审批或发言。
  withSuppressedWatch(() => {
    useMesh.setState({
      notificationTarget: {
        ...target,
        id: nav.token,
        sessionId: session.id,
      },
      settingsPage: null,
      dialog: null,
      lightbox: null,
    });
    deps.openSession(session.id);
  });
  syncStoreWatcher(deps.isHubEpoch);
}
