// 更新横幅与关于页共用的更新状态机、错误分阶段识别、重启确认与说明展开逻辑（失败原因由原生端给出）。

import { useEffect, useState } from "react";
import type { InstallUpdateOptions, LocalHubStatus, UpdateState } from "../bridge/interface";
import { isOnThisMachine } from "../state/localHub";
import { useMesh } from "../state/store";
import {
  cancelDeferredUpdate,
  checkForUpdates,
  countActiveSessions,
  installUpdate,
  useUpdater,
} from "../state/updater";

type UpdateErrorPhase = "not_applied" | "check" | "download";

const LONG_NOTES_CHARS = 120;
const LONG_NOTES_LINES = 3;

/** 按阶段格式化错误提示文案（防循环提示保留原生全文，避免重复拼接同类失败前缀）。 */
function formatUpdateError(
  update: Extract<UpdateState, { status: "error" }>,
  phase: UpdateErrorPhase,
): string {
  const msg = update.message.trim();
  if (phase === "not_applied") return msg;
  const prefix = phase === "download" ? "下载更新失败" : "检查更新失败";
  if (
    msg === prefix ||
    msg.startsWith(`${prefix}：`) ||
    msg.startsWith(`${prefix}:`) ||
    (phase === "download" && /^下载(?:安装)?更新失败(?:[：:]|$)/.test(msg))
  ) {
    return msg;
  }
  return `${prefix}：${msg}`;
}

/** 手动检查更新。 */
export function triggerCheckForUpdates(): Promise<void> {
  return checkForUpdates();
}

/** 手动下载/安装更新。 */
export function triggerInstallUpdate(options?: InstallUpdateOptions): Promise<void> {
  return installUpdate(options);
}

/** 取消已预约的「空闲后自动更新」。 */
export function triggerCancelDeferredUpdate(): Promise<void> {
  return cancelDeferredUpdate();
}

/** 按活跃会话数与后台任务数生成准确的中断提示，避免后台任务运行时误报「0 个会话」。 */
export function formatActiveWorkNote(
  sessionWork: number,
  bgTasks: number,
  actionLabel = "重启",
): string {
  if (sessionWork > 0 && bgTasks > 0) {
    return `当前有 ${sessionWork} 个会话与 ${bgTasks} 个后台任务正在运行，${actionLabel}将中断当前工作`;
  }
  if (bgTasks > 0) {
    return `当前有 ${bgTasks} 个后台任务正在运行，${actionLabel}将中断当前任务`;
  }
  return `当前有 ${sessionWork} 个会话正在运行，${actionLabel}将中断当前轮次`;
}

/** 计算本机 Hub 重启会中断的活跃工作数（直连本机且已拉会话时采用实时 WS 会话数，绝不混入远端 Hub 或陈旧快照）。 */
export function resolveLocalActiveWork(params: {
  online: boolean;
  isLocalHubActive: boolean;
  hasLoadedSessions: boolean;
  liveActiveSessions: number;
  localHub: Pick<LocalHubStatus, "supported" | "running" | "activeSessions" | "activeBgTasks">;
}): { sessionWork: number; bgTasks: number; activeWork: number; localSessionsBusy: number } {
  const { online, isLocalHubActive, hasLoadedSessions, liveActiveSessions, localHub } = params;
  const bgTasks = localHub.running ? (localHub.activeBgTasks ?? 0) : 0;
  const liveLocal = isLocalHubActive && online;
  const sessionWork = liveLocal
    ? hasLoadedSessions
      ? liveActiveSessions
      : Math.max(liveActiveSessions, localHub.running ? (localHub.activeSessions ?? 0) : 0)
    : localHub.running
      ? (localHub.activeSessions ?? 0)
      : !localHub.supported
        ? liveActiveSessions
        : 0;
  const localSessionsBusy = isLocalHubActive ? sessionWork : 0;
  return {
    sessionWork,
    bgTasks,
    activeWork: sessionWork + bgTasks,
    localSessionsBusy,
  };
}

/** 统一管理活跃会话二次确认、无断流热更新分流、协议不兼容空闲预约、更新说明展开与分阶段错误重试。 */
export function useUpdateAction() {
  const update = useUpdater((s) => s.state);
  const checking = useUpdater((s) => s.checking);
  const installing = useUpdater((s) => s.installing);
  const online = useMesh((s) => s.connection.state === "connected");
  const hasLoadedSessions = useMesh((s) => s.sessions.length > 0);
  const activeCount = useMesh((s) => countActiveSessions(s.sessions));
  const localHub = useMesh((s) => s.localHub);
  const isLocalHubActive = useMesh((s) => {
    const cur = s.hubs.find((h) => h.hubId === s.hubId);
    return isOnThisMachine(cur);
  });
  const [notesOpenFor, setNotesOpenFor] = useState<string | null>(null);
  const [confirmFor, setConfirmFor] = useState<string | null>(null);

  const { sessionWork, bgTasks, activeWork, localSessionsBusy } = resolveLocalActiveWork({
    online,
    isLocalHubActive,
    hasLoadedSessions,
    liveActiveSessions: activeCount,
    localHub,
  });

  // 安装失败与下载失败的提示和重试方式相同。
  const errorPhase: UpdateErrorPhase | null =
    update.status !== "error" ? null : update.reason === "install" ? "download" : update.reason;
  const errorMessage =
    update.status === "error" && errorPhase ? formatUpdateError(update, errorPhase) : null;
  const releaseProto = "protocolVersion" in update ? (update.protocolVersion ?? null) : null;
  const hubProto = localHub.protocolVersion ?? null;
  const protocolMismatch = Boolean(
    releaseProto !== null && hubProto !== null && releaseProto !== hubProto,
  );
  const isUiHotUpdate = "updateKind" in update && update.updateKind === "ui";
  // 共享前端热更不重启应用/后台；原生包在协议兼容时仅重启前端窗口、保留后台任务不断流。
  const canPreserveLocalHub =
    isUiHotUpdate || Boolean(localHub.supported && localHub.running && !protocolMismatch);
  const canDeferUntilIdle =
    !isUiHotUpdate && Boolean(localHub.supported && localHub.running && protocolMismatch);
  const canRetryInstall = errorPhase === "download";
  const canConfirmInstall =
    update.status === "ready" || update.status === "available" || canRetryInstall;

  const targetKey =
    update.status === "ready" || update.status === "available"
      ? `ver:${update.version}`
      : update.status === "error"
        ? `err:${errorPhase ?? "unknown"}:${canRetryInstall ? 1 : 0}:${update.message}`
        : null;

  useEffect(() => {
    if (confirmFor && confirmFor !== targetKey) setConfirmFor(null);
    if (notesOpenFor && notesOpenFor !== targetKey) setNotesOpenFor(null);
  }, [targetKey, confirmFor, notesOpenFor]);

  useEffect(() => {
    if ((activeWork === 0 || canPreserveLocalHub) && confirmFor) setConfirmFor(null);
  }, [activeWork, canPreserveLocalHub, confirmFor]);

  const notes =
    (update.status === "ready" || update.status === "available") && update.notes?.trim()
      ? update.notes.trim()
      : null;
  const isLongNotes =
    notes !== null &&
    (notes.length > LONG_NOTES_CHARS || notes.split("\n").length > LONG_NOTES_LINES);
  const notesExpanded = notes !== null && (!isLongNotes || notesOpenFor === targetKey);
  const needsConfirm = activeWork > 0 && !canPreserveLocalHub;
  const confirming =
    targetKey !== null && confirmFor === targetKey && needsConfirm && canConfirmInstall;

  const requestInstall = () => {
    if (installing || checking || !targetKey || !canConfirmInstall) return;
    if (needsConfirm) {
      setConfirmFor(targetKey);
      return;
    }
    setConfirmFor(null);
    void triggerInstallUpdate(
      canPreserveLocalHub && localSessionsBusy > 0 ? { localSessionsBusy } : undefined,
    );
  };

  const confirmInstall = () => {
    if (installing || checking || !canConfirmInstall) return;
    setConfirmFor(null);
    void triggerInstallUpdate(
      localHub.supported && !isUiHotUpdate
        ? { forceHubRestart: true, ...(localSessionsBusy > 0 ? { localSessionsBusy } : {}) }
        : localSessionsBusy > 0
          ? { localSessionsBusy }
          : undefined,
    );
  };

  const deferInstall = () => {
    if (installing || checking || !canConfirmInstall) return;
    setConfirmFor(null);
    void triggerInstallUpdate({
      deferIfBusy: true,
      ...(localSessionsBusy > 0 ? { localSessionsBusy } : {}),
    });
  };

  const forceInstallNow = () => {
    if (installing || checking) return;
    setConfirmFor(null);
    void triggerInstallUpdate({ forceHubRestart: true });
  };

  const cancelDeferred = () => {
    if (installing || checking) return;
    void triggerCancelDeferredUpdate();
  };

  const cancelConfirm = () => {
    if (installing || checking) return;
    setConfirmFor(null);
  };

  const toggleNotes = () => {
    if (!targetKey) return;
    setNotesOpenFor((cur) => (cur === targetKey ? null : targetKey));
  };

  const primaryLabel = isUiHotUpdate
    ? "立即更新"
    : update.status === "ready"
      ? "立即重启更新"
      : "立即更新";
  const confirmNote = canDeferUntilIdle
    ? `本次更新需重启后台，当前有 ${activeWork} 个任务运行中`
    : formatActiveWorkNote(sessionWork, bgTasks, "重启");

  return {
    update,
    isUiHotUpdate,
    checking,
    installing,
    activeCount,
    activeWork,
    canPreserveLocalHub,
    canDeferUntilIdle,
    notes,
    isLongNotes,
    notesExpanded,
    toggleNotes,
    confirming,
    confirmNote,
    primaryLabel,
    errorPhase,
    errorMessage,
    canRetryInstall,
    requestInstall,
    confirmInstall,
    deferInstall,
    forceInstallNow,
    cancelDeferred,
    cancelConfirm,
  };
}
