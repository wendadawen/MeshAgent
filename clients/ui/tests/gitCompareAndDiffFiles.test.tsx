// Git 三切页「提交 · 改动 · 对比」、DiffLines 折叠展开、FileDiffView 与 FilesTab 右键/脏目录展开综合回归测试。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { DiffLines } from "../src/components/DiffLines";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

describe("GitTab 对比改动独立切页", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-1",
      connection: testConnectedState("hub-1", "Hub 1"),
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("顶栏不展示突兀蓝块，点击「对比」切页独享目录树并支持单文件步进、切换基线与全部 Diff", async () => {
    const session = testSession({ id: "s-branch", cwd: "/repo" });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "feat/login",
      dirty_files: [],
      branches: [
        { name: "feat/login", current: true, remote: false, ahead: 2, behind: 0 },
        { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
        { name: "release/v2", current: false, remote: false, ahead: 0, behind: 0 },
      ],
      commits: [],
    });

    const compareSpy = vi
      .spyOn(workspace, "loadGitCompare")
      .mockImplementation(async (_sid, opts = {}) => {
        const base = opts.baseRef ?? "main";
        if (opts.path) {
          return {
            current_branch: "feat/login",
            base_ref: base,
            commit_count: 2,
            behind_count: 0,
            files: [],
            diff: `--- a/${opts.path}\n+++ b/${opts.path}\n@@ -1 +1,2 @@\n line\n+from ${base} -> ${opts.path}\n`,
            truncated: false,
          };
        }
        if (opts.includeDiff) {
          return {
            current_branch: "feat/login",
            base_ref: base,
            commit_count: 2,
            behind_count: 0,
            files: [],
            diff: `--- a/src/auth.ts\n+++ b/src/auth.ts\n@@ -1 +1,2 @@\n line\n+full diff vs ${base}\n`,
            truncated: false,
          };
        }
        return {
          current_branch: "feat/login",
          base_ref: base,
          commit_count: 2,
          behind_count: 0,
          files:
            base === "release/v2"
              ? [{ path: "src/release.ts", status: "A", additions: 10, deletions: 0 }]
              : [
                  { path: "src/auth.ts", status: "M", additions: 12, deletions: 3 },
                  { path: "src/new.ts", status: "?", additions: 5, deletions: 0 },
                ],
          diff: "",
          truncated: false,
        };
      });

    const { container } = render(<GitTab session={session} />);

    const compareTab = await screen.findByRole("tab", { name: "对比" });
    expect(screen.queryByRole("button", { name: "分支改动" })).toBeNull();
    expect(container.querySelector("[data-compare-box]")).toBeNull();

    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "搜索提交" }));
    fireEvent.change(screen.getByPlaceholderText("搜索提交或 SHA"), {
      target: { value: "feature" },
    });
    await waitFor(() => expect(workspace.loadGitGraph).toHaveBeenCalledTimes(2));
    expect(compareSpy).toHaveBeenCalledTimes(1);
    fireEvent.click(compareTab);
    const box = container.querySelector("[data-compare-box]") as HTMLElement;
    expect(box).not.toBeNull();
    expect(within(box).queryByPlaceholderText("筛选文件")).toBeNull();
    expect(within(box).getByText("+17")).toBeTruthy();
    expect(within(box).getAllByText("-3").length).toBeGreaterThanOrEqual(1);
    fireEvent.click(await screen.findByTitle("src/auth.ts"));
    await waitFor(() => expect(container.textContent).toContain("+from main -> src/auth.ts"));
    expect(screen.getByText("1 / 2")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "下一个变更文件" }));
    await waitFor(() => expect(container.textContent).toContain("+from main -> src/new.ts"));
    expect(screen.getByText("2 / 2")).toBeTruthy();

    fireEvent.click(screen.getByTitle("返回"));
    fireEvent.click(within(box).getByRole("button", { name: "main" }));
    fireEvent.click(await screen.findByRole("option", { name: "release/v2" }));
    await screen.findByTitle("src/release.ts");
    expect(compareSpy).toHaveBeenCalledWith("s-branch", {
      baseRef: "release/v2",
      includeDiff: false,
    });

    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "查看全部差异" }));
    await waitFor(() => expect(container.textContent).toContain("+full diff vs release/v2"));
  });

  it("大改动清单（≥24 文件）默认收起目录并支持一键展开/折叠全部目录", async () => {
    const session = testSession({ id: "s-large", cwd: "/repo" });
    const manyFiles = Array.from({ length: 26 }, (_, i) => ({
      path: i < 13 ? `alpha/file-${i}.ts` : `beta/file-${i}.ts`,
      status: "M",
      additions: 2,
      deletions: 1,
    }));
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "feat/big",
      dirty_files: [],
      branches: [
        { name: "feat/big", current: true, remote: false, ahead: 1, behind: 0 },
        { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
      ],
      commits: [],
    });
    vi.spyOn(workspace, "loadGitCompare").mockResolvedValue({
      current_branch: "feat/big",
      base_ref: "main",
      commit_count: 1,
      behind_count: 0,
      files: manyFiles,
      diff: "",
      truncated: false,
    });

    render(<GitTab session={session} />);
    fireEvent.click(await screen.findByRole("tab", { name: "对比" }));
    expect(screen.getByTitle("alpha")).toBeTruthy();
    expect(screen.getByTitle("beta")).toBeTruthy();
    expect(screen.queryByTitle("alpha/file-0.ts")).toBeNull();
    expect(screen.queryByPlaceholderText("筛选文件")).toBeNull();

    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "展开全部目录" }));
    expect(screen.getByTitle("alpha/file-0.ts")).toBeTruthy();
    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "折叠全部目录" }));
    expect(screen.queryByTitle("alpha/file-0.ts")).toBeNull();
  });

  it("仅有一个分支且无未提交改动时只有「提交」页", async () => {
    const session = testSession({ id: "s-single", cwd: "/repo" });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      branches: [{ name: "main", current: true, remote: false, ahead: 0, behind: 0 }],
      commits: [],
    });
    const compareSpy = vi.spyOn(workspace, "loadGitCompare");

    const { container } = render(<GitTab session={session} />);
    await screen.findByText("暂无提交记录");
    expect(screen.getAllByRole("tab").map((t) => t.textContent)).toEqual(["提交"]);
    expect(container.querySelector("[data-compare-box]")).toBeNull();
    expect(compareSpy).not.toHaveBeenCalled();
  });
});

describe("DiffLines、FileDiffView 与 FilesTab 交互", () => {
  const diffLine = (expected: string) => (_: string, el: Element | null) =>
    Boolean(el?.matches("[data-diff-kind] > span:last-child")) && el?.textContent === expected;

  const MULTI_FILE_DIFF = [
    "diff --git a/src/a.ts b/src/a.ts",
    "--- a/src/a.ts",
    "+++ b/src/a.ts",
    "@@ -1,3 +1,4 @@",
    " const a = 1;",
    "-const b = 2;",
    "+const b = 3;",
    "+const c = 4;",
    "diff --git a/src/b.ts b/src/b.ts",
    "--- a/src/b.ts",
    "+++ b/src/b.ts",
    "@@ -10,1 +10,2 @@",
    " export const x = 1;",
    "+export const y = 2;",
  ].join("\n");

  beforeEach(() => {
    resetMeshState({ connection: testConnectedState("hub", "Hub") });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("DiffLines 渲染双栏行号、增删统计、按文件折叠与打开原文件回调", () => {
    const onOpenFile = vi.fn();
    render(<DiffLines diff={MULTI_FILE_DIFF} onOpenFile={onOpenFile} />);

    expect(screen.getByText("共 2 个文件")).toBeTruthy();
    expect(screen.getByTitle("src/a.ts")).toBeTruthy();
    expect(screen.getByTitle("src/b.ts")).toBeTruthy();
    expect(screen.getByText("a.ts")).toBeTruthy();
    expect(screen.getByText("b.ts")).toBeTruthy();
    expect(screen.getByText("+2")).toBeTruthy();
    expect(screen.getByText("-1")).toBeTruthy();
    expect(screen.getByText("+1")).toBeTruthy();

    const toggleA = screen.getByRole("button", { name: "src/a.ts" });
    fireEvent.click(toggleA);
    expect(screen.queryByText(diffLine("+const c = 4;"))).toBeNull();
    expect(screen.getByText(diffLine("+export const y = 2;"))).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "src/b.ts" }));
    fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
    expect(screen.getByText(diffLine("+const c = 4;"))).toBeTruthy();

    const openBtns = screen.getAllByRole("button", { name: "打开文件" });
    fireEvent.click(openBtns[0]!);
    expect(onOpenFile).toHaveBeenCalledWith("src/a.ts");
  });

  it("FileDiffView 自动加载工作区单文件 Diff 且不再渲染选行批注横幅", async () => {
    const diffSpy = vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: [
        "--- a/src/a.ts",
        "+++ b/src/a.ts",
        "@@ -1,3 +1,4 @@",
        " const a = 1;",
        "+const b = 2;",
        "+const c = 3;",
        " export { a };",
      ].join("\n"),
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });

    render(<FileDiffView sessionId="s1" path="src/a.ts" preferStaged={false} refreshTick={0} />);
    await screen.findByText(diffLine("+const b = 2;"));
    expect(diffSpy).toHaveBeenCalledWith("s1", "src/a.ts", {
      scope: "auto",
      pathInRepo: false,
      baseSha: undefined,
      headSha: undefined,
    });
    expect(screen.queryByRole("button", { name: "选择第 2 行" })).toBeNull();
    expect(screen.queryByRole("button", { name: "添加批注" })).toBeNull();
  });

  it("GitTab 单行顶栏支持未提交跳文件面板，且不展示对比改动、忽略空白、Worktree 入口与同仓库横幅", async () => {
    const s1 = makeSession({
      id: "s1",
      title: "主会话",
      provider: "codex",
      model: "gpt-5",
      cwd: "/repo/app",
    });
    const s2 = makeSession({
      id: "s2",
      title: "并发会话",
      provider: "codex",
      model: "gpt-5",
      cwd: "/repo/app/sub",
    });
    useMesh.setState({ sessions: [s1, s2] });

    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "feat/demo",
      dirty_dirs: ["src"],
      dirty_files: [{ path: "src/index.ts", status: "M", staged: false }],
      branches: [],
      commits: [],
    });

    render(<GitTab session={s1} />);

    const dirtyTab = await screen.findByRole("tab", { name: /改动\s*1/ });
    fireEvent.click(dirtyTab);
    fireEvent.click(await screen.findByTitle("在文件面板打开"));
    expect(useMesh.getState().fileOpenRequest?.path).toBe("src/index.ts");
    expect(useMesh.getState().panels.s1?.tab).toBe("files");

    expect(screen.queryByRole("button", { name: "对比改动" })).toBeNull();
    expect(screen.queryByRole("button", { name: "忽略空白" })).toBeNull();
    expect(screen.queryByText(/正在同一仓库工作/)).toBeNull();
    expect(screen.queryByRole("button", { name: /Worktree/i })).toBeNull();
  });

  it("FilesTab 文件树支持右键菜单、目录引用与脏目录深层展开", async () => {
    const s1 = makeSession({
      id: "s1",
      title: "项目",
      provider: "codex",
      model: "gpt-5",
      cwd: "/repo/app",
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async (_sid, rel) => {
      if (!rel) {
        return {
          path: "",
          entries: [
            { name: "src", path: "src", is_dir: true, size: 0, git_status: "M" },
            { name: "app.ts", path: "app.ts", is_dir: false, size: 20, git_status: "M" },
          ],
        };
      }
      if (rel === "src") {
        return {
          path: "src",
          entries: [
            { name: "deep.ts", path: "src/deep.ts", is_dir: false, size: 10, git_status: "M" },
          ],
        };
      }
      return { path: rel, entries: [] };
    });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [{ path: "src/deep.ts", status: "M", staged: false }],
      dirty_dirs: ["src"],
      branches: [],
      commits: [],
    });

    render(<FilesTab session={s1} />);
    const dirBtn = await screen.findByText("src");

    fireEvent.contextMenu(dirBtn);
    fireEvent.click(await screen.findByRole("menuitem", { name: "引用目录到输入框" }));
    expect(useMesh.getState().composerInsert?.text).toBe("@src");

    fireEvent.contextMenu(screen.getByText("app.ts"));
    const menu = await screen.findByRole("menu", { name: "文件操作菜单" });
    expect(within(menu).getByText("复制相对路径")).toBeTruthy();
    expect(within(menu).getByText("引用文件到输入框")).toBeTruthy();
    expect(within(menu).getByText("查看 Diff")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "仅看 Git 改动" }));
    expect(await screen.findByText("deep.ts")).toBeTruthy();
    expect(dirBtn).toBeTruthy();
  });
});
