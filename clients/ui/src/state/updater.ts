// 应用内更新状态与操作：启动时按配置静默检查，发现新版本后提示用户确认再下载安装。

import { create } from "zustand";
import type {
  ClientBridge,
  SetUpdateConfigInput,
  UpdateConfig,
  UpdateMirrorMode,
  UpdateState,
} from "../bridge/interface";
export type { UpdateMirrorMode };
import { reportError } from "./errors";
import { toast } from "./store";

export interface UpdaterStore {
  supported: boolean;
  state: UpdateState;
  config: UpdateConfig;
  dismissedVersion: string | null;
}

const DEFAULT_CONFIG: UpdateConfig = {
  mode: "auto",
  customUrl: "",
  autoCheck: true,
  builtinMirrors: [],
};

let activeBridge: ClientBridge | null = null;
let silentCheckRunning = false;
let checkSeq = 0;
let configSeq = 0;
let appliedConfigSeq = 0;
let eventSeq = 0;
let installBusy = false;
let configQueue: Promise<void> = Promise.resolve();

export const useUpdater = create<UpdaterStore>(() => ({
  supported: false,
  state: { status: "idle", current: "" },
  config: DEFAULT_CONFIG,
  dismissedVersion: null,
}));

export function onUpdateEvent(update: UpdateState) {
  eventSeq += 1;
  // 静默启动检查失败时不覆盖成错误横幅，仅在用户手动检查或发现新版本时展示。
  if (silentCheckRunning && update.status === "error") {
    useUpdater.setState({ state: { status: "idle", current: update.current } });
    return;
  }
  useUpdater.setState({ state: update });
}

export async function initUpdater(bridge: ClientBridge) {
  const switched = activeBridge !== bridge;
  activeBridge = bridge;
  const seq = (checkSeq += 1);
  const initCfgSeq = (configSeq += 1);
  const appliedAtStart = appliedConfigSeq;
  const queueAtStart = configQueue;
  const seenEvents = eventSeq;
  silentCheckRunning = false;
  const supported = bridge.capabilities.canAutoUpdate;
  if (switched) {
    useUpdater.setState({
      supported,
      dismissedVersion: null,
      state: { status: "idle", current: "" },
    });
  } else {
    useUpdater.setState({ supported });
  }
  try {
    const [state, config] = await Promise.all([bridge.getUpdateState(), bridge.getUpdateConfig()]);
    if (activeBridge !== bridge || seq !== checkSeq) return;
    await queueAtStart;
    if (activeBridge !== bridge || seq !== checkSeq) return;
    const patch: { state?: UpdateState; config?: UpdateConfig } = {};
    if (eventSeq === seenEvents) patch.state = state;
    if (
      initCfgSeq === configSeq &&
      initCfgSeq >= appliedConfigSeq &&
      appliedConfigSeq === appliedAtStart
    ) {
      appliedConfigSeq = initCfgSeq;
      patch.config = config;
    }
    if (patch.state || patch.config) useUpdater.setState(patch);
    if (supported && config.autoCheck) {
      silentCheckRunning = true;
      try {
        const next = await bridge.checkUpdate();
        if (activeBridge !== bridge || seq !== checkSeq) return;
        if (next.status === "error") {
          useUpdater.setState({ state: { status: "idle", current: next.current } });
        } else {
          useUpdater.setState({ state: next });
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
  if (!b) return;
  const seq = (checkSeq += 1);
  silentCheckRunning = false;
  useUpdater.setState({ dismissedVersion: null });
  try {
    const next = await b.checkUpdate();
    if (activeBridge !== b || seq !== checkSeq) return;
    useUpdater.setState({ state: next });
  } catch (err) {
    if (activeBridge === b && seq === checkSeq) reportError(err);
  }
}

export async function installUpdate() {
  const bridge = activeBridge;
  if (!bridge || installBusy) return;
  installBusy = true;
  try {
    const notice = await bridge.installUpdate();
    if (activeBridge !== bridge) return;
    if (typeof notice === "string" && notice.trim()) {
      toast(notice.trim(), "alert");
    }
  } catch (err) {
    if (activeBridge === bridge) reportError(err);
  } finally {
    installBusy = false;
  }
}

export function saveUpdateConfig(patch: Partial<SetUpdateConfigInput>): Promise<void> {
  const bridge = activeBridge;
  if (!bridge) return Promise.resolve();
  const mySeq = (configSeq += 1);
  const runTask = configQueue.then(async () => {
    if (activeBridge !== bridge) return;
    const cur = useUpdater.getState().config;
    const input: SetUpdateConfigInput = {
      mode: patch.mode ?? cur.mode,
      customUrl: patch.customUrl ?? cur.customUrl,
      autoCheck: patch.autoCheck ?? cur.autoCheck,
    };
    try {
      const config = await bridge.setUpdateConfig(input);
      if (activeBridge === bridge && mySeq >= appliedConfigSeq) {
        appliedConfigSeq = mySeq;
        useUpdater.setState({ config });
      }
    } catch (err) {
      if (activeBridge === bridge) reportError(err);
    }
  });
  configQueue = runTask.then(
    () => undefined,
    () => undefined,
  );
  return runTask;
}

export function dismissUpdateBanner(version: string) {
  useUpdater.setState({ dismissedVersion: version });
}

if (import.meta.hot) {
  import.meta.hot.accept(() => window.location.reload());
}
