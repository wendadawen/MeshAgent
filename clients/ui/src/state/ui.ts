// 只存在本 Link 内存里的界面状态操作：输入草稿、右侧工作区、视图切换。

import { writeClipboardText } from "../lib/clipboard";
import { EMPTY_DRAFT, syncHubDraftText, type NewChatDraft } from "./drafts";
import { persistHubDraft } from "./draftPersistence";
import { isNarrowViewport } from "../lib/format";
import { usePrefs } from "./prefs";
import { writeNativeClipboard } from "./rpc";
import { toast, useMesh, type Dialog } from "./store";
import type {
  CdpTargetInfo,
  Draft,
  ImageAttachment,
  NarrowView,
  PanelState,
  PanelTab,
  PanelTabItem,
  ReviewFileItem,
} from "./types";

const hasOwn = (obj: object, key: string): boolean =>
  Object.prototype.hasOwnProperty.call(obj, key);
const UNSAFE_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const isSafeKey = (key: string): boolean => !UNSAFE_KEYS.has(key);
const ownGet = <T>(record: Record<string, T>, key: string): T | undefined =>
  isSafeKey(key) && hasOwn(record, key) ? record[key] : undefined;

export function draftOf(sessionId: string): Draft {
  return ownGet(useMesh.getState().drafts, sessionId) ?? EMPTY_DRAFT;
}

/** 只更新同一份新建草稿，切换后迟到的目录回包不应覆盖新页面。 */
export function updateNewChat(key: string, patch: Partial<Omit<NewChatDraft, "key">>) {
  useMesh.setState((s) => (s.newChat?.key === key ? { newChat: { ...s.newChat, ...patch } } : s));
}

export function setDraft(sessionId: string, draft: Draft) {
  if (!isSafeKey(sessionId)) return;
  const next: Draft = { text: draft.text, images: draft.images };
  useMesh.setState((s) => {
    persistHubDraft(s.hubId, sessionId, next.text);
    return { drafts: { ...s.drafts, [sessionId]: next } };
  });
}

/** 仅原子更新草稿图片列表（读取最新草稿文本，绝不覆盖异步读图期间继续输入的文字）。 */
export function updateDraftImages(
  sessionId: string,
  update: (images: ImageAttachment[]) => ImageAttachment[],
) {
  if (!isSafeKey(sessionId)) return;
  useMesh.setState((s) => {
    const cur = ownGet(s.drafts, sessionId) ?? EMPTY_DRAFT;
    const nextImages = update(cur.images);
    if (nextImages === cur.images) return s;
    return {
      drafts: {
        ...s.drafts,
        [sessionId]: { text: cur.text, images: nextImages },
      },
    };
  });
}

/** 仅同步草稿文本（值未变化时返回原引用，避免无意义的全局订阅扇出）。 */
export function syncDraftText(sessionId: string, text: string) {
  if (!isSafeKey(sessionId)) return;
  useMesh.setState((s) => {
    const cur = ownGet(s.drafts, sessionId);
    if ((cur?.text ?? "") === text) return s;
    persistHubDraft(s.hubId, sessionId, text);
    return {
      drafts: {
        ...s.drafts,
        [sessionId]: { text, images: cur?.images ?? EMPTY_DRAFT.images },
      },
    };
  });
}

/** 按归属 Hub 同步草稿文本（供切 Hub 或卸载时向旧 Hub 刷入防抖窗口内未落盘的末段输入）。 */
export function syncDraftTextForHub(hubId: string | null, sessionId: string, text: string) {
  useMesh.setState((s) => syncHubDraftText(s, hubId, sessionId, text));
}

/** 每个会话的工作区初始状态（默认无空白占位网页标签）。 */
export const DEFAULT_PANEL: PanelState = {
  open: false,
  tab: "files",
  tabs: [],
};

/** 顶栏网页标签稳定 ID（直接 1 对 1 绑定 Chrome CDP target）。 */
export function webTabIdForTarget(targetId: string): string {
  return `web:${targetId}`;
}

/** 从真实 Chrome 页面目标提取顶栏展示标题。 */
function formatWebTabTitle(target: Pick<CdpTargetInfo, "title" | "url">): string {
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
  if (!isSafeKey(sessionId)) return;
  useMesh.setState((s) => ({
    panels: { ...s.panels, [sessionId]: update(ownGet(s.panels, sessionId) ?? DEFAULT_PANEL) },
  }));
}

export function togglePanel(sessionId: string, narrow: boolean) {
  if (!isSafeKey(sessionId)) return;
  if (narrow) {
    useMesh.setState((s) => {
      const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
      return {
        panels: { ...s.panels, [sessionId]: { ...prev, open: true } },
        narrowView: "panel",
      };
    });
    return;
  }
  let nextOpen = false;
  useMesh.setState((s) => {
    const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
    nextOpen = !prev.open;
    const panels = { ...s.panels, [sessionId]: { ...prev, open: nextOpen } };
    // 宽屏手动收起工作区时同步清理残留的窄屏 panel 视图，避免平板旋回竖屏时工作区死灰复燃。
    if (!nextOpen && s.narrowView === "panel") {
      return { panels, narrowView: "chat" };
    }
    return { panels };
  });
  usePrefs
    .getState()
    .set(nextOpen ? { panelExpanded: true } : { panelExpanded: false, panelMaximized: false });
}

/** 切换桌面端右侧工作区最大化；若尚未展开则自动展开并最大化。 */
export function togglePanelMaximized(sessionId: string) {
  const prevOpen = ownGet(useMesh.getState().panels, sessionId)?.open ?? DEFAULT_PANEL.open;
  const prefs = usePrefs.getState();
  if (!prevOpen) {
    updatePanel(sessionId, (p) => ({ ...p, open: true }));
    prefs.set({ panelExpanded: true, panelMaximized: true });
    return;
  }
  prefs.set({ panelMaximized: !prefs.panelMaximized });
}

function setPanelMaximized(next: boolean) {
  usePrefs.getState().set({ panelMaximized: next });
}

export function selectTab(sessionId: string, tab: PanelTab) {
  updatePanel(sessionId, (p) => ({ ...p, tab }));
}

/** 打开右侧工作区并切至指定标签页（桌面端展开工作区，窄屏切换至面板视图）。 */
export function openWorkspaceTab(sessionId: string, tab: PanelTab) {
  if (!isSafeKey(sessionId)) return;
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tab },
      },
      narrowView: narrow ? "panel" : s.narrowView,
    };
  });
  if (!narrow) usePrefs.getState().set({ panelExpanded: true });
}

export function closeTab(sessionId: string, tabId: string) {
  updatePanel(sessionId, (p) => {
    const index = p.tabs.findIndex((t) => t.id === tabId);
    const remaining = p.tabs.filter((t) => t.id !== tabId);
    const fallback = remaining[Math.max(0, index - 1)]?.id ?? "files";
    return { ...p, tabs: remaining, tab: p.tab === tabId ? fallback : p.tab };
  });
}

const closingWebTargets = new Map<string, Set<string>>();
const webSyncGens = new Map<string, number>();
let webSyncBaseGen = 1;
let webSyncMaxGen = 1;

/** 标记指定会话的网页标签正在关闭，阻止并发刷新或慢列表回包将其复活。 */
export function markWebTargetClosing(sessionId: string, targetId: string) {
  let set = closingWebTargets.get(sessionId);
  if (!set) {
    set = new Set();
    closingWebTargets.set(sessionId, set);
  }
  set.add(targetId);
}

/** 结束指定网页标签的关闭中标记。 */
export function finishWebTargetClosing(sessionId: string, targetId: string) {
  const set = closingWebTargets.get(sessionId);
  if (!set) return;
  set.delete(targetId);
  if (set.size === 0) closingWebTargets.delete(sessionId);
}

/** 判断指定网页标签是否正处于关闭流程中。 */
export function isWebTargetClosing(sessionId: string, targetId: string): boolean {
  return closingWebTargets.get(sessionId)?.has(targetId) ?? false;
}

/** 读取指定会话当前的网页标签同步代际号。 */
export function getWebSyncGen(sessionId: string): number {
  return webSyncGens.get(sessionId) ?? webSyncBaseGen;
}

/** 递增并返回指定会话的网页标签同步代际号，使更早发出的慢列表同步自动失效。 */
export function bumpWebSyncGen(sessionId: string): number {
  const next = getWebSyncGen(sessionId) + 1;
  webSyncGens.set(sessionId, next);
  if (next > webSyncMaxGen) webSyncMaxGen = next;
  return next;
}

/** 推进全局代际基线并清空当前 Hub 的网页标签关闭中标记（切换或移除 Hub 时调用，永不归零以防跨 Hub 串写）。 */
export function clearWebTargetSyncState() {
  closingWebTargets.clear();
  webSyncGens.clear();
  webSyncBaseGen = webSyncMaxGen + 1;
  webSyncMaxGen = webSyncBaseGen;
}

/** 将 Hub 上当前根会话的真实 Chrome 页面列表直接同步到工作区顶栏（1 对 1 映射，不补占位空白标签）。 */
export function syncWebTabs(
  sessionId: string,
  port: number,
  targets: CdpTargetInfo[],
  activateTargetId?: string | null,
  expectedGen?: number,
) {
  if (expectedGen !== undefined && expectedGen !== getWebSyncGen(sessionId)) return;
  const closing = closingWebTargets.get(sessionId);
  const visibleTargets = closing?.size ? targets.filter((t) => !closing.has(t.id)) : targets;
  updatePanel(sessionId, (p) => {
    const targetById = new Map(visibleTargets.map((t) => [t.id, t]));
    const seenTargetIds = new Set<string>();
    const nextTabs: PanelTabItem[] = [];
    let activeWasRemovedWeb = false;

    for (const item of p.tabs) {
      const tid = item.cdpTarget?.id;
      if (!tid) continue;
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

    const addedWebTabs: PanelTabItem[] = visibleTargets
      .filter((t) => !seenTargetIds.has(t.id))
      .map((t) => ({
        id: webTabIdForTarget(t.id),
        title: formatWebTabTitle(t),
        cdpTarget: t,
        cdpPort: port,
      }));

    if (addedWebTabs.length > 0) {
      nextTabs.push(...addedWebTabs);
    }

    let nextTab = p.tab;
    const activateId =
      activateTargetId && !isWebTargetClosing(sessionId, activateTargetId)
        ? webTabIdForTarget(activateTargetId)
        : null;
    if (activateId && nextTabs.some((t) => t.id === activateId)) {
      nextTab = activateId;
    } else if (activeWasRemovedWeb) {
      nextTab = nextTabs[0]?.id ?? "files";
    }

    return { ...p, tabs: nextTabs, tab: nextTab };
  });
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
  if (!isSafeKey(sessionId)) return;
  useMesh.setState((s) => {
    persistHubDraft(s.hubId, sessionId, text);
    return {
      drafts: {
        ...s.drafts,
        [sessionId]: { text, images: ownGet(s.drafts, sessionId)?.images ?? EMPTY_DRAFT.images },
      },
      focusTick: s.focusTick + 1,
    };
  });
}

/** 跨端剪贴板写入：Android 优先走原生 ClipboardManager，其余平台走 Clipboard API 并自动回退到隐藏 textarea。 */
export function writeClipboard(text: string): Promise<boolean> {
  return writeClipboardText(text, writeNativeClipboard);
}

export async function copyText(text: string, message = "已复制"): Promise<boolean> {
  if (!text) return false;
  const ok = await writeClipboard(text).catch(() => false);
  toast(ok ? message : "复制失败，请手动长按选择复制", ok ? "copy" : "alert");
  return ok;
}

/** 同步用户手势内发起异步写入，Safari/WKWebView 需借 ClipboardItem Promise 保持手势上下文。 */
export async function copyAsyncText(load: Promise<string>, message = "已复制"): Promise<boolean> {
  const text = load.catch(() => "");
  if (typeof ClipboardItem !== "undefined" && typeof navigator.clipboard?.write === "function") {
    const data = text.then((value) => {
      if (!value) throw new Error("没有可复制的选区");
      return new Blob([value], { type: "text/plain" });
    });
    // 权限被拒时浏览器可能根本不读取数据，仍需接住空选区的拒绝。
    void data.catch(() => undefined);
    try {
      await navigator.clipboard.write([new ClipboardItem({ "text/plain": data })]);
      if (!(await text)) return false;
      toast(message, "copy");
      return true;
    } catch {
      // 不支持异步数据或剪贴板写入失败时再尝试原生桥与文本回退。
    }
  }
  return copyText(await text, message);
}

export const FILE_MENTION_DRAG_MIME = "application/x-mesh-file-mention";

let insertTick = 0;
const pendingComposerInserts: Array<{ sessionId: string; text: string; tick: number }> = [];

/** 将文件行号等引用片段插入指定会话输入框；未消费前同会话合并、跨会话入队保序，避免二次插入覆盖丢失。 */
export function insertToComposer(sessionId: string, text: string) {
  const clean = text.trim();
  if (!clean) return;
  if (!isNarrowViewport() && usePrefs.getState().panelMaximized) {
    setPanelMaximized(false);
  }
  insertTick += 1;
  const cur = useMesh.getState().composerInsert;
  if (cur !== null && cur.sessionId !== sessionId) {
    pendingComposerInserts.push({ sessionId, text: clean, tick: insertTick });
    return;
  }
  const mergedText = cur !== null ? `${cur.text}\n${clean}` : clean;
  const item = { sessionId, text: mergedText, tick: insertTick };
  useMesh.setState((s) => ({
    composerInsert: item,
    focusTick: s.focusTick + 1,
    narrowView: s.narrowView === "panel" ? "chat" : s.narrowView,
  }));
}

export function clearComposerInsert(tick: number) {
  useMesh.setState((s) => {
    if (s.composerInsert?.tick !== tick) return s;
    const next = pendingComposerInserts.shift() ?? null;
    if (!next) return { composerInsert: null };
    return {
      composerInsert: next,
      focusTick: s.focusTick + 1,
      narrowView: s.narrowView === "panel" ? "chat" : s.narrowView,
    };
  });
}

let workspaceReqTick = 0;

/** 在 MeshAgent 内部「文件」标签页打开工作区文件（支持直达 Diff 审阅视图、回合提交锚点与多文件连续翻阅）。 */
export function openWorkspaceFile(
  sessionId: string,
  path: string,
  line?: number,
  endLine?: number,
  opts?: {
    initialDiff?: boolean;
    fallbackDiff?: string;
    gitBaseSha?: string;
    gitHeadSha?: string;
    reviewFiles?: ReviewFileItem[];
    reviewIndex?: number;
  },
) {
  if (!isSafeKey(sessionId)) return;
  const clean = path.trim();
  if (!clean) return;
  const tick = (workspaceReqTick += 1);
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tab: "files" },
      },
      narrowView: narrow ? "panel" : s.narrowView,
      fileOpenRequest: {
        sessionId,
        path: clean,
        line,
        endLine,
        initialDiff: opts?.initialDiff,
        fallbackDiff: opts?.fallbackDiff,
        gitBaseSha: opts?.gitBaseSha,
        gitHeadSha: opts?.gitHeadSha,
        reviewFiles: opts?.reviewFiles,
        reviewIndex: opts?.reviewIndex,
        tick,
      },
    };
  });
  if (!narrow) usePrefs.getState().set({ panelExpanded: true });
}

/** 在工作区「Git」标签页直接打开指定提交详情并可选聚焦单个文件。 */
export function openWorkspaceCommit(sessionId: string, sha: string, filePath?: string) {
  if (!isSafeKey(sessionId)) return;
  const cleanSha = sha.trim();
  if (!cleanSha) return;
  const tick = (workspaceReqTick += 1);
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tab: "git" },
      },
      narrowView: narrow ? "panel" : s.narrowView,
      gitCommitRequest: {
        sessionId,
        sha: cleanSha,
        filePath: filePath?.trim() || undefined,
        tick,
      },
    };
  });
  if (!narrow) usePrefs.getState().set({ panelExpanded: true });
}

export function clearGitCommitRequest(tick: number) {
  useMesh.setState((s) => (s.gitCommitRequest?.tick === tick ? { gitCommitRequest: null } : s));
}

/** 在 MeshAgent 内部「文件」标签页展开并定位到指定工作区目录。 */
export function openWorkspaceDir(sessionId: string, dirPath: string) {
  if (!isSafeKey(sessionId)) return;
  const clean = dirPath.trim().replace(/^\/+|\/+$/g, "");
  if (!clean) return;
  const tick = (workspaceReqTick += 1);
  const narrow = isNarrowViewport();
  useMesh.setState((s) => {
    const prev = ownGet(s.panels, sessionId) ?? DEFAULT_PANEL;
    return {
      panels: {
        ...s.panels,
        [sessionId]: { ...prev, open: true, tab: "files" },
      },
      narrowView: narrow ? "panel" : s.narrowView,
      fileOpenRequest: { sessionId, path: clean, kind: "dir", tick },
    };
  });
  if (!narrow) usePrefs.getState().set({ panelExpanded: true });
}

export function clearFileOpenRequest(tick: number) {
  useMesh.setState((s) => (s.fileOpenRequest?.tick === tick ? { fileOpenRequest: null } : s));
}
