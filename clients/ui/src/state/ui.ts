// 只存在本 Link 内存里的界面状态操作：输入草稿、右侧工作区、视图切换。

import { toast, useMesh, type Dialog } from "./store";
import type { Draft, NarrowView, PanelState, PanelTab } from "./types";

const EMPTY_DRAFT: Draft = { text: "", images: [] };

export function draftOf(sessionId: string): Draft {
  return useMesh.getState().drafts[sessionId] ?? EMPTY_DRAFT;
}

export function setDraft(sessionId: string, draft: Draft) {
  useMesh.setState((s) => ({ drafts: { ...s.drafts, [sessionId]: draft } }));
}

let tabSeq = 0;
const nextTabId = (prefix: string) => `${prefix}${(tabSeq += 1)}`;

/** 每个会话的工作区初始状态（默认一个新标签页和一个终端）。 */
export const DEFAULT_PANEL: PanelState = {
  open: false,
  tab: "files",
  tabs: [
    { id: "web", type: "web", title: "新标签页" },
    { id: "term", type: "term", title: "终端" },
  ],
};

function updatePanel(sessionId: string, update: (p: PanelState) => PanelState) {
  useMesh.setState((s) => ({
    panels: { ...s.panels, [sessionId]: update(s.panels[sessionId] ?? DEFAULT_PANEL) },
  }));
}

export function togglePanel(sessionId: string, narrow: boolean) {
  if (narrow) {
    setNarrowView("panel");
    return;
  }
  updatePanel(sessionId, (p) => ({ ...p, open: !p.open }));
}

export function selectTab(sessionId: string, tab: PanelTab) {
  updatePanel(sessionId, (p) => ({ ...p, tab }));
}

export function addTab(sessionId: string, type: "term" | "web") {
  updatePanel(sessionId, (p) => {
    const same = p.tabs.filter((t) => t.type === type).length;
    const title = type === "web" ? "新标签页" : same ? `终端 ${same + 1}` : "终端";
    const tab = { id: nextTabId(type === "web" ? "w" : "t"), type, title };
    return { ...p, tabs: [...p.tabs, tab], tab: tab.id };
  });
}

export function closeTab(sessionId: string, tabId: string) {
  updatePanel(sessionId, (p) => {
    const index = p.tabs.findIndex((t) => t.id === tabId);
    const tabs = p.tabs.filter((t) => t.id !== tabId);
    const fallback = tabs[Math.max(0, index - 1)]?.id ?? "bg";
    return { ...p, tabs, tab: p.tab === tabId ? fallback : p.tab };
  });
}

/** 为指定终端标签页记录或清空已绑定的 Hub 远端 PTY ID。 */
export function bindTabTerminal(sessionId: string, tabId: string, terminalId: string | undefined) {
  updatePanel(sessionId, (p) => ({
    ...p,
    tabs: p.tabs.map((t) => (t.id === tabId ? { ...t, terminalId } : t)),
  }));
}

export function setNarrowView(view: NarrowView) {
  useMesh.setState({ narrowView: view });
}

export function openSettings(page?: string) {
  useMesh.setState((s) => ({
    mode: "settings",
    narrowView: "chat",
    settingsPage: page ?? s.settingsPage,
  }));
}

export function openDialog(dialog: Dialog) {
  useMesh.setState({ dialog });
}

export function closeDialog() {
  useMesh.setState({ dialog: null });
}

export function openLightbox(src: string | null) {
  useMesh.setState({ lightbox: src });
}

/** 填入草稿并让输入框获得焦点（空会话的建议用）。 */
export function fillComposer(sessionId: string, text: string) {
  useMesh.setState((s) => ({
    drafts: { ...s.drafts, [sessionId]: { ...(s.drafts[sessionId] ?? EMPTY_DRAFT), text } },
    focusTick: s.focusTick + 1,
  }));
}

/** 跨端剪贴板写入：优先 Clipboard API，受限时自动回退到隐藏 textarea，返回真实成败。 */
export async function writeClipboard(text: string): Promise<boolean> {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // 部分 WebView 在失焦或权限受限时拒绝 Clipboard API，走回退路径。
    }
  }
  const box = document.createElement("textarea");
  box.value = text;
  box.setAttribute("readonly", "");
  box.style.position = "fixed";
  box.style.opacity = "0";
  box.style.pointerEvents = "none";
  document.body.appendChild(box);
  try {
    box.focus({ preventScroll: true });
    box.select();
    box.setSelectionRange(0, box.value.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    document.body.removeChild(box);
  }
}

export function copyText(text: string, message = "已复制") {
  void writeClipboard(text).then((ok) => {
    toast(ok ? message : "复制失败，请手动长按选择复制", ok ? "copy" : "alert");
  });
}

/** 同步用户手势内发起异步取文本写剪贴板（Safari/WKWebView 需借 ClipboardItem Promise 保持手势上下文）。 */
export function copyAsyncText(load: Promise<string>, message = "已复制") {
  const canItem =
    typeof ClipboardItem !== "undefined" && typeof navigator.clipboard?.write === "function";
  if (canItem) {
    const item = new ClipboardItem({
      "text/plain": load.then((t) => new Blob([t], { type: "text/plain" })),
    });
    void navigator.clipboard.write([item]).then(
      () => {
        void load.then((t) => {
          if (t) toast(message, "copy");
        });
      },
      () => {
        void load.then((t) => {
          if (t) copyText(t, message);
        });
      },
    );
    return;
  }
  void load.then((t) => {
    if (t) copyText(t, message);
  });
}

let insertTick = 0;

/** 将文件行号等引用片段插入指定会话输入框，并唤醒聚焦。 */
export function insertToComposer(sessionId: string, text: string) {
  const clean = text.trim();
  if (!clean) return;
  insertTick += 1;
  useMesh.setState((s) => ({
    composerInsert: { sessionId, text: clean, tick: insertTick },
    focusTick: s.focusTick + 1,
    narrowView: s.narrowView === "panel" ? "chat" : s.narrowView,
  }));
}

export function clearComposerInsert(tick: number) {
  useMesh.setState((s) => (s.composerInsert?.tick === tick ? { composerInsert: null } : s));
}

function isNarrowViewport(): boolean {
  return (
    typeof window !== "undefined" && Boolean(window.matchMedia?.("(max-width: 959px)").matches)
  );
}

let workspaceReqTick = 0;

/** 在 MeshAgent 内部「文件」标签页打开工作区文件（桌面自动展开右侧工作区，窄屏自动切至面板视图）。 */
export function openWorkspaceFile(
  sessionId: string,
  path: string,
  line?: number,
  endLine?: number,
) {
  const clean = path.trim();
  if (!clean) return;
  const tick = (workspaceReqTick += 1);
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = s.panels[sessionId] ?? DEFAULT_PANEL;
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tab: "files" },
      },
      narrowView: narrow ? "panel" : s.narrowView,
      fileOpenRequest: { sessionId, path: clean, line, endLine, tick },
    };
  });
}

export function clearFileOpenRequest(tick: number) {
  useMesh.setState((s) => (s.fileOpenRequest?.tick === tick ? { fileOpenRequest: null } : s));
}

/** 在 Hub 宿主机 Chrome 上打开网页并在 MeshAgent 内部「网页」标签页展示（绝不跳出到系统浏览器）。 */
export function openWorkspaceWeb(sessionId: string, url: string) {
  const clean = url.trim();
  if (!clean) return;
  const tick = (workspaceReqTick += 1);
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = s.panels[sessionId] ?? DEFAULT_PANEL;
    const existingWeb = prev.tabs.find((t) => t.type === "web");
    const webTabId = existingWeb?.id ?? nextTabId("w");
    const tabs = existingWeb
      ? prev.tabs
      : [...prev.tabs, { id: webTabId, type: "web" as const, title: "新标签页" }];
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tabs, tab: webTabId },
      },
      narrowView: narrow ? "panel" : s.narrowView,
      webOpenRequest: { sessionId, url: clean, tick },
    };
  });
}

export function clearWebOpenRequest(tick: number) {
  useMesh.setState((s) => (s.webOpenRequest?.tick === tick ? { webOpenRequest: null } : s));
}
