// R1-1C 工作区回归测试：Portal 浮层、顶栏最大化、实时 Worktree、HTML 双缓冲、图片缩放、PDF/Markdown 跨节点高亮、Git/Files/Web/Review 联动。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import type { CdpTargetInfo, FileContent } from "../src/state/types";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import {
  clearReviewAnnotationsForHub,
  listReviewAnnotations,
} from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import { syncWebTabs } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { FileContextMenu } from "../src/views/workspace/FileContextMenu";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import { ImageZoomView } from "../src/views/workspace/ImageZoomView";
import { ReviewBatchDock, ReviewSelectionBar } from "../src/views/workspace/ReviewQuoteBar";
import { WebOverlayDialogs } from "../src/views/workspace/WebOverlayDialogs";
import { WebStage } from "../src/views/workspace/WebStage";
import { WebTab } from "../src/views/workspace/WebTab";
import { Workspace } from "../src/views/workspace/Workspace";
import { WorktreeDialog } from "../src/views/workspace/WorktreeDialog";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  collectMarkdownTextMatches,
} from "../src/views/workspace/markdownHighlight";
import * as previewAssets from "../src/views/workspace/usePreviewAssets";
import * as viewport from "../src/views/workspace/webViewport";
import { testConnectedState } from "./fixtures/bridge";

const mkFile = (path: string, content: string): FileContent => ({
  path,
  content,
  size: content.length,
  truncated: false,
  binary: false,
  mime_type: null,
  data_base64: null,
});

const mkTarget = (id: string, title: string, url: string): CdpTargetInfo => ({
  id,
  title,
  url,
  ws_url: `ws://127.0.0.1:9222/${id}`,
});

const mkHtml = (html: string, title = "t.html") => (
  <HtmlDoubleBuffer title={title} html={html} onOpenExternal={noop} onCopyLink={noop} />
);

const mockMacCaps = () => {
  const base = connection.capabilities();
  return vi.spyOn(connection, "capabilities").mockReturnValue({
    ...base,
    platform: "macos",
    hasHardwareKeyboard: true,
  });
};

const noop = () => {};

const mkSession = (id: string, extra?: Partial<ReturnType<typeof makeSession>>) =>
  makeSession({ id, title: id, provider: "codex", model: "gpt-5", cwd: "/repo", ...extra });

describe("P0-1/P0-4/P1-1: Portal 浮层、容器标记与顶栏最大化按钮", () => {
  beforeEach(() => {
    usePrefs.setState({ panelMaximized: false, panelExpanded: true });
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "HubA"),
      mode: "chat",
      sessions: [],
      panels: {},
      activeId: null,
      toasts: [],
    });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("4 处工作区固定浮层均通过 Portal 挂载到 document.body 并支持返回键收起", async () => {
    const onCloseMenu = vi.fn();
    const { container: menuHost } = render(
      <div>
        <FileContextMenu
          menu={{
            entry: { name: "a.ts", path: "src/a.ts", is_dir: false, size: 10 },
            x: 100,
            y: 120,
          }}
          onClose={onCloseMenu}
          onCopyPath={noop}
          onInsertRef={noop}
        />
      </div>,
    );
    const menuEl = screen.getByRole("menu", { name: "文件操作菜单" });
    expect(menuEl.parentElement).toBe(document.body);
    expect(menuHost.contains(menuEl)).toBe(false);
    expect(dispatchBack()).toBe(true);
    expect(onCloseMenu).toHaveBeenCalledTimes(1);

    const { container: previewHost } = render(
      <aside data-workspace-panel="true">
        <FilePreviewPane
          sessionId="s1"
          file={mkFile("readme.md", "# Title")}
          onBack={noop}
          onRefresh={noop}
        />
      </aside>,
    );
    const panelEl = previewHost.querySelector('[data-workspace-panel="true"]') as HTMLElement;
    const beforeRoot = panelEl.firstElementChild;
    fireEvent.click(screen.getByTitle("全屏阅读"));
    const fsOverlay = document.querySelector('[data-fullscreen-overlay="true"]') as HTMLElement;
    expect(fsOverlay).toBe(beforeRoot);
    expect(previewHost.contains(fsOverlay)).toBe(true);
    expect(panelEl.getAttribute("data-fullscreen-child")).toBe("true");
    fireEvent.click(screen.getByTitle("退出全屏"));
    expect(panelEl.hasAttribute("data-fullscreen-child")).toBe(false);

    useMesh.setState({ sessions: [mkSession("s1")] });
    vi.spyOn(workspace, "listWorktrees").mockResolvedValue([]);
    const onCloseWt = vi.fn();
    const { container: wtHost } = render(
      <div>
        <WorktreeDialog sessionId="s1" currentBranch="main" onClose={onCloseWt} />
      </div>,
    );
    const wtDlg = await screen.findByRole("dialog", { name: "隔离 Worktree 管理" });
    expect(wtHost.contains(wtDlg)).toBe(false);
    expect(document.body.contains(wtDlg)).toBe(true);
    expect(dispatchBack()).toBe(true);
    expect(onCloseWt).toHaveBeenCalledTimes(1);

    const { container: stageHost } = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={{ current: null }}
        agentPointerSinkRef={{ current: null }}
        frameSinkRef={{ current: null }}
        scopeKey="k1"
      />,
    );
    const imeInput = document.body.querySelector('input[aria-hidden="true"][tabindex="-1"]');
    expect(imeInput?.parentElement).toBe(document.body);
    expect(stageHost.contains(imeInput)).toBe(false);
  });

  it("Workspace 不重复声明 data-workspace-panel，嵌套预览全屏命中外层 aside 且顶栏按平台显示快捷键", async () => {
    const s1 = mkSession("s1");
    mockMacCaps();
    vi.spyOn(workspace, "getWebBrowserStatus").mockResolvedValue({
      port: 0,
      headed: false,
      targets: [],
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "readme.md", path: "readme.md", is_dir: false, size: 12 }],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(mkFile("readme.md", "# Title"));
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "files", tabs: [] } },
    });

    const { container } = render(
      <aside data-workspace-panel="true">
        <Workspace narrow={false} />
      </aside>,
    );
    const panels = container.querySelectorAll('[data-workspace-panel="true"]');
    expect(panels).toHaveLength(1);
    const outerAside = panels[0] as HTMLElement;

    const maxBtn = screen.getByTitle("最大化工作区（⌘⌥E）");
    expect(maxBtn.title).not.toContain("Mod");
    fireEvent.click(maxBtn);
    expect(usePrefs.getState().panelMaximized).toBe(true);
    expect(screen.getByTitle("还原工作区（⌘⌥E）")).toBeTruthy();

    fireEvent.click(await screen.findByText("readme.md"));
    fireEvent.click(await screen.findByTitle("全屏阅读"));
    expect(outerAside.getAttribute("data-fullscreen-child")).toBe("true");
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeTruthy();

    // 切离文件标签时立即清除全屏 dialog/overlay 与面板属性，不残留隐藏阻断层。
    act(() => {
      useMesh.setState((s) => ({
        panels: {
          ...s.panels,
          s1: { open: true, tab: "git", tabs: [] },
        },
      }));
    });
    expect(outerAside.hasAttribute("data-fullscreen-child")).toBe(false);
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
    expect(document.querySelector('[role="dialog"]')).toBeNull();

    // 切回文件标签重新进入全屏并点击「插入路径到输入框」，应同步退出全屏并推送插入请求。
    act(() => {
      useMesh.setState((s) => ({
        panels: {
          ...s.panels,
          s1: { open: true, tab: "files", tabs: [] },
        },
      }));
    });
    fireEvent.click(await screen.findByTitle("全屏阅读"));
    expect(outerAside.getAttribute("data-fullscreen-child")).toBe("true");
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByText("插入路径到输入框"));
    expect(outerAside.hasAttribute("data-fullscreen-child")).toBe(false);
    expect(useMesh.getState().composerInsert?.text).toContain("readme.md");
  });
});

const emptyWorktree = {
  path: "/repo/.wt/a",
  branch: "wt/a",
  head_sha: "abc",
  is_main: false,
  is_managed: true,
  dirty: false,
  active_sessions: 1,
};

describe("P1-3: WorktreeDialog 实时响应会话状态", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("会话从 running 转为 idle 后无需重开弹窗即解除切换锁定", async () => {
    const running = mkSession("s-live", { status: "running" });
    useMesh.setState({ sessions: [running] });
    vi.spyOn(workspace, "listWorktrees").mockResolvedValue([]);
    const createSpy = vi.spyOn(workspace, "createWorktree").mockResolvedValue(emptyWorktree);

    render(<WorktreeDialog sessionId="s-live" currentBranch="main" onClose={noop} />);
    const dlg = await screen.findByRole("dialog", { name: "隔离 Worktree 管理" });
    const checkbox = within(dlg).getByRole("checkbox") as HTMLInputElement;
    expect(checkbox.disabled).toBe(true);

    act(() => useMesh.setState({ sessions: [{ ...running, status: "idle" }] }));
    expect(checkbox.disabled).toBe(false);
    expect(checkbox.checked).toBe(true);
    fireEvent.click(within(dlg).getByRole("button", { name: "创建隔离 Worktree" }));
    await waitFor(() => expect(createSpy).toHaveBeenCalledWith("s-live", null, "main", true));
  });
});

describe("P1-4: HtmlDoubleBuffer 句柄与超时保护 & ImageZoomView 缩放基准", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
  });

  it("HtmlDoubleBuffer 连续热重载不泄漏句柄、超时未 onLoad 保留旧帧、失败不卡死", () => {
    vi.useFakeTimers();
    let seq = 0;
    const released: string[] = [];
    vi.spyOn(connection, "canNativeHtmlPreview").mockReturnValue(false);
    vi.spyOn(previewAssets, "createBlobHtmlPreview").mockImplementation(() => {
      const url = `blob:r1c-${++seq}`;
      return { url, native: false, release: () => released.push(url) };
    });

    const view = render(mkHtml("<p>v1</p>"));
    const frame1 = view.container.querySelector(
      'iframe[data-buffer-role="active"]',
    ) as HTMLIFrameElement;
    const frameWin = { postMessage: vi.fn() } as unknown as Window;
    Object.defineProperty(frame1, "contentWindow", { value: frameWin, configurable: true });
    act(() => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: frameWin,
          data: { type: "mesh-preview-external-link", href: "https://example.com" },
        }),
      );
    });
    expect(view.getByText(/外部链接/)).toBeTruthy();

    view.rerender(mkHtml("<p>v2</p>"));
    expect(view.queryByText(/外部链接/)).toBeNull();
    view.rerender(mkHtml("<p>v3</p>"));
    expect(released).toContain("blob:r1c-2");

    act(() => {
      vi.advanceTimersByTime(5100);
    });
    expect(released).toContain("blob:r1c-3");
    expect(released).not.toContain("blob:r1c-1");
    expect(
      view.container.querySelector('iframe[data-buffer-role="active"]')?.getAttribute("src"),
    ).toBe("blob:r1c-1");

    cleanup();
    vi.spyOn(previewAssets, "createBlobHtmlPreview").mockReturnValue(null);
    const failed = render(mkHtml("<p>fail</p>", "err.html"));
    expect(failed.getByRole("alert").textContent).toContain("创建失败");
  });

  it("ImageZoomView 在 fit 模式下双指捏合不跳变 actual，切 src 复位手势", () => {
    const view = render(<ImageZoomView src="data:image/png;base64,A=" alt="a" meta="png" />);
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    fireEvent.pointerDown(stage, { pointerId: 1, clientX: 0, clientY: 0, pointerType: "touch" });
    fireEvent.pointerDown(stage, { pointerId: 2, clientX: 100, clientY: 0, pointerType: "touch" });
    fireEvent.pointerMove(stage, { pointerId: 2, clientX: 150, clientY: 0, pointerType: "touch" });

    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("150");

    view.rerender(<ImageZoomView src="data:image/png;base64,B=" alt="b" meta="png" />);
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
    fireEvent.pointerMove(stage, { pointerId: 2, clientX: 220, clientY: 0, pointerType: "touch" });
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
  });
});

describe("P1-5: markdownHighlight 跨节点匹配与块边界隔离", () => {
  afterEach(() => {
    clearMarkdownSearchHighlight();
    cleanup();
  });

  it("markdownHighlight 跨行内标签匹配、trim 查询且不跨段落粘连", () => {
    const root = document.createElement("div");
    root.innerHTML = "<p>Hello <strong>world</strong> <code>123</code></p><p>foo</p><p>bar</p>";
    const cross = collectMarkdownTextMatches(root, "  hello world 123  ");
    expect(cross.length).toBe(1);
    expect(cross[0]?.nodes.length).toBe(4);
    expect(collectMarkdownTextMatches(root, "foobar").length).toBe(0);
    expect(applyMarkdownSearchHighlight(root, "world 123", 0, { scroll: false }).total).toBe(1);
  });
});

describe("P1-6 & P2-1: Files/Git/Web/Review 状态联动、队列与输入法防护", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("FilesTab 切换 session.cwd 自动重载新目录树", async () => {
    useMesh.setState({ hubId: "hub-cwd", connection: testConnectedState("hub-cwd", "Hub") });
    let call = 0;
    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async () => {
      const name = ++call === 1 ? "old.ts" : "new-wt.ts";
      return { path: "", entries: [{ name, path: name, is_dir: false, size: 10 }] };
    });
    const base = mkSession("s-wt", { cwd: "/repo/main" });
    const view = render(<FilesTab session={base} />);
    expect(await view.findByText("old.ts")).toBeTruthy();

    view.rerender(<FilesTab session={{ ...base, cwd: "/repo/.wt/feature" }} />);
    expect(await view.findByText("new-wt.ts")).toBeTruthy();
    expect(listSpy).toHaveBeenCalledTimes(2);
  });

  it("GitTab 分支模式无重复开关、刷新重拉 branchDiff、返回键退出、截断单文件透传 ignoreWs", async () => {
    useMesh.setState({
      hubId: "hub-git",
      connection: testConnectedState("hub-git", "Hub"),
      sessions: [],
    });
    const session = mkSession("s-git");
    const base = {
      branch: "feat",
      repo_root: "/repo",
      dirty_dirs: [],
      dirty_files: [],
      branches: [],
    };
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      ...base,
      commits: [
        {
          sha: "aaaa1111bbbb2222",
          short_sha: "aaaa1111",
          parents: [],
          message: "feat: demo",
          author: "dev",
          timestamp: Date.now() / 1000,
          refs: [],
        },
      ],
    });
    const branchDiffSpy = vi.spyOn(workspace, "loadGitBranchDiff").mockResolvedValue({
      current_branch: "feat",
      base_ref: "main",
      files: [],
      diff: "",
      truncated: false,
    });
    const commitSpy = vi.spyOn(workspace, "loadGitCommit").mockResolvedValue({
      sha: "aaaa1111bbbb2222",
      author: "dev",
      timestamp: Date.now() / 1000,
      message: "feat: demo",
      files: [{ path: "src/a.ts", status: "M", additions: 1, deletions: 0 }],
      diff: "diff --git a/src/a.ts b/src/a.ts\n",
      truncated: true,
    });

    const view = render(<GitTab session={session} active />);
    await view.findByText("feat: demo");

    fireEvent.click(view.getByRole("button", { name: "分支总改动" }));
    await waitFor(() => expect(branchDiffSpy).toHaveBeenCalledTimes(1));
    expect(view.getAllByRole("button", { name: "忽略空白" }).length).toBe(1);

    fireEvent.click(view.getByTitle("刷新"));
    await waitFor(() => expect(branchDiffSpy).toHaveBeenCalledTimes(2));

    expect(dispatchBack()).toBe(true);
    await view.findByText("feat: demo");

    fireEvent.click(view.getByRole("button", { name: "忽略空白" }));
    fireEvent.click(view.getByText("feat: demo"));
    const fileItems = await view.findAllByText("src/a.ts");
    fireEvent.click(fileItems[0]!);
    await waitFor(() => {
      expect(commitSpy).toHaveBeenCalledWith("s-git", "aaaa1111bbbb2222", "src/a.ts", true);
    });
  });

  it("WebTab 切标签清旧浮层；WebOverlayDialogs 单浮层队列且不挂 role=dialog", async () => {
    vi.stubGlobal(
      "Image",
      class {
        complete = true;
        naturalWidth = 10;
        decode = () => Promise.resolve();
      },
    );
    vi.spyOn(viewport, "paintStageCanvas").mockImplementation((_c, _i, z) => z);
    vi.spyOn(viewport, "clearStageCanvas").mockImplementation(() => undefined);

    let attachedTabId = "";
    const bridge = createMockBridge();
    const rawInvoke = bridge.invoke.bind(bridge);
    vi.spyOn(bridge, "invoke").mockImplementation(async (hubId, cmd) => {
      if (cmd.type === "web_cdp_attach") attachedTabId = cmd.tab_id;
      return rawInvoke(hubId, cmd);
    });
    const stop = connection.startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
      const session = useMesh.getState().sessions[0]!;
      const t1 = mkTarget("p1", "页 1", "https://a.test");
      const t2 = mkTarget("p2", "页 2", "https://b.test");
      syncWebTabs(session.id, 9222, [t1, t2], t1.id);
      const [tab1, tab2] = useMesh.getState().panels[session.id]!.tabs;
      const view = render(<WebTab session={session} tab={tab1!} />);
      await waitFor(() => expect(attachedTabId).not.toBe(""));
      act(() => {
        emitWorkspaceEvent({
          seq: 0,
          ts: Date.now(),
          session_id: session.id,
          event: {
            type: "web_dialog_opening",
            tab_id: attachedTabId,
            dialog_type: "alert",
            message: "旧标签提示",
            url: t1.url,
          },
        });
      });
      expect(await view.findByText("旧标签提示")).toBeTruthy();

      view.rerender(<WebTab session={session} tab={tab2!} />);
      await waitFor(() => expect(view.queryByText("旧标签提示")).toBeNull());
    } finally {
      stop();
    }

    const onRespond = vi.fn();
    const qView = render(
      <WebOverlayDialogs
        dialog={{
          tabId: "t1",
          dialogType: "prompt",
          message: "输入",
          defaultPrompt: "abc",
          url: "https://a.test",
        }}
        selectMenu={{
          tabId: "t1",
          selectorId: "s1",
          multiple: false,
          options: [{ label: "选项A", value: "a", index: 0, selected: false, disabled: false }],
        }}
        fileChooser={null}
        onRespondDialog={onRespond}
        onSubmitSelect={noop}
        onCloseSelect={noop}
        onSubmitFiles={noop}
        onCancelFiles={noop}
      />,
    );
    expect(qView.queryByRole("dialog")).toBeNull();
    expect(qView.queryByRole("listbox")).toBeNull();
    fireEvent.keyDown(qView.getByLabelText("弹窗输入内容"), { key: "Enter", keyCode: 229 });
    expect(onRespond).not.toHaveBeenCalled();
  });

  it("ReviewQuoteBar 按 hubId 分桶、防护输入法回车且窄屏隐藏桌面快捷键提示", () => {
    clearReviewAnnotationsForHub("hub-1");
    clearReviewAnnotationsForHub("hub-2");
    useMesh.setState({ hubId: "hub-1" });
    const origMM = window.matchMedia;
    window.matchMedia = vi.fn().mockReturnValue({
      matches: true,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }) as unknown as typeof window.matchMedia;

    try {
      const view = render(
        <>
          <ReviewSelectionBar
            sessionId="s1"
            selection={{ path: "a.ts", startLine: 1, endLine: 2 }}
            onClear={() => {}}
          />
          <ReviewBatchDock sessionId="s1" />
        </>,
      );
      expect(view.queryByText(/Shift\+点击/)).toBeNull();
      fireEvent.click(view.getByRole("button", { name: "添加批注" }));
      const input = view.getByPlaceholderText("输入行内审查批注…");
      fireEvent.change(input, { target: { value: "需要优化" } });
      fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
      expect(listReviewAnnotations("s1", "hub-1").length).toBe(0);
      fireEvent.keyDown(input, { key: "Enter" });
      expect(listReviewAnnotations("s1", "hub-1").length).toBe(1);
      expect(listReviewAnnotations("s1", "hub-2").length).toBe(0);
    } finally {
      window.matchMedia = origMM;
      clearReviewAnnotationsForHub("hub-1");
    }
  });
});
