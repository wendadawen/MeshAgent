// 应用内更新状态与操作：启动时按配置静默检查，发现新版本后提示用户确认再下载安装。

import { create } from "zustand";
import type {
  ClientBridge,
  InstallUpdateOptions,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateKind,
  UpdateState,
} from "../bridge/interface";
import { errorText, reportActionError, toError } from "./errors";
import { countActiveSessionsCached } from "./sessionIndex";
import { toast } from "./store";
import type { SessionStatus } from "./types";

export type UpdateActionPhase = "check" | "download" | "install";

interface UpdaterStore {
  supported: boolean;
  state: UpdateState;
  config: UpdateConfig;
  dismissedVersion: string | null;
  checking: boolean;
  installing: boolean;
  /** 最近一次真正进入运行或写回新 error 态的更新操作阶段（单一真源，避免跨阶段串味）。 */
  actionPhase: UpdateActionPhase | null;
}

function resolveRejectMessage(err: unknown): string {
  const detail = toError(err).detail.trim();
  return detail || errorText(err);
}

function clearsDismissedOnEvent(update: UpdateState): boolean {
  return (
    update.status === "checking" ||
    update.status === "downloading" ||
    update.status === "installing" ||
    update.status === "ready" ||
    update.status === "waiting_idle" ||
    update.status === "idle" ||
    update.status === "up_to_date"
  );
}

function isActiveUpdateOperation(status: UpdateState["status"]): boolean {
  return (
    status === "downloading" ||
    status === "installing" ||
    status === "ready" ||
    status === "waiting_idle"
  );
}

function isProtectedFromAutoCheck(status: UpdateState["status"]): boolean {
  return status === "available" || isActiveUpdateOperation(status);
}

function nextActionPhase(
  prev: UpdateActionPhase | null,
  update: UpdateState,
  installing: boolean,
): UpdateActionPhase | null {
  if (update.status === "checking") return "check";
  if (update.status === "downloading") return "download";
  if (update.status === "installing") return "install";
  if (update.status === "error") {
    if (isInstallNotAppliedError(update)) return null;
    if (prev) return prev;
    return installing ? "download" : null;
  }
  return null;
}

/** 统计当前处于运行或等待审批状态的未归档会话数，用于重启更新前提醒（WeakMap 按数组引用缓存）。 */
export function countActiveSessions(
  sessions: readonly { status: SessionStatus; archived?: boolean }[],
): number {
  return countActiveSessionsCached(sessions);
}

/** 识别「上次更新未生效」（如只读 DMG）防循环提示，避免被静默检查逻辑吞掉。 */
export function isInstallNotAppliedError(state: UpdateState): boolean {
  return state.status === "error" && state.message.includes("未生效");
}

const DEFAULT_CONFIG: UpdateConfig = {
  mode: "auto",
  customUrl: "",
  autoCheck: true,
};

let activeBridge: ClientBridge | null = null;
let silentCheckRunning = false;
let checkSeq = 0;
let configReady = false;
let eventSeq = 0;
let checkBusy = false;
let installBusy = false;
let configQueue: Promise<void> = Promise.resolve();
let lastReleaseMeta: {
  version: string;
  protocolVersion: number | null;
  updateKind?: UpdateKind;
} | null = null;

function trackReleaseMeta(update: UpdateState) {
  if (update.status === "available" || update.status === "ready") {
    lastReleaseMeta = {
      version: update.version,
      protocolVersion: update.protocolVersion ?? null,
      ...(update.updateKind !== undefined ? { updateKind: update.updateKind } : {}),
    };
  } else if (
    update.status === "idle" ||
    update.status === "checking" ||
    update.status === "up_to_date" ||
    isInstallNotAppliedError(update)
  ) {
    lastReleaseMeta = null;
  } else if (update.status === "error") {
    if (update.version !== undefined && update.protocolVersion !== undefined) {
      const updateKind =
        update.updateKind ??
        (lastReleaseMeta?.version === update.version ? lastReleaseMeta.updateKind : undefined);
      lastReleaseMeta = {
        version: update.version,
        protocolVersion: update.protocolVersion,
        ...(updateKind !== undefined ? { updateKind } : {}),
      };
    } else if (update.version === undefined && update.protocolVersion !== undefined) {
      lastReleaseMeta = null;
    } else if (
      lastReleaseMeta &&
      update.version !== undefined &&
      update.version !== lastReleaseMeta.version
    ) {
      lastReleaseMeta = null;
    } else if (lastReleaseMeta && update.updateKind !== undefined) {
      lastReleaseMeta = { ...lastReleaseMeta, updateKind: update.updateKind };
    }
  } else if (update.status === "downloading" || update.status === "installing") {
    if (lastReleaseMeta && update.version === lastReleaseMeta.version) {
      if (update.updateKind !== undefined) {
        lastReleaseMeta = { ...lastReleaseMeta, updateKind: update.updateKind };
      }
    } else if (update.updateKind !== undefined) {
      lastReleaseMeta = {
        version: update.version,
        protocolVersion: null,
        updateKind: update.updateKind,
      };
    } else if (lastReleaseMeta) {
      lastReleaseMeta = null;
    }
  } else if (
    update.status === "waiting_idle" &&
    lastReleaseMeta &&
    update.version !== lastReleaseMeta.version
  ) {
    lastReleaseMeta = null;
  }
}

/** 失败落入 error 态时仅在同版本活跃流程中保留目标版本、protocolVersion 与 updateKind，显式 null 不被旧数字覆写。 */
function withPreservedErrorMeta(prev: UpdateState, next: UpdateState): UpdateState {
  if (next.status !== "error" || isInstallNotAppliedError(next)) return next;
  if (prev.status === "idle" || prev.status === "up_to_date" || prev.status === "checking") {
    return next;
  }
  if (next.version === undefined && next.protocolVersion !== undefined) {
    return next;
  }
  const prevVersion = "version" in prev ? prev.version : undefined;
  const version = next.version ?? prevVersion ?? lastReleaseMeta?.version;
  const matchesPrev = prevVersion !== undefined && prevVersion === version;
  const matchesMeta =
    lastReleaseMeta !== null && (version === undefined || version === lastReleaseMeta.version);
  const prevProto = matchesPrev && "protocolVersion" in prev ? prev.protocolVersion : undefined;
  const protocolVersion =
    next.protocolVersion !== undefined
      ? next.protocolVersion
      : prevProto !== undefined
        ? prevProto
        : matchesMeta
          ? lastReleaseMeta!.protocolVersion
          : undefined;
  const prevKind = matchesPrev && "updateKind" in prev ? prev.updateKind : undefined;
  const updateKind =
    next.updateKind !== undefined
      ? next.updateKind
      : prevKind !== undefined
        ? prevKind
        : matchesMeta
          ? lastReleaseMeta!.updateKind
          : undefined;
  if (
    version === next.version &&
    protocolVersion === next.protocolVersion &&
    updateKind === next.updateKind
  ) {
    return next;
  }
  return {
    ...next,
    ...(version !== undefined ? { version } : {}),
    ...(protocolVersion !== undefined ? { protocolVersion } : {}),
    ...(updateKind !== undefined ? { updateKind } : {}),
  };
}

export const useUpdater = create<UpdaterStore>(() => ({
  supported: false,
  state: { status: "idle", current: "" },
  config: DEFAULT_CONFIG,
  dismissedVersion: null,
  checking: false,
  installing: false,
  actionPhase: null,
}));

export function onUpdateEvent(update: UpdateState) {
  eventSeq += 1;
  // 静默启动检查失败时不覆盖成错误横幅，并保留既有待装横幅及防循环「未生效」提示。
  if (silentCheckRunning && update.status === "error" && !isInstallNotAppliedError(update)) {
    useUpdater.setState((s) => {
      if (isProtectedFromAutoCheck(s.state.status)) return s;
      lastReleaseMeta = null;
      return { state: { status: "idle", current: update.current }, actionPhase: null };
    });
    return;
  }
  const clearDismissed = !silentCheckRunning && clearsDismissedOnEvent(update);
  useUpdater.setState((s) => {
    const nextState = withPreservedErrorMeta(s.state, update);
    trackReleaseMeta(nextState);
    return {
      state: nextState,
      ...(clearDismissed ? { dismissedVersion: null } : {}),
      actionPhase: nextActionPhase(s.actionPhase, nextState, s.installing),
    };
  });
}

/** 停止连接或切换桥接实例时取消在途更新初始化与检查并清空桥接引用，避免停机后旧回包触发检查。 */
export function stopUpdater(bridge?: ClientBridge) {
  if (bridge && activeBridge !== bridge) return;
  activeBridge = null;
  checkSeq += 1;
  silentCheckRunning = false;
  configReady = false;
  checkBusy = false;
  installBusy = false;
  lastReleaseMeta = null;
  configQueue = Promise.resolve();
  const cur = useUpdater.getState();
  if (cur.checking || cur.installing) {
    useUpdater.setState({ checking: false, installing: false });
  }
}

export async function initUpdater(bridge: ClientBridge) {
  const switched = activeBridge !== bridge;
  activeBridge = bridge;
  const seq = (checkSeq += 1);
  const seenEvents = eventSeq;
  silentCheckRunning = false;
  checkBusy = false;
  const supported = bridge.capabilities.canAutoUpdate;
  if (switched) {
    configReady = false;
    installBusy = false;
    lastReleaseMeta = null;
    configQueue = Promise.resolve();
    useUpdater.setState({
      config: DEFAULT_CONFIG,
      supported,
      dismissedVersion: null,
      state: { status: "idle", current: "" },
      checking: false,
      installing: false,
      actionPhase: null,
    });
  } else {
    useUpdater.setState({ supported, checking: false });
  }
  try {
    // 读取基线与局部修改共用队列，先取得持久化值，再依次合并用户改动。
    const load = configQueue.then(async () => {
      if (activeBridge !== bridge) return;
      const config = await bridge.getUpdateConfig();
      if (activeBridge !== bridge) return;
      configReady = true;
      useUpdater.setState({ config });
    });
    const loadSettled = load.catch(() => undefined);
    configQueue = loadSettled;
    const [state] = await Promise.all([bridge.getUpdateState(), loadSettled]);
    if (activeBridge !== bridge || seq !== checkSeq) return;
    await configQueue;
    if (activeBridge !== bridge || seq !== checkSeq) return;
    if (eventSeq === seenEvents) {
      const prevState = useUpdater.getState().state;
      const keepPendingBanner =
        !switched &&
        isProtectedFromAutoCheck(prevState.status) &&
        (state.status === "idle" || (state.status === "error" && !isInstallNotAppliedError(state)));
      if (!keepPendingBanner) {
        const isFreshUnversionedError = state.status === "error" && state.version === undefined;
        if (isFreshUnversionedError) lastReleaseMeta = null;
        const nextState =
          switched || isFreshUnversionedError ? state : withPreservedErrorMeta(prevState, state);
        trackReleaseMeta(nextState);
        useUpdater.setState({
          state: nextState,
          actionPhase: nextActionPhase(null, nextState, false),
        });
      }
    }
    const latestState: UpdateState = useUpdater.getState().state;
    const skipAutoCheck =
      isProtectedFromAutoCheck(latestState.status) || isInstallNotAppliedError(latestState);
    if (supported && configReady && useUpdater.getState().config.autoCheck && !skipAutoCheck) {
      silentCheckRunning = true;
      const silentSeenEvents = eventSeq;
      try {
        const next: UpdateState = await bridge.checkUpdate();
        if (
          activeBridge !== bridge ||
          seq !== checkSeq ||
          eventSeq !== silentSeenEvents ||
          installBusy
        ) {
          return;
        }
        if (isProtectedFromAutoCheck(useUpdater.getState().state.status)) return;
        if (next.status === "error" && !isInstallNotAppliedError(next)) {
          lastReleaseMeta = null;
          useUpdater.setState({
            state: { status: "idle", current: next.current },
            actionPhase: null,
          });
        } else {
          useUpdater.setState((s) => {
            const merged = withPreservedErrorMeta(s.state, next);
            trackReleaseMeta(merged);
            return {
              state: merged,
              actionPhase: nextActionPhase(s.actionPhase, merged, s.installing),
            };
          });
        }
      } catch {
        if (activeBridge === bridge && seq === checkSeq) {
          useUpdater.setState((s) => {
            if (s.state.status !== "checking") return s;
            lastReleaseMeta = null;
            return { state: { status: "idle", current: s.state.current }, actionPhase: null };
          });
        }
      } finally {
        if (activeBridge === bridge && seq === checkSeq) silentCheckRunning = false;
      }
    }
  } catch {
    // 启动阶段静默忽略，不打扰正常对话。
  }
}

export async function checkForUpdates() {
  const b = activeBridge;
  if (!b || checkBusy || installBusy) return;
  checkBusy = true;
  const seq = (checkSeq += 1);
  const seenEvents = eventSeq;
  silentCheckRunning = false;
  useUpdater.setState({ checking: true, dismissedVersion: null });
  try {
    const next = await b.checkUpdate();
    if (activeBridge !== b || seq !== checkSeq || eventSeq !== seenEvents || installBusy) return;
    // 手动检查仅跳过下载/安装/待重启/等待空闲态，允许在 available 态主动刷新或清除撤回版本。
    if (isActiveUpdateOperation(useUpdater.getState().state.status)) return;
    if (next.status === "error") {
      lastReleaseMeta = null;
      useUpdater.setState({
        state: next,
        actionPhase: isInstallNotAppliedError(next) ? null : "check",
      });
      return;
    }
    useUpdater.setState((s) => {
      const merged = withPreservedErrorMeta(s.state, next);
      trackReleaseMeta(merged);
      return {
        state: merged,
        actionPhase: nextActionPhase(s.actionPhase, merged, s.installing),
      };
    });
  } catch (err) {
    if (activeBridge === b && seq === checkSeq) {
      reportActionError(err);
      // 仅当本轮已进入 checking 忙态时才复位为 error；直接 reject 时不覆写既有下载错误归属。
      useUpdater.setState((s) => {
        if (s.state.status !== "checking") return s;
        lastReleaseMeta = null;
        return {
          state: {
            status: "error",
            current: s.state.current,
            message: resolveRejectMessage(err),
          },
          actionPhase: "check",
        };
      });
    }
  } finally {
    if (activeBridge === b && seq === checkSeq) {
      checkBusy = false;
      useUpdater.setState({ checking: false });
    }
  }
}

export async function installUpdate(options?: InstallUpdateOptions) {
  const bridge = activeBridge;
  if (!bridge || installBusy) return;
  installBusy = true;
  // 立即作废任何在途 checkForUpdates/静默检查，防止迟到回包将 downloading 态覆写回 up_to_date。
  checkSeq += 1;
  silentCheckRunning = false;
  checkBusy = false;
  useUpdater.setState({ installing: true, checking: false, dismissedVersion: null });
  try {
    const notice = await bridge.installUpdate(options);
    if (activeBridge !== bridge) return;
    if (typeof notice === "string" && notice.trim()) {
      toast(notice.trim(), "alert");
    }
  } catch (err) {
    if (activeBridge === bridge) {
      reportActionError(err);
      // 下载/安装进入忙态后 reject 未发回终态事件时复位为 error，避免永久锁死进度条与镜像配置。
      useUpdater.setState((s) => {
        if (s.state.status !== "downloading" && s.state.status !== "installing") return s;
        const nextState = withPreservedErrorMeta(s.state, {
          status: "error",
          current: s.state.current,
          message: resolveRejectMessage(err),
        });
        trackReleaseMeta(nextState);
        return {
          state: nextState,
          actionPhase: s.state.status === "installing" ? "install" : "download",
        };
      });
    }
  } finally {
    if (activeBridge === bridge) {
      installBusy = false;
      useUpdater.setState((s) => ({
        installing: false,
        actionPhase: s.state.status === "error" ? s.actionPhase : null,
      }));
    }
  }
}

export async function cancelDeferredUpdate() {
  const bridge = activeBridge;
  if (!bridge?.cancelDeferredUpdate) return;
  try {
    await bridge.cancelDeferredUpdate();
  } catch (err) {
    if (activeBridge === bridge) reportActionError(err);
  }
}

export function saveUpdateConfig(patch: Partial<SetUpdateConfigInput>): Promise<boolean> {
  const bridge = activeBridge;
  if (!bridge) return Promise.resolve(false);
  const runTask = configQueue.then(async () => {
    if (activeBridge !== bridge) return false;
    try {
      // 初次读取失败时重读，不以默认配置覆盖原生端的其他字段。
      const cur = configReady ? useUpdater.getState().config : await bridge.getUpdateConfig();
      if (activeBridge !== bridge) return false;
      const config = await bridge.setUpdateConfig({
        mode: patch.mode ?? cur.mode,
        customUrl: patch.customUrl ?? cur.customUrl,
        autoCheck: patch.autoCheck ?? cur.autoCheck,
      });
      if (activeBridge !== bridge) return false;
      configReady = true;
      useUpdater.setState({ config });
      return true;
    } catch (err) {
      if (activeBridge === bridge) reportActionError(err);
      return false;
    }
  });
  configQueue = runTask.then(() => undefined);
  return runTask;
}

export function dismissUpdateBanner(version: string) {
  useUpdater.setState({ dismissedVersion: version });
}

if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
