import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { DiffLines } from "../src/components/DiffLines";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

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

  // 折叠单个文件后其代码行应隐藏
  const toggleA = screen.getByRole("button", { name: "src/a.ts" });
  fireEvent.click(toggleA);
  expect(screen.queryByText(diffLine("+const c = 4;"))).toBeNull();
  expect(screen.getByText(diffLine("+export const y = 2;"))).toBeTruthy();

  // 一键全部展开后恢复
  fireEvent.click(screen.getByRole("button", { name: "src/b.ts" }));
  fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
  expect(screen.getByText(diffLine("+const c = 4;"))).toBeTruthy();

  // 打开原文件回调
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

it("GitTab 单行顶栏支持未提交跳文件面板，且不展示分支总改动、忽略空白、Worktree 入口与同仓库横幅", async () => {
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

  // 切到「改动」页查看未提交文件并一键跳到 FilesTab
  const dirtyTab = await screen.findByRole("tab", { name: /改动\s*1/ });
  fireEvent.click(dirtyTab);
  fireEvent.click(await screen.findByTitle("在文件面板打开"));
  expect(useMesh.getState().fileOpenRequest?.path).toBe("src/index.ts");
  expect(useMesh.getState().panels.s1?.tab).toBe("files");

  expect(screen.queryByRole("button", { name: "分支总改动" })).toBeNull();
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

  // 目录快捷引用
  fireEvent.click(screen.getByRole("button", { name: "引用目录 src" }));
  expect(useMesh.getState().composerInsert?.text).toBe("@src");

  // 右键文件打开菜单 -> 查看 Diff
  fireEvent.contextMenu(screen.getByText("app.ts"));
  const menu = await screen.findByRole("menu", { name: "文件操作菜单" });
  expect(within(menu).getByText("复制相对路径")).toBeTruthy();
  expect(within(menu).getByText("引用文件到输入框")).toBeTruthy();
  expect(within(menu).getByText("查看 Diff")).toBeTruthy();
  fireEvent.keyDown(window, { key: "Escape" });

  // 仅看 Git 改动走后端 dirty_dirs 直接展开 src
  fireEvent.click(screen.getByTitle("目录操作"));
  fireEvent.click(screen.getByRole("menuitem", { name: "仅看 Git 改动" }));
  expect(await screen.findByText("deep.ts")).toBeTruthy();
  expect(dirBtn).toBeTruthy();
});
