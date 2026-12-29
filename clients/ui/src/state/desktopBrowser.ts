// Electron 桌面端原生 Chromium 浏览器面板状态与桥接代理（保持裸 sessionId 与主进程/Hub/AI/手机端一致）。

import { create } from "zustand";
import type {
  BridgeCapabilities,
  ClientBridge,
  DesktopBrowserBounds,
  DesktopBrowserState,
  DesktopBrowserTab,
} from "../bridge/interface";
import { reportActionError } from "./errors";
import { capabilities, getBridge } from "./rpc";
import { onSessionsDropped, sessionById } from "./sessionIndex";
import { useMesh } from "./store";
import { openWorkspaceTab } from "./ui";

export interface DesktopBrowserStoreState extends DesktopBrowserState {
  /** 当前覆盖原生 Chromium 视图的模态弹窗/设置页/灯箱/抽屉计数（> 0 时强制隐藏原生视图）。 */
  overlayCount: number;
}

const EMPTY_RAW_STATE: DesktopBrowserState = {
  tabs: [],
  activeId: null,
  activeSessionId: null,
  activeBySession: {},
  visible: false,
};

const EMPTY_STATE: DesktopBrowserStoreState = {
  ...EMPTY_RAW_STATE,
  overlayCount: 0,
};

export const useDesktopBrowser = create<DesktopBrowserStoreState>()(() => ({ ...EMPTY_STATE }));

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const HAS_URL_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//;
const EXPLICIT_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const HOST_WITH_PORT_RE = /^(?:[a-zA-Z0-9.-]+|\[::1\]):\d+(?:[/?#]|$)/;
const LOCAL_HOST_RE = /^(localhost|127(?:\.\d{1,3}){3}|0\.0\.0\.0|\[::1\])(?::\d+)?(?:[/?#]|$)/i;

let bindSeq = 0;
let rawBrowserState: DesktopBrowserState = { ...EMPTY_RAW_STATE };

const nativeBrowserAvailable = (caps: BridgeCapabilities = capabilities()) => caps.canNativeBrowser;
const browserApi = () => (nativeBrowserAvailable() ? (getBridge()?.browser ?? null) : null);
const runTask = (task: Promise<unknown> | undefined) =>
  task?.catch((err) => reportActionError(err));

/** 仅当当前活跃 Hub 为本机 Hub（capabilities().canNativeBrowser 为真）时暴露原生标签，远端 Hub 隐藏。 */
function projectBrowserState(raw: DesktopBrowserState): DesktopBrowserState {
  if (!nativeBrowserAvailable()) return { ...EMPTY_RAW_STATE };
  return {
    tabs: Array.isArray(raw.tabs) ? raw.tabs : [],
    activeId: raw.activeId ?? null,
    activeSessionId: raw.activeSessionId ?? null,
    activeBySession: raw.activeBySession ?? {},
    visible: Boolean(raw.visible),
  };
}

function applyBrowserState(next: DesktopBrowserState) {
  rawBrowserState = {
    tabs: Array.isArray(next.tabs) ? next.tabs : [],
    activeId: next.activeId ?? null,
    activeSessionId: next.activeSessionId ?? null,
    activeBySession: next.activeBySession ?? {},
    visible: Boolean(next.visible),
  };
  useDesktopBrowser.setState(projectBrowserState(rawBrowserState));
}

function closeTabsForSessions(
  api: NonNullable<ClientBridge["browser"]>,
  sessionIds: ReadonlySet<string>,
) {
  if (sessionIds.size === 0) return;
  const targets = new Set<string>();
  for (const tab of rawBrowserState.tabs) {
    const owner = tab.sessionId?.trim() || null;
    if (owner && sessionIds.has(owner)) targets.add(owner);
  }
  for (const target of targets) {
    void api.closeAllTabs(target).catch(() => undefined);
  }
}

/** 统一解析浏览器归属根会话 ID（子代理与父会话共享同一份任务网页，与后端 CDP 代理 owner_id 对齐）。 */
export function resolveBrowserOwnerSessionId(sessionId: string): string {
  const session = sessionById(useMesh.getState().sessions, sessionId);
  return session?.parent_id ?? sessionId;
}

/** 从全局快照中筛选属于指定会话的网页标签及当前激活标签。 */
export function selectSessionBrowserTabs(
  tabs: readonly DesktopBrowserTab[],
  activeId: string | null,
  activeBySession: Record<string, string> | undefined,
  sessionId: string | null,
): { tabs: DesktopBrowserTab[]; activeTab: DesktopBrowserTab | null } {
  const target = sessionId?.trim() || null;
  const scoped = tabs.filter((tab) => {
    const owner = tab.sessionId?.trim() || null;
    return target === null ? owner === null : owner === target;
  });
  const preferredId = (target ? activeBySession?.[target] : activeBySession?.[""]) ?? activeId;
  const activeTab =
    (preferredId ? scoped.find((tab) => tab.id === preferredId) : null) ?? scoped[0] ?? null;
  return { tabs: scoped, activeTab };
}

/** 规范化地址栏输入为可导航 URL（拒绝危险协议与控制字符）。 */
export function normalizeDesktopBrowserUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed || CONTROL_CHAR_RE.test(trimmed)) return null;
  if (/^about:blank$/i.test(trimmed)) return "about:blank";
  let candidate: string;
  if (HAS_URL_SCHEME_RE.test(trimmed)) {
    candidate = trimmed;
  } else if (EXPLICIT_SCHEME_RE.test(trimmed) && !HOST_WITH_PORT_RE.test(trimmed)) {
    return null;
  } else {
    candidate = `${LOCAL_HOST_RE.test(trimmed) ? "http" : "https"}://${trimmed}`;
  }
  try {
    const parsed = new URL(candidate);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.hostname ? parsed.href : null;
  } catch {
    return null;
  }
}

/** 绑定通信桥中的原生浏览器订阅；远端 Hub 隐藏原生标签，本机 Hub 会话归档/删除时按裸 sessionId 回收标签。 */
export function bindDesktopBrowser(bridge: ClientBridge): () => void {
  const token = (bindSeq += 1);
  rawBrowserState = { ...EMPTY_RAW_STATE };
  useDesktopBrowser.setState((s) => ({ ...EMPTY_STATE, overlayCount: s.overlayCount }));
  const api = bridge.browser;
  if (!api) return () => undefined;

  let receivedPush = false;
  const off = api.subscribe((state) => {
    if (token !== bindSeq) return;
    receivedPush = true;
    applyBrowserState(state);
  });
  const offMesh = useMesh.subscribe((s, prev) => {
    if (token !== bindSeq) return;
    if (s.hubId !== prev.hubId || s.hubs !== prev.hubs) {
      if (!nativeBrowserAvailable()) api.setVisible(false);
      useDesktopBrowser.setState(projectBrowserState(rawBrowserState));
    }
    if (
      nativeBrowserAvailable() &&
      s.sessions !== prev.sessions &&
      rawBrowserState.tabs.length > 0
    ) {
      // 直接回收所有已归档且仍存在于 rawBrowserState.tabs 的会话标签，防止跨远端切换或同 tick 更新漏关。
      const archivedIds = new Set<string>();
      for (const next of s.sessions) {
        if (next.archived) archivedIds.add(next.id);
      }
      closeTabsForSessions(api, archivedIds);
    }
  });
  const offDropped = onSessionsDropped((droppedHubId, droppedIds) => {
    if (
      token !== bindSeq ||
      !nativeBrowserAvailable() ||
      droppedHubId !== useMesh.getState().hubId
    ) {
      return;
    }
    closeTabsForSessions(api, new Set(droppedIds));
  });
  void api
    .getState()
    .then((state) => {
      if (token === bindSeq && !receivedPush) applyBrowserState(state);
    })
    .catch(() => undefined);

  return () => {
    if (token === bindSeq) bindSeq += 1;
    off();
    offMesh();
    offDropped();
    api.setVisible(false);
    rawBrowserState = { ...EMPTY_RAW_STATE };
    useDesktopBrowser.setState((s) => ({ ...EMPTY_STATE, overlayCount: s.overlayCount }));
  };
}

/** 递增原生视图遮罩计数（弹窗/设置页/灯箱/全屏预览/抽屉打开时调用），立即隐藏原生 Chromium。 */
export function pushNativeBrowserOverlay() {
  useDesktopBrowser.setState((s) => ({ overlayCount: s.overlayCount + 1 }));
  getBridge()?.browser?.setVisible(false);
}

/** 递减原生视图遮罩计数（不低于 0）。 */
export function popNativeBrowserOverlay() {
  useDesktopBrowser.setState((s) => ({ overlayCount: Math.max(0, s.overlayCount - 1) }));
}

export function setDesktopBrowserSession(sessionId: string | null) {
  browserApi()?.setActiveSession?.(sessionId);
}

export function setDesktopBrowserBounds(bounds: DesktopBrowserBounds) {
  browserApi()?.setBounds({
    x: Math.round(bounds.x),
    y: Math.round(bounds.y),
    width: Math.max(0, Math.round(bounds.width)),
    height: Math.max(0, Math.round(bounds.height)),
  });
}

export function setDesktopBrowserVisible(visible: boolean) {
  const api = getBridge()?.browser;
  if (!api) return;
  api.setVisible(
    nativeBrowserAvailable() && visible && useDesktopBrowser.getState().overlayCount === 0,
  );
}

export async function createDesktopBrowserTab(
  url?: string,
  sessionId?: string | null,
): Promise<string | null> {
  const api = browserApi();
  if (!api) return null;
  try {
    return await api.createTab(url, sessionId);
  } catch (err) {
    reportActionError(err);
    return null;
  }
}

export const closeDesktopBrowserTab = async (id: string) => runTask(browserApi()?.closeTab(id));
export const activateDesktopBrowserTab = async (id: string) =>
  runTask(browserApi()?.activateTab(id));
export const navigateDesktopBrowser = async (url: string, sessionId?: string | null) =>
  runTask(browserApi()?.navigate(url, sessionId));
export const desktopBrowserNavAction = async (
  action: "back" | "forward" | "reload",
  sessionId?: string | null,
) => runTask(browserApi()?.navAction(action, sessionId));
export const toggleDesktopBrowserDevTools = async (sessionId?: string | null) =>
  runTask(browserApi()?.toggleDevTools(sessionId));
export const closeAllDesktopBrowserTabs = async (sessionId?: string | null) =>
  runTask(browserApi()?.closeAllTabs(sessionId));

/** 打开工作区「网页」标签并在该会话名下创建原生 Chromium 标签加载目标 URL。 */
export async function openDesktopBrowserUrl(sessionId: string, url: string): Promise<void> {
  if (!browserApi()) return;
  const safeUrl = normalizeDesktopBrowserUrl(url);
  if (!safeUrl) return;
  const ownerId = resolveBrowserOwnerSessionId(sessionId);
  setDesktopBrowserSession(ownerId);
  openWorkspaceTab(sessionId, "web");
  await createDesktopBrowserTab(safeUrl, ownerId);
}

export type { DesktopBrowserBounds, DesktopBrowserState, DesktopBrowserTab };
