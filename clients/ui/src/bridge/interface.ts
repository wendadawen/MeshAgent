// 前端通信抽象接口。
//
// `state/` 与 `views/` 只允许依赖本接口，严禁直接导入 Tauri API 或原生 WebSocket；
// 桌面端、移动端与未来网页端通过替换本接口的实现做到 100% 界面代码共用。

import type {
  Command,
  ErrorPayload,
  EventEnvelope,
  LinkInfo,
  Reply,
  ServerInfo,
} from "../protocol";

/** 原生宿主推给前端的统一桥接事件通道名（与 crates/connector 保持单一真源）。 */
export const BRIDGE_EVENT_CHANNEL = "mesh://bridge-event";

/** 当前生效的网络链路类型。 */
type ConnectionVia = "lan" | "relay";
type NetworkMode = "auto" | "lan_only" | "relay_only";

/** 本 Link 保存的 Hub（凭证只留在原生层，界面拿不到）。 */
export interface HubEntry {
  hubId: string;
  name: string;
  lanUrls: string[];
  relayUrl: string | null;
  networkMode: NetworkMode;
}

/** 修改单个 Hub 本机网络偏好的入参（未传字段保持不变）。 */
export interface HubNetworkPatch {
  networkMode?: NetworkMode;
  /** 空字符串或 null 表示清空本地保存的中继地址。 */
  relayUrl?: string | null;
}

/** 单条候选路由的连通性诊断状态。 */
export type RouteProbeStatus =
  "ok" | "timeout" | "refused" | "unreachable" | "key_mismatch" | "failed";

/** 单条候选路由的探测结果（目标地址已脱敏，不含中继 token）。 */
export interface RouteProbeResult {
  via: ConnectionVia;
  target: string;
  status: RouteProbeStatus;
  latencyMs?: number;
  detail?: string;
}

/** 单个 Hub 的网络连接诊断报告（零副作用，不中断在线连接）。 */
export interface HubNetworkDiagnostics {
  hubId: string;
  networkMode: NetworkMode;
  activeVia?: ConnectionVia;
  udpDiscovered: string[];
  routes: RouteProbeResult[];
  summary: string;
}

/** Hub 连接状态快照（`reason` 为 Hub 拒绝连接的原因，如凭证已被撤销；主动断开时为 null）。 */
export type HubConnectionState =
  | { state: "disconnected"; reason: ErrorPayload | null }
  | { state: "connecting" }
  | {
      state: "connected";
      server: ServerInfo;
      link: LinkInfo | null;
      latestSeq: number;
      latencyMs: number | null;
      via: ConnectionVia;
      /** 当前底层传输连接代际号：无感切链/替换建连后递增，驱动客户端重报聚焦与重附网页推流。 */
      connGen?: number;
      /** 当前会话最新已知的局域网直连地址列表（随握手与心跳实时同步）。 */
      lanUrls?: string[];
    }
  | { state: "reconnecting"; attempt: number };

/** 通知点击定位类型（覆盖已完成、出错、待审批与待回答）。 */
export type NotifyKind = "done" | "failed" | "approval" | "question";

/** 通知点击定位目标（仅含真实 ID，不含正文、路径或密钥）。 */
export interface NotifyTarget {
  hubId: string;
  sessionId?: string;
  kind: NotifyKind;
  turnId?: string;
  requestId?: string;
}

/** 桥接层推送给状态层的统一事件。 */
export type BridgeEvent =
  | { kind: "state_changed"; hubId: string; connection: HubConnectionState }
  | { kind: "envelope"; hubId: string; envelope: EventEnvelope }
  | { kind: "envelope_batch"; hubId: string; envelopes: EventEnvelope[] }
  | { kind: "stream_lagged"; hubId?: string; latestSeq?: number }
  | { kind: "update_changed"; update: UpdateState }
  | { kind: "notification_clicked"; target: NotifyTarget };

/** 更新下载加速模式。 */
export type UpdateMirrorMode = "auto" | "direct" | "custom";

/** 更新配置快照。 */
export interface UpdateConfig {
  mode: UpdateMirrorMode;
  customUrl: string;
  autoCheck: boolean;
}

/** 修改更新配置时的入参。 */
export interface SetUpdateConfigInput {
  mode: UpdateMirrorMode;
  customUrl: string;
  autoCheck: boolean;
}

/** 安装桌面端更新时的策略参数（全部可选，缺省按协议兼容性与本机忙碌态自动分流）。 */
export interface InstallUpdateOptions {
  forceHubRestart?: boolean;
  deferIfBusy?: boolean;
  localSessionsBusy?: number;
}

/** 更新包类型：原生完整包（需重启/安装）或共享前端界面热更包（免重启原地生效）。 */
export type UpdateKind = "native" | "ui";

/** 更新失败原因（原生端给出）。 */
export type UpdateErrorReason = "check" | "download" | "install" | "not_applied";

/** 客户端应用内更新状态快照。 */
export type UpdateState =
  | { status: "idle"; current: string }
  | { status: "checking"; current: string }
  | { status: "up_to_date"; current: string }
  | {
      status: "available";
      current: string;
      version: string;
      notes: string | null;
      protocolVersion?: number | null;
      updateKind?: UpdateKind;
    }
  | {
      status: "downloading";
      current: string;
      version: string;
      percent: number;
      updateKind?: UpdateKind;
    }
  | { status: "installing"; current: string; version: string; updateKind?: UpdateKind }
  | {
      status: "ready";
      current: string;
      version: string;
      notes: string | null;
      protocolVersion?: number | null;
      updateKind?: UpdateKind;
    }
  | { status: "waiting_idle"; current: string; version: string; activeWork: number }
  | {
      status: "error";
      current: string;
      message: string;
      reason: UpdateErrorReason;
      version?: string;
      protocolVersion?: number | null;
      updateKind?: UpdateKind;
    };

/** 同机 Hub 状态（`pairingCode` 仅在该 Hub 还没有任何 Link 时存在）。 */
export interface LocalHubStatus {
  supported: boolean;
  running: boolean;
  pairingCode: string | null;
  nodeId?: string | null;
  canQuickConnect?: boolean;
  version?: string | null;
  /** 桌面壳原生版本号（不含共享前端热更版本），用于判断内嵌 Hub 是否真正落后于当前应用包。 */
  appVersion?: string | null;
  protocolVersion?: number | null;
  embedded?: boolean;
  /** 省略表示暂时读不到 Hub 的任务数，不能当作 0。 */
  activeSessions?: number;
  activeBgTasks?: number;
  autoUpgradePending?: boolean;
}

/** 客户端运行的宿主平台类型。 */
export type HostPlatform = "macos" | "windows" | "linux" | "android" | "web";

/** 同步给原生宿主用于后台推送判定的通知开关。 */
export interface NotifySyncPrefs {
  sound: boolean;
  done: boolean;
  failed: boolean;
  approval: boolean;
}

/** 原生保存按需消费 Base64 分片，失败时移除未完成的文件。 */
export interface SaveFileInput {
  fileName: string;
  mimeType: string;
  chunks: AsyncIterable<string>;
  signal?: AbortSignal;
}

/** 原生 Chromium 浏览器单个标签页快照（由 Electron 桌面端主进程管理）。 */
export interface DesktopBrowserTab {
  crashed: boolean;
  id: string;
  sessionId?: string | null;
  title: string;
  url: string;
  loading: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
}

/** 原生 Chromium 浏览器面板状态快照。 */
export interface DesktopBrowserState {
  tabs: DesktopBrowserTab[];
  activeId: string | null;
  activeSessionId?: string | null;
  activeBySession?: Record<string, string>;
  visible: boolean;
}

/** 原生 Chromium 浏览器视口占位矩形（相对窗口的 CSS 逻辑像素）。 */
export interface DesktopBrowserBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** Electron 桌面端原生 Chromium 浏览器控制契约。 */
export interface DesktopBrowserBridge {
  getState(): Promise<DesktopBrowserState>;
  subscribe(listener: (state: DesktopBrowserState) => void): () => void;
  setActiveSession?(sessionId: string | null): void;
  setBounds(bounds: DesktopBrowserBounds): void;
  setVisible(visible: boolean): void;
  createTab(url?: string, sessionId?: string | null): Promise<string>;
  closeTab(id: string): Promise<void>;
  activateTab(id: string): Promise<void>;
  navigate(url: string, sessionId?: string | null): Promise<void>;
  navAction(action: "back" | "forward" | "reload", sessionId?: string | null): Promise<void>;
  toggleDevTools(sessionId?: string | null): Promise<void>;
  closeAllTabs(sessionId?: string | null): Promise<void>;
}

/** 宿主平台能力声明（用于按物理能力显隐控件，避免在界面层写死平台判断）。 */
export interface BridgeCapabilities {
  /** 宿主平台标识（用于快捷键符号等平台约定）。 */
  platform: HostPlatform;
  /** 能否在本机启动 Hub（这是机器能力，不是 Link 特权）。 */
  canStartLocalHub: boolean;
  canNativeNotify: boolean;
  /** 宿主原生层是否直接监听事件流并发送系统通知（移动端为 true，避免 WebView 退后台冻结漏通知）。 */
  nativeBackgroundNotify: boolean;
  /** 宿主是否支持检测并引导用户忽略系统电池优化（Android 为 true）。 */
  canManageBatteryOptimization: boolean;
  /** 是否支持应用内自动检查与安装更新。 */
  canAutoUpdate: boolean;
  /** 是否支持调用摄像头扫描配对二维码。 */
  canScanQr: boolean;
  /** 宿主是否默认配实体键盘（触屏移动端为 false，不展示桌面快捷键配置）。 */
  hasHardwareKeyboard: boolean;
  /** 宿主是否提供原生 Chromium 浏览器面板（仅 Electron 桌面端为 true，Tauri Android 为 false）。 */
  canNativeBrowser: boolean;
}

/** 前端唯一允许调用的通信契约。所有方法失败时一律以 `ErrorPayload` 拒绝。 */
export interface ClientBridge {
  readonly capabilities: BridgeCapabilities;
  /** Electron 桌面端原生 Chromium 浏览器控制接口（不支持的平台省略）。 */
  readonly browser?: DesktopBrowserBridge;
  /** 本 Link 保存的 Hub（按添加顺序）。 */
  listHubs(): Promise<HubEntry[]>;
  /** 用配对码添加 Hub：兑换凭证并保存在本 Link。 */
  pairHub(code: string): Promise<HubEntry>;
  /** 桌面端凭本机私有目录密钥免配对码一键直连同机 Hub（不支持的平台省略）。 */
  pairLocalHub?(): Promise<HubEntry>;
  /** 从本 Link 移除 Hub（断开并删除凭证）。 */
  removeHub(hubId: string): Promise<void>;
  /** 更新单个 Hub 在本 Link 保存的网络偏好（局域网优先、中继回退与中继地址）。 */
  updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry>;
  /** 连接已保存的 Hub（若已在连接则重新开始）。 */
  connect(hubId: string): Promise<void>;
  /** 断开指定 Hub。 */
  disconnect(hubId: string): Promise<void>;
  /** 查询指定 Hub 当前连接状态。 */
  getHubState(hubId: string): Promise<HubConnectionState>;
  /** 并发探测指定 Hub 的同网段发现、局域网直连与中继连通性（零副作用，不影响当前连接）。 */
  diagnoseHubNetwork?(hubId: string): Promise<HubNetworkDiagnostics>;
  /** 向指定 Hub 发送强类型 RPC 指令并获取强类型返回。 */
  invoke(hubId: string, command: Command): Promise<Reply>;
  /** 订阅所有 Hub 的连接状态变化与实时事件流，返回取消订阅函数。 */
  subscribe(listener: (event: BridgeEvent) => void): () => void;
  /** 注册宿主系统级返回请求处理器（如 Android 返回手势），返回取消注册函数。 */
  onBackRequest(handler: () => boolean): () => void;
  /** 注册宿主从后台回到前台的恢复通知，返回取消注册函数。 */
  onCoreRestart?(handler: (generation: number) => void): () => void;
  onHostResume(handler: (info?: HostResumeInfo) => void): () => void;
  /** 在程序坞图标上显示待处理数，0 为清除（不支持的平台省略）。 */
  setBadge?: (count: number) => void;
  /** 查询桌面主窗口当前是否处于全屏状态（不支持的平台省略）。 */
  isFullScreen?: () => Promise<boolean>;
  /** 订阅桌面主窗口全屏状态变化，返回取消订阅函数（不支持的平台省略）。 */
  onFullScreenChange?: (listener: (fullscreen: boolean) => void) => () => void;
  /** 同机 Hub 状态（不能在本机启动 Hub 的平台返回 supported: false）。 */
  localHubStatus(): Promise<LocalHubStatus>;
  /** 启动同机 Hub 并等到可连接（仅 canStartLocalHub 为真时可用）。 */
  startLocalHub(): Promise<void>;
  /** 弹出系统通知（仅 canNativeNotify 为真且非宿主直发时使用；`target` 可选以兼容普通通知）。 */
  notify(title: string, body: string, target?: NotifyTarget): Promise<void>;
  /** 读取并消费宿主冷启动阶段暂存的单条通知点击定位目标（不支持或无暂存时返回 null）。 */
  takePendingNotification(): Promise<NotifyTarget | null>;
  notificationsEnabled?(): Promise<boolean>;
  openNotificationSettings?(): Promise<void>;
  /** 将用户通知开关同步到原生宿主（供后台直接发送系统通知时判定）。 */
  syncNotifyPrefs(prefs: NotifySyncPrefs): Promise<void>;
  /** 同步移动端前台正在直视的会话 `(hubId, sessionId)`，切后台或非聊天视图时传 `null`。 */
  syncActiveSession?(target: { hubId: string; sessionId: string } | null): Promise<void>;
  /** 撤回指定会话留在系统通知中心的提醒卡片（桌面端与移动端均可用）。 */
  dismissSessionNotifications?(hubId: string, sessionId: string): Promise<void>;
  /** 查询当前应用是否已豁免系统电池优化（不支持平台返回 true）。 */
  isIgnoringBatteryOptimizations(): Promise<boolean>;
  /** 引导用户跳转系统设置豁免当前应用的电池优化。 */
  requestIgnoreBatteryOptimizations(): Promise<void>;
  /** 申请系统摄像头权限（不支持或桌面端直接返回 true）。 */
  requestCamera(): Promise<boolean>;
  /** 使用系统默认浏览器安全打开外部 HTTP(S) 链接。 */
  openExternal(url: string): Promise<void>;
  /** 在系统文件管理器中打开同机 Hub 数据目录或选中其中文件（仅桌面端可用）。 */
  openLocalPath?(path: string): Promise<void>;
  /** 用本机 VS Code 打开已连接同机 Hub 会话的项目目录或指定的项目内相对路径（可选精确行号）。 */
  openWorkspaceEditor?(
    hubId: string,
    sessionId: string,
    filePath?: string,
    line?: number,
  ): Promise<void>;
  /** 通过宿主原生能力将文件写入本机下载目录（Android MediaStore / 桌面端 Downloads），返回保存后的展示文件名。 */
  saveFile?(input: SaveFileInput): Promise<string>;
  /** 通过宿主原生剪贴板写入纯文本（解决 Android WebView 拒绝 Clipboard API 的问题；返回 null 时回退 Web 链路）。 */
  writeClipboard?(text: string): Promise<boolean | null>;
  /** 同步移动宿主系统状态栏与导航栏亮暗外观（不支持的平台省略）。 */
  setSystemTheme?(dark: boolean): void;
  /** 向原生隔离预览协议注册一次性 HTML 文档，返回独立源预览 URL 与句柄 ID。 */
  registerHtmlPreview?(html: string): Promise<HtmlPreviewHandle>;
  /** 释放不再使用的原生 HTML 预览句柄，及时回收内存。 */
  revokeHtmlPreview?(id: string): Promise<void>;
  /** 获取当前更新状态。 */
  getUpdateState(): Promise<UpdateState>;
  /** 检查是否有新版本。 */
  checkUpdate(): Promise<UpdateState>;
  /** 下载并安装已发现的新版本（桌面端完成后重启；Android 需要引导权限时返回提示文案）。 */
  installUpdate(options?: InstallUpdateOptions): Promise<string | void>;
  /** 取消已预约的「空闲后自动更新」（仅桌面端支持）。 */
  cancelDeferredUpdate?(): Promise<void>;
  /** 读取更新加速与自动检查配置。 */
  getUpdateConfig(): Promise<UpdateConfig>;
  /** 保存更新加速与自动检查配置。 */
  setUpdateConfig(input: SetUpdateConfigInput): Promise<UpdateConfig>;
}

/** 原生隔离 HTML 预览协议返回的一次性句柄。 */
export interface HtmlPreviewHandle {
  id: string;
  url: string;
}

/** 本地宿主能力（非 Hub RPC）失败载荷：显式标记 localHost，不走 Hub 断线静默通道。 */
export interface LocalHostErrorPayload extends ErrorPayload {
  readonly localHost: true;
  readonly message?: string;
}

/** 构造本地宿主失败载荷，避免把 Android/本机桥接错误误报为 Hub 故障或被连接静默集合吞掉。 */
export function localHostError(
  detail: string,
  message?: string,
  code: ErrorPayload["code"] = "unknown",
): LocalHostErrorPayload {
  return {
    code,
    detail,
    localHost: true,
    ...(message ? { message } : {}),
  };
}

/** 宿主恢复/切网通知上下文：`nativeWoke` 为真表示原生层已直达 Rust 唤醒连接池，前端无需重复调用 `connect()`。 */
export interface HostResumeInfo {
  nativeWoke?: boolean;
}

/** 统一监听前台恢复与原生切网唤醒（visibilitychange 仅前台触发，mesh-host-resume 前后台均生效）：前缘立发，窗口内若已发完整唤醒则去重，仅当窗口内从 nativeWoke 升级为前台恢复时尾缘补调。 */
export function registerHostResume(handler: (info?: HostResumeInfo) => void): () => void {
  const THROTTLE_MS = 300;
  let lastFired = 0;
  let lastFiredNativeWoke = false;
  let trailingTimer = 0;
  const invoke = (nativeWoke: boolean) => {
    lastFired = Date.now();
    lastFiredNativeWoke = nativeWoke;
    handler(nativeWoke ? { nativeWoke: true } : undefined);
  };
  const fire = (nativeWoke: boolean) => {
    const elapsed = Date.now() - lastFired;
    if (elapsed < 0 || elapsed >= THROTTLE_MS) {
      if (trailingTimer) {
        window.clearTimeout(trailingTimer);
        trailingTimer = 0;
      }
      invoke(nativeWoke);
      return;
    }
    // 窗口内仅当上次是 nativeWoke:true 且随后混入非原生前台恢复时才需要尾缘补调；若已触发完整恢复则直接去重。
    if (!lastFiredNativeWoke || nativeWoke) return;
    if (!trailingTimer) {
      trailingTimer = window.setTimeout(() => {
        trailingTimer = 0;
        invoke(false);
      }, THROTTLE_MS - elapsed);
    }
  };
  const onVisible = () => {
    if (document.visibilityState === "hidden") return;
    fire(false);
  };
  const onHostEvent = (event: Event) => {
    const detail = (event as CustomEvent<{ nativeWoke?: boolean }>).detail;
    fire(Boolean(detail?.nativeWoke));
  };
  document.addEventListener("visibilitychange", onVisible);
  window.addEventListener("mesh-host-resume", onHostEvent);
  return () => {
    if (trailingTimer) {
      window.clearTimeout(trailingTimer);
      trailingTimer = 0;
    }
    document.removeEventListener("visibilitychange", onVisible);
    window.removeEventListener("mesh-host-resume", onHostEvent);
  };
}
