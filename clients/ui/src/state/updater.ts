// 应用内更新状态与操作：启动时按配置静默检查，发现新版本后提示用户确认再下载安装。

import { create } from "zustand";
import type {
  ClientBridge,
  InstallUpdateOptions,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateState,
} from "../bridge/interface";
import { errorText, reportError, toError } from "./errors";
import { toast } from "./store";
import { isStatusBusy, type SessionStatus } from "./types";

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

function isActiveOrReadyInstallState(status: UpdateState["status"]): boolean {
  return (
    status === "downloading" ||
    status === "installing" ||
    status === "ready" ||
    status === "waiting_idle"
  );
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

/** 统计当前处于运行或等待审批状态的未归档会话数，用于重启更新前提醒。 */
export function countActiveSessions(
  sessions: readonly { status: SessionStatus; archived?: boolean }[],
): number {
  return sessions.filter((s) => !s.archived && isStatusBusy(s.status)).length;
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
  // 静默启动检查失败时不覆盖成错误横幅，但保留防循环「未生效」提示。
  if (silentCheckRunning && update.status === "error" && !isInstallNotAppliedError(update)) {
    useUpdater.setState({ state: { status: "idle", current: update.current }, actionPhase: null });
    return;
  }
  const clearDismissed = !silentCheckRunning && clearsDismissedOnEvent(update);
  useUpdater.setState((s) => ({
    state: update,
    ...(clearDismissed ? { dismissedVersion: null } : {}),
    actionPhase: nextActionPhase(s.actionPhase, update, s.installing),
  }));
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
      useUpdater.setState({ state, actionPhase: nextActionPhase(null, state, false) });
    }
    const latestState: UpdateState = useUpdater.getState().state;
    const skipAutoCheck =
      latestState.status === "ready" ||
      latestState.status === "waiting_idle" ||
      isInstallNotAppliedError(latestState);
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
        if (isActiveOrReadyInstallState(useUpdater.getState().state.status)) return;
        if (next.status === "error" && !isInstallNotAppliedError(next)) {
          useUpdater.setState({
            state: { status: "idle", current: next.current },
            actionPhase: null,
          });
        } else {
          useUpdater.setState((s) => ({
            state: next,
            actionPhase: nextActionPhase(s.actionPhase, next, s.installing),
          }));
        }
      } catch {
        if (activeBridge === bridge && seq === checkSeq) {
          useUpdater.setState((s) =>
            s.state.status === "checking"
              ? { state: { status: "idle", current: s.state.current }, actionPhase: null }
              : s,
          );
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
    if (isActiveOrReadyInstallState(useUpdater.getState().state.status)) return;
    useUpdater.setState((s) => ({
      state: next,
      actionPhase:
        next.status === "error" && !isInstallNotAppliedError(next)
          ? "check"
          : nextActionPhase(s.actionPhase, next, s.installing),
    }));
  } catch (err) {
    if (activeBridge === b && seq === checkSeq) {
      reportError(err);
      // 仅当本轮已进入 checking 忙态时才复位为 error；直接 reject 时不覆写既有下载错误归属。
      useUpdater.setState((s) =>
        s.state.status === "checking"
          ? {
              state: {
                status: "error",
                current: s.state.current,
                message: resolveRejectMessage(err),
              },
              actionPhase: "check",
            }
          : s,
      );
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
      reportError(err);
      // 下载/安装进入忙态后 reject 未发回终态事件时复位为 error，避免永久锁死进度条与镜像配置。
      useUpdater.setState((s) =>
        s.state.status === "downloading" || s.state.status === "installing"
          ? {
              state: {
                status: "error",
                current: s.state.current,
                message: resolveRejectMessage(err),
              },
              actionPhase: s.state.status === "installing" ? "install" : "download",
            }
          : s,
      );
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
    if (activeBridge === bridge) reportError(err);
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
      if (activeBridge === bridge) reportError(err);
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
