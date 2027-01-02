import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { GitCommitDetail, GitStatusFile } from "../src/protocol";
import {
  makeCodeReaderScopeKey,
  openCodeTab,
  pruneCodeReaderHubs,
  useCodeReader,
} from "../src/state/codeReader";
import { useDesktopBrowser } from "../src/state/desktopBrowser";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { AppShell } from "../src/views/AppShell";
import { GitTab } from "../src/views/workspace/GitTab";
import { QuickFileOpen } from "../src/views/workspace/QuickFileOpen";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

const diffLine = (expected: string) => (_: string, el: Element | null) =>
  Boolean(el?.matches("[data-diff-kind] > span:last-child")) && el?.textContent === expected;

function makeDetail(sha: string, files: GitCommitDetail["files"], diff = ""): GitCommitDetail {
  return {
    sha,
    author: "Tester",
    timestamp: Date.now() - 60_000,
    message: "feat: demo commit",
    files,
    diff,
    truncated: false,
  };
}

beforeEach(() => {
  vi.useRealTimers();
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  usePrefs.setState({ diffLayout: "split" });
  useDesktopBrowser.setState({ overlayCount: 0 });
  pruneCodeReaderHubs("__none__");
});

afterEach(() => {
  vi.useRealTimers();
  cleanup();
  vi.restoreAllMocks();
});

describe("GitTab 三切页与连续翻阅", () => {
  it("有未提交改动时先看改动，刷新停在原页；没有改动时先看提交", async () => {
    const branches = [
      { name: "main", current: true, remote: false, ahead: 0, behind: 0 },
      { name: "feat/x", current: false, remote: false, ahead: 0, behind: 0 },
    ];
    const dirty: GitStatusFile[] = [{ path: "src/auto.ts", status: "M", staged: false }];
    const graphSpy = vi.spyOn(workspace, "loadGitGraph").mockImplementation(async (sid) => ({
      branch: "main",
      dirty_files: sid === "s1" ? dirty : [],
      branches,
      commits: [],
    }));
    const selected = () => screen.getByRole("tab", { selected: true }).textContent;

    const view = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    expect(await screen.findByTitle("src/auto.ts")).toBeTruthy();
    expect(selected()).toBe("改动1");
    expect(graphSpy).toHaveBeenCalledWith("s1", 80, "HEAD", null);
    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新" }));
    await waitFor(() => expect(graphSpy).toHaveBeenCalledTimes(2));
    expect(screen.getByTitle("src/auto.ts")).toBeTruthy();

    // 分支名在「提交」页列表顶部，切换分支后仍在提交页
    fireEvent.click(screen.getByRole("tab", { name: /^提交/ }));
    fireEvent.click(screen.getByTitle("main"));
    expect(await screen.findByRole("option", { name: "全部分支" })).toBeTruthy();
    fireEvent.click(await screen.findByRole("option", { name: /feat\/x/ }));
    await waitFor(() => expect(graphSpy).toHaveBeenLastCalledWith("s1", 80, "feat/x", null));
    expect(selected()).toBe("提交");
    view.unmount();

    render(<GitTab session={testSession({ id: "s2", cwd: "/repo-2" })} />);
    await screen.findByText("暂无提交记录");
    expect(selected()).toBe("提交");
  });

  it("宽屏切页时右侧换成同一文件在新页的差异，新页没有这个文件就清空", async () => {
    const width = vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1000);
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "dev",
      dirty_files: [
        { path: "both.ts", status: "M", staged: false },
        { path: "only-dirty.ts", status: "M", staged: false },
      ],
      branches: [
        { name: "dev", current: true, remote: false, ahead: 0, behind: 0 },
        { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
      ],
      commits: [],
    });
    vi.spyOn(workspace, "loadGitDiff").mockImplementation(async (_sid, path) => ({
      diff: `@@ -1 +1 @@\n+未提交 ${path}`,
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    }));
    vi.spyOn(workspace, "loadGitCompare").mockImplementation(async (_sid, opts) => ({
      current_branch: "dev",
      base_ref: "main",
      commit_count: 1,
      behind_count: 0,
      files: [{ path: "both.ts", status: "M", additions: 1, deletions: 0 }],
      diff: opts?.path ? `@@ -1 +1 @@\n+分支 ${opts.path}` : "",
      truncated: false,
    }));
    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    fireEvent.click(await screen.findByTitle("both.ts"));
    await waitFor(() => expect(container.textContent).toContain("+未提交 both.ts"));
    fireEvent.click(await screen.findByRole("tab", { name: /^对比/ }));
    await waitFor(() => expect(container.textContent).toContain("+分支 both.ts"));
    fireEvent.click(screen.getByRole("tab", { name: /^改动/ }));
    fireEvent.click(await screen.findByTitle("only-dirty.ts"));
    await waitFor(() => expect(container.textContent).toContain("+未提交 only-dirty.ts"));
    fireEvent.click(screen.getByRole("tab", { name: /^对比/ }));
    await waitFor(() => expect(container.querySelector("[data-git-empty]")).not.toBeNull());
    width.mockRestore();
  });

  it("未提交改动单文件 Diff 顶栏支持上一个/下一个连续翻阅与新 Diff 引擎换行开关", async () => {
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    const dirtyFiles: GitStatusFile[] = [
      { path: "src/one.ts", status: "M", staged: false },
      { path: "src/two.ts", status: "M", staged: true },
      { path: "src/three.ts", status: "A", staged: false },
    ];
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: dirtyFiles,
      branches: [],
      commits: [],
    });
    vi.spyOn(workspace, "loadGitDiff").mockImplementation(async (_sid, filePath, opts) => ({
      diff: `--- a/${filePath}\n+++ b/${filePath}\n@@ -1 +1 @@\n+line from ${filePath} (${opts?.scope})`,
      truncated: false,
      source: opts?.scope === "staged" ? "staged" : "unstaged",
      has_unstaged: true,
      has_staged: false,
    }));

    render(<GitTab session={s1} />);
    fireEvent.click(await screen.findByRole("tab", { name: /改动\s*3/ }));
    fireEvent.click(await screen.findByTitle("src/one.ts"));
    await screen.findByText(diffLine("+line from src/one.ts (unstaged)"));

    const stepper = screen.getByRole("group", { name: "切换变更文件" });
    const prevBtn = within(stepper).getByRole("button", {
      name: "上一个变更文件",
    }) as HTMLButtonElement;
    const nextBtn = within(stepper).getByRole("button", {
      name: "下一个变更文件",
    }) as HTMLButtonElement;
    expect(within(stepper).getByText("1 / 3")).toBeTruthy();
    expect(prevBtn.disabled).toBe(true);
    expect(nextBtn.disabled).toBe(false);

    // 顶栏极简：不外露打开文件/引用/批注，且不提供自动换行开关
    expect(screen.queryByRole("button", { name: "自动换行" })).toBeNull();
    expect(screen.queryByRole("button", { name: "打开文件" })).toBeNull();
    expect(screen.queryByRole("button", { name: "引用" })).toBeNull();
    expect(screen.queryByRole("button", { name: "直接引用" })).toBeNull();
    expect(screen.queryByRole("button", { name: "添加批注" })).toBeNull();
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.queryByRole("menuitem", { name: /自动换行/ })).toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });

    // 下一个 -> 第 2 个（暂存文件）
    fireEvent.click(nextBtn);
    await screen.findByText(diffLine("+line from src/two.ts (staged)"));
    expect(within(stepper).getByText("2 / 3")).toBeTruthy();
    expect(prevBtn.disabled).toBe(false);
    expect(nextBtn.disabled).toBe(false);

    // 下一个 -> 第 3 个（末尾禁用）
    fireEvent.click(nextBtn);
    await screen.findByText(diffLine("+line from src/three.ts (unstaged)"));
    expect(within(stepper).getByText("3 / 3")).toBeTruthy();
    expect(nextBtn.disabled).toBe(true);

    // 上一个 -> 回到第 2 个
    fireEvent.click(prevBtn);
    await screen.findByText(diffLine("+line from src/two.ts (staged)"));
    expect(within(stepper).getByText("2 / 3")).toBeTruthy();
  });

  it("提交单文件 Diff 顶栏支持上一个/下一个连续翻阅", async () => {
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    const sha = "1111222233334444555566667777888899990000";
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      branches: [],
      commits: [
        {
          sha,
          short_sha: sha.slice(0, 8),
          author: "Alice",
          timestamp: Date.now() - 10_000,
          message: "feat: two files",
          parents: [],
          refs: [],
        },
      ],
    });
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, targetSha, filePath) => {
      if (!filePath) {
        return makeDetail(targetSha, [
          { path: "src/first.ts", status: "M", additions: 1, deletions: 0 },
          { path: "src/second.ts", status: "M", additions: 2, deletions: 1 },
        ]);
      }
      return makeDetail(
        targetSha,
        [],
        `--- a/${filePath}\n+++ b/${filePath}\n@@ -1 +1 @@\n+commit change ${filePath}`,
      );
    });

    render(<GitTab session={s1} />);
    fireEvent.click(await screen.findByRole("button", { name: /feat: two files/ }));
    fireEvent.click(await screen.findByTitle("src/first.ts"));
    await screen.findByText(diffLine("+commit change src/first.ts"));

    const stepper = screen.getByRole("group", { name: "切换变更文件" });
    const prevBtn = within(stepper).getByRole("button", {
      name: "上一个变更文件",
    }) as HTMLButtonElement;
    const nextBtn = within(stepper).getByRole("button", {
      name: "下一个变更文件",
    }) as HTMLButtonElement;
    expect(within(stepper).getByText("1 / 2")).toBeTruthy();
    expect(prevBtn.disabled).toBe(true);
    expect(nextBtn.disabled).toBe(false);

    fireEvent.click(nextBtn);
    await screen.findByText(diffLine("+commit change src/second.ts"));
    expect(within(stepper).getByText("2 / 2")).toBeTruthy();
    expect(prevBtn.disabled).toBe(false);
    expect(nextBtn.disabled).toBe(true);
  });

  it("宽屏（≥760px）自动切为左提交图谱 + 右实时对照 Diff 双栏工作台，支持左侧直接切文件与收起/展开侧栏", async () => {
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(() => ({
        width: 1020,
        height: 640,
        top: 0,
        left: 0,
        right: 1020,
        bottom: 640,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }));
    try {
      const s1 = testSession({ id: "s1", cwd: "/repo" });
      vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
        branch: "main",
        dirty_files: [
          { path: "src/a.ts", status: "M", staged: false },
          { path: "src/b.ts", status: "M", staged: false },
        ],
        branches: [{ name: "main", current: true, remote: false, ahead: 0, behind: 0 }],
        commits: [],
      });
      vi.spyOn(workspace, "loadGitDiff").mockImplementation(async (_sid, filePath) => ({
        diff: `--- a/${filePath}\n+++ b/${filePath}\n@@ -1 +1 @@\n-const oldVal = 1;\n+const newVal = "${filePath}";`,
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: false,
      }));

      const view = render(<GitTab session={s1} />);
      expect(view.container.querySelector('[data-split-git="true"]')).not.toBeNull();
      expect(view.container.querySelector("[data-git-empty]")).not.toBeNull();
      expect(screen.queryByText("选择文件查看 Diff")).toBeNull();

      // 切到「改动」页点击未提交文件后右侧实时打开左右对照 Diff，左侧列表仍保持可见
      fireEvent.click(await screen.findByRole("tab", { name: /改动\s*2/ }));
      fireEvent.click(await screen.findByTitle("src/a.ts"));
      await waitFor(() =>
        expect(view.container.querySelectorAll('[class*="splitScrollPane"]')).toHaveLength(2),
      );
      expect(screen.getByTitle("src/b.ts")).toBeTruthy();
      expect(screen.queryByTitle("返回")).toBeNull();

      // 拖拽左侧提交图谱与右侧 Diff 之间的分隔线可实时调整并持久化宽度
      const sep = screen.getByRole("separator", { name: "调整提交列表宽度" });
      usePrefs.getState().set({ gitSidebarWidth: 300 });
      fireEvent.pointerDown(sep, { clientX: 300, pointerId: 2 });
      fireEvent.pointerMove(document, { clientX: 390, pointerId: 2 });
      fireEvent.pointerUp(document, { clientX: 390, pointerId: 2 });
      expect(usePrefs.getState().gitSidebarWidth).toBe(390);

      // 直接点击左侧第二个文件原地切换 Diff，且可收起/展开左侧提交列表
      fireEvent.click(screen.getByTitle("src/b.ts"));
      await waitFor(() =>
        expect(view.container.textContent).toContain('const newVal = "src/b.ts";'),
      );
      const toggleBtn = screen.getByTitle("收起提交列表");
      fireEvent.click(toggleBtn);
      expect(screen.getByTitle("展开提交列表")).toBeTruthy();
    } finally {
      rectSpy.mockRestore();
    }
  });
});

describe("QuickFileOpen 与 AppShell Mod+P 集成", () => {
  it("空词展示最近打开标签与去重根目录文件，回车打开并关闭", async () => {
    const scopeKey = makeCodeReaderScopeKey("hub-1", "s1");
    openCodeTab(scopeKey, { path: "src/old.ts", title: "old.ts", lastOpenedAt: 100 });
    openCodeTab(scopeKey, { path: "README.md", title: "README.md", lastOpenedAt: 200 });
    expect(useCodeReader.getState().scopes[scopeKey]?.tabs.length).toBe(2);

    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [
        { name: "src", path: "src", is_dir: true, size: 0 },
        { name: "README.md", path: "README.md", is_dir: false, size: 100 },
        { name: "Cargo.toml", path: "Cargo.toml", is_dir: false, size: 50 },
      ],
    });
    const onClose = vi.fn();

    render(<QuickFileOpen open sessionId="s1" hubId="hub-1" onClose={onClose} />);
    expect(await screen.findByText("最近打开")).toBeTruthy();
    expect(await screen.findByText("工作区根目录")).toBeTruthy();

    const options = screen.getAllByRole("option");
    expect(options.map((el) => el.getAttribute("data-file-path"))).toEqual([
      "README.md",
      "src/old.ts",
      "Cargo.toml",
    ]);

    const input = screen.getByRole("combobox", { name: "搜索文件" });
    fireEvent.keyDown(input, { key: "End" });
    fireEvent.keyDown(input, { key: "Enter" });

    expect(useMesh.getState().fileOpenRequest?.path).toBe("Cargo.toml");
    expect(useMesh.getState().fileOpenRequest?.line).toBeUndefined();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("搜索词防抖 140ms 调用 searchWorkspaceFiles，按文件名/路径/内容优先级排序并携带行号打开", async () => {
    vi.useFakeTimers();
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    const searchSpy = vi.spyOn(workspace, "searchWorkspaceFiles").mockResolvedValue({
      matches: [
        { path: "src/notes.md", line: 42, preview: "alpha match line" },
        { path: "src/alpha/helper.ts", line: null, preview: null },
        { path: "src/alpha.ts", line: null, preview: null },
      ],
      truncated: false,
    });
    const onClose = vi.fn();

    render(<QuickFileOpen open sessionId="s1" hubId="hub-1" onClose={onClose} />);
    const input = screen.getByRole("combobox", { name: "搜索文件" });
    fireEvent.change(input, { target: { value: "alpha" } });

    expect(searchSpy).not.toHaveBeenCalled();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(140);
    });
    expect(searchSpy).toHaveBeenCalledWith("s1", "alpha");

    const options = screen.getAllByRole("option");
    expect(options.map((el) => el.getAttribute("data-file-path"))).toEqual([
      "src/alpha.ts",
      "src/alpha/helper.ts",
      "src/notes.md",
    ]);
    expect(screen.getByText("L42")).toBeTruthy();
    expect(screen.getByText("alpha match line")).toBeTruthy();

    // IME 组合态下 Enter 不触发打开
    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.compositionEnd(input);

    // 移动至内容命中行并回车打开指定行号
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(useMesh.getState().fileOpenRequest?.path).toBe("src/notes.md");
    expect(useMesh.getState().fileOpenRequest?.line).toBe(42);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("AppShell 支持 Mod+P 切换快开文件、管理原生浏览器遮罩并与 Mod+K 互斥", async () => {
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    useMesh.setState({ sessions: [s1], activeId: "s1", mode: "chat" });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });

    render(<AppShell />);
    expect(useDesktopBrowser.getState().overlayCount).toBe(0);

    // Ctrl+P 打开快开文件
    fireEvent.keyDown(window, { key: "p", ctrlKey: true });
    expect(await screen.findByRole("dialog", { name: "快速打开文件" })).toBeTruthy();
    expect(useDesktopBrowser.getState().overlayCount).toBeGreaterThan(0);

    // 按 Ctrl+K 互斥切到会话快切（关闭快开文件）
    fireEvent.keyDown(window, { key: "k", ctrlKey: true });
    expect(screen.queryByRole("dialog", { name: "快速打开文件" })).toBeNull();
    expect(await screen.findByRole("dialog", { name: "快速切换会话" })).toBeTruthy();

    // 再按 Ctrl+P 切回快开文件并关闭会话快切
    fireEvent.keyDown(window, { key: "p", ctrlKey: true });
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();
    expect(await screen.findByRole("dialog", { name: "快速打开文件" })).toBeTruthy();

    // 再次按 Ctrl+P 关闭并释放原生浏览器遮罩
    fireEvent.keyDown(window, { key: "p", ctrlKey: true });
    expect(screen.queryByRole("dialog", { name: "快速打开文件" })).toBeNull();
    expect(useDesktopBrowser.getState().overlayCount).toBe(0);
  });

  it("无工作区会话时 Mod+P 不打开快开文件，且切会话立即清空上一会话 rootEntries", async () => {
    const sNoCwd = testSession({ id: "s-nocwd", cwd: null });
    useMesh.setState({ sessions: [sNoCwd], activeId: "s-nocwd", mode: "chat" });

    const shell = render(<AppShell />);
    fireEvent.keyDown(window, { key: "p", ctrlKey: true });
    expect(screen.queryByRole("dialog", { name: "快速打开文件" })).toBeNull();
    shell.unmount();

    let resolveB!: (v: {
      path: string;
      entries: Array<{ name: string; path: string; is_dir: boolean; size: number }>;
    }) => void;
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation((sid) =>
      sid === "s1"
        ? Promise.resolve({
            path: "",
            entries: [{ name: "a-only.ts", path: "a-only.ts", is_dir: false, size: 10 }],
          })
        : new Promise((resolve) => {
            resolveB = resolve;
          }),
    );
    const view = render(<QuickFileOpen open sessionId="s1" hubId="hub-1" onClose={vi.fn()} />);
    expect(await screen.findByText("a-only.ts")).toBeTruthy();

    view.rerender(<QuickFileOpen open sessionId="s2" hubId="hub-1" onClose={vi.fn()} />);
    expect(screen.queryByText("a-only.ts")).toBeNull();
    await act(async () => {
      resolveB({
        path: "",
        entries: [{ name: "b-only.ts", path: "b-only.ts", is_dir: false, size: 10 }],
      });
    });
    expect(await screen.findByText("b-only.ts")).toBeTruthy();
  });
});
