// Batch 2C-2A 视图层 P0/P1/P2 回归单测：DecisionDock、GitTab 复位、高亮隔离、全屏不重挂、弹窗/菜单/HTML 超时与 Esc。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession as baseMakeSession, PROVIDERS } from "../src/bridge/mockData";
import { Dialog } from "../src/components/overlays";
import type { EventEnvelope, Session, WorktreeInfo } from "../src/protocol";
import * as actions from "../src/state/actions";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import {
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { createEmptyHubState, ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import type { FileContent, PendingItem } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { AppShell } from "../src/views/AppShell";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { NewChat } from "../src/views/chat/NewChat";
import { FileContextMenu } from "../src/views/workspace/FileContextMenu";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  createHighlightOwner,
  MD_SEARCH_ACTIVE_HIGHLIGHT,
  MD_SEARCH_HIGHLIGHT,
} from "../src/views/workspace/markdownHighlight";
import { WebOverlayDialogs } from "../src/views/workspace/WebOverlayDialogs";
import { Workspace } from "../src/views/workspace/Workspace";
import { WorktreeDialog } from "../src/views/workspace/WorktreeDialog";
import { DEFAULT_TEST_CAPS, testConnectedState } from "./fixtures/bridge";

const noop = () => undefined;

const makeSession = (overrides: Partial<Session> & { id: string }): Session =>
  baseMakeSession({ title: "测试会话", provider: "codex", model: "m1", ...overrides });

function mkTimeline(sid: string, events: EventEnvelope["event"][]) {
  return foldEvents(
    events.map((event, i) => ({ seq: i + 1, ts: 100 + i, session_id: sid, event })),
    { ...EMPTY_TIMELINE, loaded: true, firstSeq: 1, lastSeq: 1 },
  );
}

const mkFile = (path: string, content: string): FileContent => ({
  path,
  content,
  truncated: false,
  size: content.length,
  binary: false,
  mime_type: null,
  data_base64: null,
});

const mkWt = (path: string, branch: string): WorktreeInfo => ({
  path,
  branch,
  head_sha: "abc",
  is_main: true,
  is_managed: false,
  dirty: false,
  active_sessions: 1,
});

const mkGraph = (branch: string, repo_root: string, path: string) => ({
  branch,
  repo_root,
  dirty_dirs: [],
  dirty_files: [{ path, status: "M", staged: false }],
  branches: [],
  commits: [],
});

beforeEach(() => {
  window.localStorage.clear();
  resetQuestionDraftsForTest();
  useMesh.setState({
    ...createEmptyHubState(),
    hubId: "hub-1",
    connection: testConnectedState("hub-1", "Hub"),
    providers: PROVIDERS,
    drafts: {},
    hubDrafts: {},
    toasts: [],
  });
  vi.spyOn(connection, "capabilities").mockReturnValue(DEFAULT_TEST_CAPS);
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("P0: DecisionDock 草稿保护、真实 PendingItem、缓存同步与无障碍标签页", () => {
  it("answer 返回 false 时绝不清空用户草稿，返回 true 后才清空", async () => {
    const session = makeSession({ id: "s1", status: "waiting_approval" });
    useMesh.setState({
      sessions: [session],
      activeId: session.id,
      timelines: {
        s1: mkTimeline("s1", [
          { type: "turn_started", turn_id: "t1", kind: "chat" },
          {
            type: "question_requested",
            request: {
              id: "q1",
              session_id: "s1",
              created_at: 100,
              items: [
                {
                  id: "i1",
                  prompt: "选择部署方式",
                  options: [{ id: "o1", label: "灰度" }],
                  multi_select: false,
                },
              ],
              deferred: false,
              awaiting_parent: false,
            },
          },
        ]),
      },
    });
    patchQuestionDraft("hub-1", "s1", "q1", { singleDraft: "我的手写方案" });

    const answerSpy = vi.spyOn(actions, "answer").mockResolvedValueOnce(false);
    render(<DecisionDock session={session} />);
    fireEvent.click(screen.getByRole("button", { name: "回答" }));
    await waitFor(() => expect(answerSpy).toHaveBeenCalledWith("s1", "q1", "我的手写方案"));
    expect(getQuestionDraft("hub-1", "s1", "q1").singleDraft).toBe("我的手写方案");

    answerSpy.mockResolvedValueOnce(true);
    fireEvent.click(screen.getByRole("button", { name: "回答" }));
    await waitFor(() => expect(answerSpy).toHaveBeenCalledTimes(2));
    expect(getQuestionDraft("hub-1", "s1", "q1").singleDraft).toBe("");
  });

  it("未缓存子会话保留真实 tool/多选多题；改名不重拉 RPC；解决即剔除；断线清空；键盘切 tab", async () => {
    const parent = makeSession({ id: "p1", title: "主会话" });
    const child = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "子任务A",
      status: "waiting_approval",
    });
    const pendingList: PendingItem[] = [
      {
        kind: "approval",
        sessionId: "c1",
        ts: 100,
        id: "ap1",
        tool: "shell_exec",
        command: "ls -la",
        reason: "检查文件",
      },
      {
        kind: "question",
        sessionId: "c1",
        ts: 200,
        id: "q1",
        deferred: true,
        prompt: "第1题\n第2题",
        options: [],
        items: [
          {
            id: "qi1",
            prompt: "选择特性（多选）",
            options: [
              { id: "a", label: "日志" },
              { id: "b", label: "指标" },
            ],
            multi_select: true,
          },
          {
            id: "qi2",
            prompt: "确认环境",
            options: [{ id: "prod", label: "生产" }],
            multi_select: false,
          },
        ],
      },
    ];
    const loadSpy = vi.spyOn(hubActions, "loadPending").mockResolvedValue(pendingList);
    vi.spyOn(connection, "capabilities").mockReturnValue({
      ...DEFAULT_TEST_CAPS,
      platform: "linux",
    });

    useMesh.setState({ sessions: [parent, child], activeId: "p1" });
    render(<DecisionDock session={parent} />);

    expect(await screen.findByText("shell_exec")).toBeTruthy();
    expect(loadSpy).toHaveBeenCalledTimes(1);

    const tabs = screen.getAllByRole("tab");
    expect(tabs).toHaveLength(2);
    const panelId = tabs[0]!.getAttribute("aria-controls");
    expect(panelId).toBeTruthy();
    expect(screen.getByRole("tabpanel").id).toBe(panelId);

    fireEvent.keyDown(tabs[0]!, { key: "ArrowRight" });
    expect(tabs[1]!.getAttribute("aria-selected")).toBe("true");
    expect(screen.getByText("1 / 2")).toBeTruthy();
    fireEvent.focus(screen.getByPlaceholderText(/补充|其他|自定义/));
    expect(screen.getByText("Alt+1")).toBeTruthy();

    // 子会话仅改名不触发 loadPending
    act(() => {
      useMesh.setState({ sessions: [parent, { ...child, title: "子任务A-改名" }] });
    });
    expect(loadSpy).toHaveBeenCalledTimes(1);
    expect(screen.getAllByRole("tab")[0]!.textContent).toContain("子任务A-改名");

    // 缓存子会话收到 approval_resolved 立即同步剔除本地项
    loadSpy.mockImplementation(() => new Promise(noop));
    act(() => {
      useMesh.setState((s) => ({
        timelines: {
          ...s.timelines,
          c1: mkTimeline("c1", [
            { type: "turn_started", turn_id: "t1", kind: "chat" },
            {
              type: "approval_requested",
              request: {
                id: "ap1",
                session_id: "c1",
                created_at: 100,
                tool_name: "shell_exec",
                summary: "ls -la",
                detail: "检查文件",
              },
            },
          ]),
        },
      }));
      ingest([
        {
          seq: 2,
          ts: 300,
          session_id: "c1",
          event: { type: "approval_resolved", approval_id: "ap1", decision: "allow" },
        },
      ]);
    });
    expect(screen.queryByText("shell_exec")).toBeNull();
    expect(screen.getByText("1 / 2")).toBeTruthy();

    // 断线后立即清空子会话待决项
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    expect(screen.queryByRole("tabpanel")).toBeNull();
    expect(screen.queryByText("1 / 2")).toBeNull();
  });
});

describe("P0: Workspace GitTab 切 cwd 彻底卸载重挂清零", () => {
  it("session.cwd 变更时 GitTab 卸载重挂彻底清空旧展开与筛选态", async () => {
    const s1 = makeSession({ id: "s1", cwd: "/repo-a" });
    const graphSpy = vi
      .spyOn(workspace, "loadGitGraph")
      .mockResolvedValue(mkGraph("main", "/repo-a", "a.ts"));
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "git", tabs: [] } },
    });

    const { rerender } = render(<Workspace narrow={false} />);
    await screen.findByText("1 项未提交");
    fireEvent.click(screen.getByRole("button", { name: "1 项未提交" }));
    expect(screen.getByText("a.ts")).toBeTruthy();

    graphSpy.mockResolvedValueOnce(mkGraph("wt/new", "/repo-b", "b.ts"));
    act(() => {
      useMesh.setState({ sessions: [{ ...s1, cwd: "/repo-b" }] });
    });
    rerender(<Workspace narrow={false} />);
    await waitFor(() => expect(graphSpy).toHaveBeenCalledTimes(2));
    expect(screen.queryByText("a.ts")).toBeNull();
    expect(screen.queryByText("b.ts")).toBeNull();
  });
});

describe("P1: markdownHighlight 持有者隔离、全屏不重挂、WorktreeDialog 与 FileContextMenu", () => {
  it("CSS.highlights 由持有者 Token 隔离，旧预览清理不会误删活跃预览高亮", () => {
    const store = new Map<string, unknown>();
    const registry = {
      set: vi.fn((k: string, v: unknown) => store.set(k, v)),
      delete: vi.fn((k: string) => store.delete(k)),
    };
    class FakeHighlight {
      ranges: unknown[];
      constructor(...ranges: unknown[]) {
        this.ranges = ranges;
      }
    }
    const origCss = (globalThis as { CSS?: unknown }).CSS;
    const origHl = (globalThis as { Highlight?: unknown }).Highlight;
    Object.defineProperty(globalThis, "CSS", {
      value: { highlights: registry },
      configurable: true,
    });
    Object.defineProperty(globalThis, "Highlight", { value: FakeHighlight, configurable: true });

    try {
      const rootA = document.createElement("div");
      rootA.innerHTML = "<p>alpha beta</p>";
      const rootB = document.createElement("div");
      rootB.innerHTML = "<p>alpha gamma alpha</p>";
      const ownerA = createHighlightOwner();
      const ownerB = createHighlightOwner();

      applyMarkdownSearchHighlight(rootA, "alpha", 0, { scroll: false, owner: ownerA });
      applyMarkdownSearchHighlight(rootB, "alpha", 0, { scroll: false, owner: ownerB });
      expect(store.has(MD_SEARCH_HIGHLIGHT)).toBe(true);
      expect(store.has(MD_SEARCH_ACTIVE_HIGHLIGHT)).toBe(true);

      clearMarkdownSearchHighlight(rootA, ownerA);
      expect(store.has(MD_SEARCH_HIGHLIGHT)).toBe(true);
      expect(store.has(MD_SEARCH_ACTIVE_HIGHLIGHT)).toBe(true);

      clearMarkdownSearchHighlight(rootB, ownerB);
      expect(store.has(MD_SEARCH_HIGHLIGHT)).toBe(false);
      expect(store.has(MD_SEARCH_ACTIVE_HIGHLIGHT)).toBe(false);
    } finally {
      Object.defineProperty(globalThis, "CSS", { value: origCss, configurable: true });
      Object.defineProperty(globalThis, "Highlight", { value: origHl, configurable: true });
    }
  });

  it("全屏预览保持原挂载节点不重挂，提供焦点陷阱，且叠放 Dialog 时由 Dialog 优先响应 Esc", () => {
    const onDialogClose = vi.fn();
    const preview = (
      <aside data-workspace-panel="true">
        <FilePreviewPane
          sessionId="s1"
          file={mkFile("note.md", "# 标题")}
          onBack={noop}
          onRefresh={noop}
        />
      </aside>
    );
    const { container, rerender } = render(preview);
    const panel = container.querySelector('[data-workspace-panel="true"]') as HTMLElement;
    const nodeBefore = panel.firstElementChild as HTMLElement;

    fireEvent.click(screen.getByTitle("全屏阅读"));
    expect(panel.firstElementChild).toBe(nodeBefore);
    expect(panel.getAttribute("data-fullscreen-child")).toBe("true");
    expect(nodeBefore.contains(document.activeElement)).toBe(true);

    rerender(
      <>
        {preview}
        <Dialog title="测试弹窗" onClose={onDialogClose}>
          <button type="button">确定</button>
        </Dialog>
      </>,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onDialogClose).toHaveBeenCalledTimes(1);
    expect(panel.getAttribute("data-fullscreen-child")).toBe("true");

    rerender(preview);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(panel.hasAttribute("data-fullscreen-child")).toBe(false);
  });

  it("WorktreeDialog 不传 narrow 窄框且切会话后丢弃过期 listWorktrees 回包", async () => {
    let resolveS1: (list: WorktreeInfo[]) => void = noop;
    vi.spyOn(workspace, "listWorktrees").mockImplementation((sid) =>
      sid === "s1"
        ? new Promise((r) => {
            resolveS1 = r;
          })
        : Promise.resolve([mkWt("/repo-s2", "feat/s2")]),
    );

    const { rerender } = render(
      <WorktreeDialog sessionId="s1" currentBranch="main" onClose={noop} />,
    );
    expect(screen.getByRole("dialog", { name: "隔离 Worktree 管理" }).className).not.toContain(
      "dlgNarrow",
    );

    rerender(<WorktreeDialog sessionId="s2" currentBranch="feat/s2" onClose={noop} />);
    expect(await screen.findByText("feat/s2")).toBeTruthy();

    await act(async () => {
      resolveS1([mkWt("/repo-s1", "stale/s1")]);
      await Promise.resolve();
    });
    expect(screen.queryByText("stale/s1")).toBeNull();
    expect(screen.getByText("feat/s2")).toBeTruthy();
  });

  it("FileContextMenu 支持初始聚焦、方向键/Home/End、关闭归还焦点与缩放重算坐标", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "触发源";
    document.body.appendChild(trigger);
    trigger.focus();

    const { unmount } = render(
      <FileContextMenu
        menu={{
          entry: { name: "a.ts", path: "src/a.ts", is_dir: false, size: 10, git_status: "M" },
          x: 500,
          y: 400,
        }}
        onClose={noop}
        onCopyPath={noop}
        onInsertRef={noop}
        onViewDiff={noop}
      />,
    );

    const menu = screen.getByRole("menu", { name: "文件操作菜单" });
    const items = within(menu).getAllByRole("menuitem");
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.keyDown(menu, { key: "End" });
    expect(document.activeElement).toBe(items[2]);
    fireEvent.keyDown(menu, { key: "Home" });
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(menu, { key: "ArrowUp" });
    expect(document.activeElement).toBe(items[2]);

    const origW = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { value: 300, configurable: true });
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      cb(0);
      return 1;
    });
    fireEvent(window, new Event("resize"));
    expect(parseInt(menu.style.getPropertyValue("--ctx-x"), 10)).toBeLessThanOrEqual(300 - 192 - 8);
    Object.defineProperty(window, "innerWidth", { value: origW, configurable: true });

    unmount();
    expect(document.activeElement).toBe(trigger);
    trigger.remove();
  });
});

describe("P1/P2: AppShell 全屏阻断、WebOverlayDialogs Esc、NewChat Dialog 与 HtmlDoubleBuffer 超时", () => {
  it("AppShell 在全屏预览开启时阻断 Ctrl+Tab 与 Mod+K", () => {
    useMesh.setState({
      sessions: [
        makeSession({ id: "s1", title: "会话1" }),
        makeSession({ id: "s2", title: "会话2" }),
      ],
      activeId: "s1",
    });
    const overlay = document.createElement("div");
    overlay.setAttribute("data-fullscreen-overlay", "true");
    document.body.appendChild(overlay);
    try {
      render(<AppShell />);
      fireEvent.keyDown(window, { key: "Tab", ctrlKey: true });
      expect(useMesh.getState().activeId).toBe("s1");
      fireEvent.keyDown(window, { key: "k", metaKey: true });
      expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();
    } finally {
      overlay.remove();
    }
  });

  it("WebOverlayDialogs 为 alert/confirm/fileChooser/selectMenu 统一注册 Esc 处理", () => {
    const onRespond = vi.fn();
    const onCancelFiles = vi.fn();
    const onCloseSelect = vi.fn();
    const base = {
      dialog: null,
      selectMenu: null,
      fileChooser: null,
      onRespondDialog: onRespond,
      onSubmitSelect: noop,
      onCloseSelect,
      onSubmitFiles: noop,
      onCancelFiles,
    };
    const mkDlg = (dialogType: "alert" | "confirm") => ({
      tabId: "t1",
      dialogType,
      message: "提示",
      defaultPrompt: "",
      url: "",
    });
    const { rerender } = render(<WebOverlayDialogs {...base} dialog={mkDlg("alert")} />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onRespond).toHaveBeenCalledWith(true);

    rerender(<WebOverlayDialogs {...base} dialog={mkDlg("confirm")} />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onRespond).toHaveBeenCalledWith(false);

    rerender(
      <WebOverlayDialogs
        {...base}
        fileChooser={{ tabId: "t1", backendNodeId: 1, mode: "single", accept: [] }}
      />,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancelFiles).toHaveBeenCalledTimes(1);

    rerender(
      <WebOverlayDialogs
        {...base}
        selectMenu={{
          tabId: "t1",
          selectorId: "sel1",
          multiple: false,
          options: [{ index: 0, label: "A", value: "a", selected: false, disabled: false }],
        }}
      />,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCloseSelect).toHaveBeenCalledTimes(1);
  });

  it("NewChat 目录弹窗复用 Dialog，静默校验初始目录并支持 Esc 关闭", async () => {
    vi.spyOn(connection, "invoke").mockResolvedValue({
      type: "dirs",
      current: "/repo",
      parent: "/",
      entries: [],
    });
    render(
      <NewChat
        draft={{ key: "new-1", dir: "/repo", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={noop}
      />,
    );
    await waitFor(() => expect(screen.getByTitle("/repo")).toBeTruthy());
    fireEvent.click(screen.getByTitle("/repo"));
    expect(screen.getByRole("dialog", { name: "选择项目目录" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "选择项目目录" })).toBeNull();
  });

  it("HtmlDoubleBuffer standby 超时后保留旧帧并展示超时提示与重试按钮", () => {
    vi.useFakeTimers();
    const createUrlSpy = vi
      .spyOn(URL, "createObjectURL")
      .mockImplementation(() => `blob:frame-${Math.random()}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(noop);

    const { rerender } = render(
      <HtmlDoubleBuffer
        title="demo.html"
        html="<h1>v1</h1>"
        onOpenExternal={noop}
        onCopyLink={noop}
      />,
    );
    const activeFrame = document.querySelector(
      'iframe[data-buffer-role="active"]',
    ) as HTMLIFrameElement;
    fireEvent.load(activeFrame);

    rerender(
      <HtmlDoubleBuffer
        title="demo.html"
        html="<h1>v2</h1>"
        onOpenExternal={noop}
        onCopyLink={noop}
      />,
    );
    const callsBeforeRetry = createUrlSpy.mock.calls.length;
    act(() => {
      vi.advanceTimersByTime(5100);
    });
    expect(screen.getByText(/新内容渲染超时/)).toBeTruthy();
    expect(document.querySelector('iframe[data-buffer-role="active"]')).toBe(activeFrame);

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(createUrlSpy.mock.calls.length).toBeGreaterThan(callsBeforeRetry);
    expect(screen.queryByText(/新内容渲染超时/)).toBeNull();
  });
});
