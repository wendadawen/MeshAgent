// 更新横幅与关于页共用：错误提示、安装与中断确认（失败原因由原生端给出）。

import { useEffect, useState } from "react";
import type { InstallUpdateOptions, LocalHubStatus, UpdateState } from "../bridge/interface";
import { isOnThisMachine } from "../state/localHub";
import { runningWorkOf, type RunningWork } from "../state/sessionIndex";
import { useMesh } from "../state/store";
import { cancelDeferredUpdate, installUpdate, useUpdater } from "../state/updater";

type UpdateErrorPhase = "not_applied" | "check" | "download";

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

/** 重启本机 Hub 会中断的任务；`total` 为 null 表示本机没有给出任务数。 */
export interface LocalWork {
  total: number | null;
  /** 会话与后台命令都有时的分项，如「2 个会话 · 1 个后台命令」。 */
  detail: string | null;
}

/** 手机没有本机 Hub，更新应用不影响电脑上的任务；正连着本机 Hub 时以实时会话为准。 */
export function resolveLocalWork(params: {
  localHub: Pick<LocalHubStatus, "running" | "activeSessions" | "activeBgTasks">;
  /** 正连着本机 Hub 且会话已加载时的实时任务，否则为 null。 */
  live: RunningWork | null;
}): LocalWork {
  const { localHub, live } = params;
  if (!localHub.running) return { total: 0, detail: null };
  const sessions = live?.sessions ?? localHub.activeSessions;
  const bgTasks = live?.commands ?? localHub.activeBgTasks;
  if (sessions === undefined || bgTasks === undefined) return { total: null, detail: null };
  return {
    total: sessions + bgTasks,
    detail: sessions > 0 && bgTasks > 0 ? `${sessions} 个会话 · ${bgTasks} 个后台命令` : null,
  };
}

/** 本机 Hub 当前的任务（横幅、关于页与 Hub 服务页共用同一口径）。 */
export function useLocalWork(): { work: LocalWork; live: RunningWork | null } {
  const localHub = useMesh((s) => s.localHub);
  const live = useMesh((s) =>
    s.connection.state === "connected" &&
    s.sessions.length > 0 &&
    isOnThisMachine(s.hubs.find((h) => h.hubId === s.hubId))
      ? runningWorkOf(s.sessions)
      : null,
  );
  return { work: resolveLocalWork({ localHub, live }), live };
}

/** 更新的安装、重试与会中断任务时的确认。 */
export function useUpdateAction() {
  const update = useUpdater((s) => s.state);
  const checking = useUpdater((s) => s.checking);
  const installing = useUpdater((s) => s.installing);
  const localHub = useMesh((s) => s.localHub);
  const { work, live } = useLocalWork();
  const [confirmFor, setConfirmFor] = useState<string | null>(null);

  // 安装失败与下载失败的提示和重试方式相同。
  const errorPhase: UpdateErrorPhase | null =
    update.status !== "error" ? null : update.reason === "install" ? "download" : update.reason;
  const errorMessage =
    update.status === "error" && errorPhase ? formatUpdateError(update, errorPhase) : null;
  const canInstall =
    update.status === "ready" || update.status === "available" || errorPhase === "download";

  // 只有原生包与运行中的本机 Hub 协议不同，才需要重启 Hub；其余更新都不影响任务。
  const releaseProto = "protocolVersion" in update ? (update.protocolVersion ?? null) : null;
  const hubProto = localHub.protocolVersion ?? null;
  const isUiHotUpdate = "updateKind" in update && update.updateKind === "ui";
  const restartsHub =
    !isUiHotUpdate &&
    localHub.running &&
    releaseProto !== null &&
    hubProto !== null &&
    releaseProto !== hubProto;
  const waiting = update.status === "waiting_idle";
  const needsConfirm = waiting || (canInstall && restartsHub && work.total !== 0);

  // 确认只对发起时的那次更新有效：版本或状态变了、任务跑完了就自动收起。
  const targetKey = `${update.status}:${"version" in update ? update.version : ""}`;
  const confirming = needsConfirm && confirmFor === targetKey;
  useEffect(() => {
    if (confirmFor && !confirming) setConfirmFor(null);
  }, [confirmFor, confirming]);

  const busy = installing || checking;
  const localSessionsBusy = live?.sessions ? { localSessionsBusy: live.sessions } : {};
  const install = (options?: InstallUpdateOptions) => {
    if (!busy) void installUpdate(options);
  };
  const requestInstall = () => {
    if (busy || !(canInstall || waiting)) return;
    if (needsConfirm) setConfirmFor(targetKey);
    else install(localSessionsBusy);
  };

  return {
    update,
    busy,
    errorMessage,
    canInstall,
    requestInstall,
    cancelDeferred: () => {
      if (!busy) void cancelDeferredUpdate();
    },
    /** 展示 `InterruptDialog` 所需的属性；不需要确认时为 null。 */
    confirm: confirming
      ? {
          work: waiting ? { total: update.activeWork, detail: null } : work,
          disabled: busy,
          onClose: () => setConfirmFor(null),
          onNow: () => install({ forceHubRestart: true }),
          onDefer: waiting ? undefined : () => install({ deferIfBusy: true, ...localSessionsBusy }),
        }
      : null,
  };
}
