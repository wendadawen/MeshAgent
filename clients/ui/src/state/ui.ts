// 只存在本 Link 内存里的界面状态操作：输入草稿、右侧工作区、视图切换。

import { saveNativeFile, writeNativeClipboard } from "./connection";
import { reportError } from "./errors";
import { toast, useMesh, type Dialog } from "./store";
import type { CdpTargetInfo, Draft, NarrowView, PanelState, PanelTab, PanelTabItem } from "./types";

const EMPTY_DRAFT: Draft = { text: "", images: [] };

export function draftOf(sessionId: string): Draft {
  return useMesh.getState().drafts[sessionId] ?? EMPTY_DRAFT;
}

export function setDraft(sessionId: string, draft: Draft) {
  useMesh.setState((s) => ({ drafts: { ...s.drafts, [sessionId]: draft } }));
}

let tabSeq = 0;
const nextTabId = (prefix: string) => `${prefix}${(tabSeq += 1)}`;

/** 每个会话的工作区初始状态（默认一个网页入口与一个终端）。 */
export const DEFAULT_PANEL: PanelState = {
  open: false,
  tab: "files",
  tabs: [
    { id: "web", type: "web", title: "网页" },
    { id: "term", type: "term", title: "终端" },
  ],
};

/** 顶栏网页标签稳定 ID（直接 1 对 1 绑定 Chrome CDP target）。 */
export function webTabIdForTarget(targetId: string): string {
  return `web:${targetId}`;
}

/** 从真实 Chrome 页面目标提取顶栏展示标题。 */
export function formatWebTabTitle(target: Pick<CdpTargetInfo, "title" | "url">): string {
  const rawTitle = target.title.trim();
  if (rawTitle && rawTitle !== "about:blank") return rawTitle;
  const rawUrl = target.url.trim();
  if (rawUrl && rawUrl !== "about:blank" && !rawUrl.startsWith("chrome://newtab")) {
    try {
      const parsed = new URL(rawUrl);
      return parsed.host || rawUrl;
    } catch {
      return rawUrl;
    }
  }
  return "新标签页";
}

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
    const fallback = tabs[Math.max(0, index - 1)]?.id ?? "proc";
    return { ...p, tabs, tab: p.tab === tabId ? fallback : p.tab };
  });
}

/** 将 Hub 上当前根会话的真实 Chrome 页面列表直接同步到工作区顶栏（1 对 1 映射，不套双层标签栏）。 */
export function syncWebTabs(
  sessionId: string,
  port: number,
  targets: CdpTargetInfo[],
  activateTargetId?: string | null,
) {
  updatePanel(sessionId, (p) => {
    const targetById = new Map(targets.map((t) => [t.id, t]));
    const seenTargetIds = new Set<string>();
    const nextTabs: PanelTabItem[] = [];
    let placeholderAt = -1;
    let activeWasPlaceholder = false;
    let activeWasRemovedWeb = false;

    for (const item of p.tabs) {
      if (item.type !== "web") {
        nextTabs.push(item);
        continue;
      }
      const tid = item.cdpTarget?.id;
      if (!tid) {
        if (placeholderAt < 0) placeholderAt = nextTabs.length;
        if (p.tab === item.id) activeWasPlaceholder = true;
        continue;
      }
      const live = targetById.get(tid);
      if (live) {
        seenTargetIds.add(tid);
        nextTabs.push({
          ...item,
          title: formatWebTabTitle(live),
          cdpTarget: live,
          cdpPort: port,
        });
      } else if (p.tab === item.id) {
        activeWasRemovedWeb = true;
      }
    }

    const addedWebTabs: PanelTabItem[] = targets
      .filter((t) => !seenTargetIds.has(t.id))
      .map((t) => ({
        id: webTabIdForTarget(t.id),
        type: "web",
        title: formatWebTabTitle(t),
        cdpTarget: t,
        cdpPort: port,
      }));

    if (addedWebTabs.length > 0) {
      if (placeholderAt >= 0) {
        nextTabs.splice(placeholderAt, 0, ...addedWebTabs);
      } else {
        nextTabs.push(...addedWebTabs);
      }
    }

    let nextTab = p.tab;
    const activateId = activateTargetId ? webTabIdForTarget(activateTargetId) : null;
    if (activateId && nextTabs.some((t) => t.id === activateId)) {
      nextTab = activateId;
    } else if (activeWasPlaceholder || activeWasRemovedWeb) {
      const firstWeb = nextTabs.find((t) => t.type === "web");
      nextTab = firstWeb ? firstWeb.id : "proc";
    }

    return { ...p, tabs: nextTabs, tab: nextTab };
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

/** 跨端剪贴板写入：Android 优先走原生 ClipboardManager，其余平台走 Clipboard API 并自动回退到隐藏 textarea。 */
export async function writeClipboard(text: string): Promise<boolean> {
  try {
    const native = await writeNativeClipboard(text);
    if (native !== null) return native;
  } catch {
    // 原生桥异常时回退到 Web 剪贴板链路
  }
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
    const activeWeb = prev.tabs.find((t) => t.id === prev.tab && t.type === "web");
    const existingWeb = activeWeb ?? prev.tabs.find((t) => t.type === "web");
    const webTabId = existingWeb?.id ?? nextTabId("w");
    const tabs = existingWeb
      ? prev.tabs
      : [...prev.tabs, { id: webTabId, type: "web" as const, title: "网页" }];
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

function bytesToBase64(bytes: Uint8Array): string {
  const parts: string[] = [];
  const step = 0x8000;
  for (let i = 0; i < bytes.length; i += step) {
    const slice = bytes.subarray(i, i + step);
    let bin = "";
    for (let j = 0; j < slice.length; j += 1) {
      bin += String.fromCharCode(slice[j] ?? 0);
    }
    parts.push(bin);
  }
  return btoa(parts.join(""));
}

function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(b64);
  const buf = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buf);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

/** 统一文件下载入口：移动端优先走宿主原生写入系统「下载」目录并提示，桌面/浏览器端走标准 Blob 下载。 */
export async function downloadFile(input: {
  fileName: string;
  mimeType: string;
  base64?: string;
  text?: string;
}): Promise<void> {
  try {
    const b64 =
      input.base64 !== undefined
        ? input.base64
        : bytesToBase64(new TextEncoder().encode(input.text ?? ""));
    const saved = await saveNativeFile({
      fileName: input.fileName,
      mimeType: input.mimeType,
      base64: b64,
    });
    if (saved !== null) {
      toast(`已保存到「下载」：${saved}`, "check");
      return;
    }
    const blob =
      input.base64 !== undefined
        ? new Blob([base64ToBytes(input.base64)], { type: input.mimeType })
        : new Blob([input.text ?? ""], { type: input.mimeType });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = input.fileName;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  } catch (err) {
    reportError(err);
  }
}
