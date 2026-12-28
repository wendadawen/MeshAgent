// 更新横幅与关于页共用的更新状态机、错误分阶段识别、重启确认与说明展开逻辑（actionPhase 单一真源由 state/updater.ts 维护）。

import { useEffect, useState } from "react";
import type { InstallUpdateOptions, UpdateState } from "../bridge/interface";
import { isOnThisMachine } from "../state/localHub";
import { useMesh } from "../state/store";
import {
  cancelDeferredUpdate,
  checkForUpdates,
  countActiveSessions,
  installUpdate,
  isInstallNotAppliedError,
  useUpdater,
  type UpdateActionPhase,
} from "../state/updater";

type UpdateErrorPhase = "not_applied" | "check" | "download";

const LONG_NOTES_CHARS = 120;
const LONG_NOTES_LINES = 3;
const DOWNLOAD_ERR_RE = /下载|安装|写入|缓存目录|只读|写权限|SHA-256|安装包|更新包|APK/i;
const CHECK_ERR_RE = /检查更新|更新清单|公钥|探测失败/i;

/** 判定更新错误归属阶段：防循环未生效 / 检查阶段 / 下载安装阶段（默认读取 store 单一真源 actionPhase）。 */
export function classifyUpdateError(
  update: Extract<UpdateState, { status: "error" }>,
  phaseHint: UpdateActionPhase | null = useUpdater.getState().actionPhase,
): UpdateErrorPhase {
  if (isInstallNotAppliedError(update)) return "not_applied";
  if (phaseHint === "download" || phaseHint === "install") return "download";
  if (phaseHint === "check") return "check";
  if (DOWNLOAD_ERR_RE.test(update.message) && !CHECK_ERR_RE.test(update.message)) {
    return "download";
  }
  return "check";
}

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

/** 手动检查更新（阶段仅在真正进入 checking 或写回新 error 时由 updater store 更新）。 */
export function triggerCheckForUpdates(): Promise<void> {
  return checkForUpdates();
}

/** 手动下载/安装更新（阶段与 dismissedVersion 清理均由 updater store 单源维护）。 */
export function triggerInstallUpdate(options?: InstallUpdateOptions): Promise<void> {
  return installUpdate(options);
}

/** 取消已预约的「空闲后自动更新」。 */
export function triggerCancelDeferredUpdate(): Promise<void> {
  return cancelDeferredUpdate();
}

/** 统一管理活跃会话二次确认、无断流热更新分流、协议不兼容空闲预约、更新说明展开与分阶段错误重试。 */
export function useUpdateAction() {
  const update = useUpdater((s) => s.state);
  const checking = useUpdater((s) => s.checking);
  const installing = useUpdater((s) => s.installing);
  const actionPhase = useUpdater((s) => s.actionPhase);
  const activeCount = useMesh((s) => countActiveSessions(s.sessions));
  const localHub = useMesh((s) => s.localHub);
  const isLocalHubActive = useMesh((s) => {
    const cur = s.hubs.find((h) => h.hubId === s.hubId);
    return isOnThisMachine(cur);
  });
  const [notesOpenFor, setNotesOpenFor] = useState<string | null>(null);
  const [confirmFor, setConfirmFor] = useState<string | null>(null);

  const hubActiveWork = localHub.running
    ? (localHub.activeSessions ?? 0) + (localHub.activeBgTasks ?? 0)
    : 0;
  const localSessionsBusy = isLocalHubActive ? activeCount : 0;
  const activeWork = Math.max(activeCount, hubActiveWork);
  const releaseProto =
    update.status === "ready" || update.status === "available"
      ? (update.protocolVersion ?? null)
      : null;
  const hubProto = localHub.protocolVersion ?? null;
  const protocolMismatch = Boolean(
    releaseProto !== null && hubProto !== null && releaseProto !== hubProto,
  );
  // 桌面端本机 Hub 正在运行且协议兼容时，安装仅重启前端窗口、保留后台任务不断流。
  const canPreserveLocalHub = Boolean(localHub.supported && localHub.running && !protocolMismatch);
  const canDeferUntilIdle = Boolean(localHub.supported && localHub.running && protocolMismatch);

  const errorPhase: UpdateErrorPhase | null =
    update.status === "error" ? classifyUpdateError(update, actionPhase) : null;
  const errorMessage =
    update.status === "error" && errorPhase ? formatUpdateError(update, errorPhase) : null;
  const canRetryInstall =
    update.status === "error" &&
    errorPhase === "download" &&
    !update.message.includes("请先检查更新") &&
    !update.message.includes("官方发布仓库");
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
      localHub.supported
        ? { forceHubRestart: true, ...(localSessionsBusy > 0 ? { localSessionsBusy } : {}) }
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

  const primaryLabel = update.status === "ready" ? "立即重启更新" : "立即更新";
  const confirmNote = canDeferUntilIdle
    ? `本次更新需重启后台，当前有 ${activeWork} 个任务运行中`
    : `当前有 ${activeCount} 个会话正在运行，重启将中断当前轮次`;

  return {
    update,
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
