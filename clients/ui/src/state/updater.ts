// 应用内更新状态与操作：启动检查由原生端负责，发现新版本后提示用户确认再下载安装。

import { create } from "zustand";
import type {
  ClientBridge,
  InstallUpdateOptions,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateState,
} from "../bridge/interface";
import { errorText, reportActionError, toError } from "./errors";
import { countActiveSessionsCached } from "./sessionIndex";
import { toast } from "./store";
import type { SessionStatus } from "./types";

interface UpdaterStore {
  supported: boolean;
  state: UpdateState;
  config: UpdateConfig;
  dismissedVersion: string | null;
  checking: boolean;
  installing: boolean;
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

function hasPendingUpdate(status: UpdateState["status"]): boolean {
  return status === "available" || isActiveUpdateOperation(status);
}

/** 统计当前处于运行或等待审批状态的未归档会话数，用于重启更新前提醒（WeakMap 按数组引用缓存）。 */
export function countActiveSessions(
  sessions: readonly { status: SessionStatus; archived?: boolean }[],
): number {
  return countActiveSessionsCached(sessions);
}

const DEFAULT_CONFIG: UpdateConfig = {
  mode: "auto",
  customUrl: "",
  autoCheck: true,
};

let activeBridge: ClientBridge | null = null;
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
}));

export function onUpdateEvent(update: UpdateState) {
  eventSeq += 1;
  useUpdater.setState({
    state: update,
    ...(clearsDismissedOnEvent(update) ? { dismissedVersion: null } : {}),
  });
}

/** 停止连接或切换桥接实例时取消在途更新初始化与检查并清空桥接引用，避免停机后旧回包触发检查。 */
export function stopUpdater(bridge?: ClientBridge) {
  if (bridge && activeBridge !== bridge) return;
  activeBridge = null;
  checkSeq += 1;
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
        hasPendingUpdate(prevState.status) &&
        (state.status === "idle" || (state.status === "error" && state.reason !== "not_applied"));
      if (!keepPendingBanner) useUpdater.setState({ state });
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
  useUpdater.setState({ checking: true, dismissedVersion: null });
  try {
    const next = await b.checkUpdate();
    if (activeBridge !== b || seq !== checkSeq || eventSeq !== seenEvents || installBusy) return;
    // 手动检查仅跳过下载/安装/待重启/等待空闲态，允许在 available 态主动刷新或清除撤回版本。
    if (isActiveUpdateOperation(useUpdater.getState().state.status)) return;
    useUpdater.setState({ state: next });
  } catch (err) {
    if (activeBridge === b && seq === checkSeq) {
      reportActionError(err);
      // 仅当本轮已进入 checking 忙态时才复位为 error；直接 reject 时不覆写既有下载错误归属。
      useUpdater.setState((s) => {
        if (s.state.status !== "checking") return s;
        return {
          state: {
            status: "error",
            current: s.state.current,
            message: resolveRejectMessage(err),
            reason: "check",
          },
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
  checkBusy = false;
  const requested = useUpdater.getState().state;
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
        const busy = s.state;
        if (busy.status !== "downloading" && busy.status !== "installing") return s;
        // 忙态快照不带协议版本，取本次点击安装的那个版本的，供重试时判断是否要重启后台。
        const protocolVersion =
          "protocolVersion" in requested && requested.version === busy.version
            ? requested.protocolVersion
            : undefined;
        return {
          state: {
            status: "error",
            current: busy.current,
            message: resolveRejectMessage(err),
            reason: busy.status === "installing" ? "install" : "download",
            version: busy.version,
            ...(protocolVersion !== undefined ? { protocolVersion } : {}),
            ...(busy.updateKind !== undefined ? { updateKind: busy.updateKind } : {}),
          },
        };
      });
    }
  } finally {
    if (activeBridge === bridge) {
      installBusy = false;
      useUpdater.setState({ installing: false });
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
