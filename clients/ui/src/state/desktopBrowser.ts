// Electron 桌面端原生 Chromium 浏览器面板状态与桥接代理（视图层唯一合法入口）。

import { create } from "zustand";
import type {
  ClientBridge,
  DesktopBrowserBounds,
  DesktopBrowserState,
  DesktopBrowserTab,
} from "../bridge/interface";
import { reportError } from "./errors";
import { getBridge } from "./rpc";
import { openWorkspaceTab } from "./ui";

export interface DesktopBrowserStoreState extends DesktopBrowserState {
  /** 当前覆盖原生 Chromium 视图的模态弹窗/设置页/灯箱/抽屉计数（> 0 时强制隐藏原生视图）。 */
  overlayCount: number;
}

const EMPTY_STATE: DesktopBrowserStoreState = {
  tabs: [],
  activeId: null,
  visible: false,
  overlayCount: 0,
};

export const useDesktopBrowser = create<DesktopBrowserStoreState>()(() => ({ ...EMPTY_STATE }));

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const HAS_URL_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//;
const EXPLICIT_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const HOST_WITH_PORT_RE = /^(?:[a-zA-Z0-9.-]+|\[::1\]):\d+(?:[/?#]|$)/;
const LOCAL_HOST_RE = /^(localhost|127(?:\.\d{1,3}){3}|0\.0\.0\.0|\[::1\])(?::\d+)?(?:[/?#]|$)/i;

let bindSeq = 0;

function applyBrowserState(next: DesktopBrowserState) {
  useDesktopBrowser.setState({
    tabs: Array.isArray(next.tabs) ? next.tabs : [],
    activeId: next.activeId ?? null,
    visible: Boolean(next.visible),
  });
}

const browserApi = () => getBridge()?.browser ?? null;
const runTask = (task: Promise<unknown> | undefined) => task?.catch((err) => reportError(err));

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

/** 绑定通信桥中的原生浏览器订阅；在连接启动时挂载、停止时回收并隐藏原生视图。 */
export function bindDesktopBrowser(bridge: ClientBridge): () => void {
  const token = (bindSeq += 1);
  useDesktopBrowser.setState((s) => ({ ...EMPTY_STATE, overlayCount: s.overlayCount }));
  const api = bridge.browser;
  if (!api) return () => undefined;

  const off = api.subscribe((state) => {
    if (token === bindSeq) applyBrowserState(state);
  });
  void api
    .getState()
    .then((state) => {
      if (token === bindSeq) applyBrowserState(state);
    })
    .catch(() => undefined);

  return () => {
    if (token === bindSeq) bindSeq += 1;
    off();
    api.setVisible(false);
    useDesktopBrowser.setState((s) => ({ ...EMPTY_STATE, overlayCount: s.overlayCount }));
  };
}

/** 递增原生视图遮罩计数（弹窗/设置页/灯箱/全屏预览/抽屉打开时调用），立即隐藏原生 Chromium。 */
export function pushNativeBrowserOverlay() {
  useDesktopBrowser.setState((s) => ({ overlayCount: s.overlayCount + 1 }));
  browserApi()?.setVisible(false);
}

/** 递减原生视图遮罩计数（不低于 0）。 */
export function popNativeBrowserOverlay() {
  useDesktopBrowser.setState((s) => ({ overlayCount: Math.max(0, s.overlayCount - 1) }));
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
  browserApi()?.setVisible(visible && useDesktopBrowser.getState().overlayCount === 0);
}

export async function createDesktopBrowserTab(url?: string): Promise<string | null> {
  const api = browserApi();
  if (!api) return null;
  try {
    return await api.createTab(url);
  } catch (err) {
    reportError(err);
    return null;
  }
}

export const closeDesktopBrowserTab = async (id: string) => runTask(browserApi()?.closeTab(id));
export const activateDesktopBrowserTab = async (id: string) =>
  runTask(browserApi()?.activateTab(id));
export const navigateDesktopBrowser = async (url: string) => runTask(browserApi()?.navigate(url));
export const desktopBrowserNavAction = async (action: "back" | "forward" | "reload") =>
  runTask(browserApi()?.navAction(action));
export const toggleDesktopBrowserDevTools = async () => runTask(browserApi()?.toggleDevTools());
export const closeAllDesktopBrowserTabs = async () => runTask(browserApi()?.closeAllTabs());

/** 打开工作区「网页」标签并创建原生 Chromium 标签加载目标 URL。 */
export async function openDesktopBrowserUrl(sessionId: string, url: string): Promise<void> {
  if (!browserApi()) return;
  const safeUrl = normalizeDesktopBrowserUrl(url);
  if (!safeUrl) return;
  openWorkspaceTab(sessionId, "web");
  await createDesktopBrowserTab(safeUrl);
}

export type { DesktopBrowserBounds, DesktopBrowserState, DesktopBrowserTab };
