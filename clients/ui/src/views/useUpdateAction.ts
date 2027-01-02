// 更新横幅与关于页共用：错误分阶段识别、安装与中断确认（actionPhase 单一真源由 state/updater.ts 维护）。

import { useEffect, useState } from "react";
import type { InstallUpdateOptions, LocalHubStatus, UpdateState } from "../bridge/interface";
import { isOnThisMachine } from "../state/localHub";
import { runningWorkOf, type RunningWork } from "../state/sessionIndex";
import { useMesh } from "../state/store";
import {
  cancelDeferredUpdate,
  installUpdate,
  isInstallNotAppliedError,
  useUpdater,
  type UpdateActionPhase,
} from "../state/updater";

type UpdateErrorPhase = "not_applied" | "check" | "download";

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

/** 从更新状态中安全读取可选协议版本号（兼容 error 态后续携带 protocolVersion 字段）。 */
function readUpdateProtocolVersion(update: UpdateState): number | null {
  if (update.status === "ready" || update.status === "available") {
    return update.protocolVersion ?? null;
  }
  if (update.status === "error" && "protocolVersion" in update) {
    const proto = (update as { protocolVersion?: unknown }).protocolVersion;
    return typeof proto === "number" && Number.isFinite(proto) ? proto : null;
  }
  return null;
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
  const actionPhase = useUpdater((s) => s.actionPhase);
  const localHub = useMesh((s) => s.localHub);
  const { work, live } = useLocalWork();
  const [confirmFor, setConfirmFor] = useState<string | null>(null);

  const errorPhase: UpdateErrorPhase | null =
    update.status === "error" ? classifyUpdateError(update, actionPhase) : null;
  const errorMessage =
    update.status === "error" && errorPhase ? formatUpdateError(update, errorPhase) : null;
  const canRetryInstall =
    update.status === "error" &&
    errorPhase === "download" &&
    !update.message.includes("请先检查更新") &&
    !update.message.includes("官方发布仓库");
  const canInstall = update.status === "ready" || update.status === "available" || canRetryInstall;

  // 只有原生包与运行中的本机 Hub 协议不同，才需要重启 Hub；其余更新都不影响任务。
  const releaseProto = readUpdateProtocolVersion(update);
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
