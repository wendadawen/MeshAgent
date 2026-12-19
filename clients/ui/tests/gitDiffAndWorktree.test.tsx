import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { DiffLines } from "../src/components/DiffLines";
import { clearReviewAnnotations } from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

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
  clearReviewAnnotations("s1");
  clearReviewAnnotations("s2");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it("DiffLines 渲染双栏行号、增删统计、按文件折叠与打开原文件回调", () => {
  const onOpenFile = vi.fn();
  render(<DiffLines diff={MULTI_FILE_DIFF} onOpenFile={onOpenFile} />);

  expect(screen.getByText("共 2 个文件")).toBeTruthy();
  expect(screen.getByText("src/a.ts")).toBeTruthy();
  expect(screen.getByText("src/b.ts")).toBeTruthy();
  expect(screen.getByText("+2")).toBeTruthy();
  expect(screen.getByText("-1")).toBeTruthy();
  expect(screen.getByText("+1")).toBeTruthy();

  // 折叠单个文件后其代码行应隐藏
  const toggleA = screen.getByRole("button", { name: "src/a.ts" });
  fireEvent.click(toggleA);
  expect(screen.queryByText("+const c = 4;")).toBeNull();
  expect(screen.getByText("+export const y = 2;")).toBeTruthy();

  // 一键全部展开后恢复
  fireEvent.click(screen.getByRole("button", { name: "src/b.ts" }));
  fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
  expect(screen.getByText("+const c = 4;")).toBeTruthy();

  // 打开原文件回调
  const openBtns = screen.getAllByRole("button", { name: "打开文件" });
  fireEvent.click(openBtns[0]!);
  expect(onOpenFile).toHaveBeenCalledWith("src/a.ts");
});

it("FileDiffView 支持 -w 切换、Shift+点击区间选行与多条批注批量回流输入框", async () => {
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
  });

  render(<FileDiffView sessionId="s1" path="src/a.ts" preferStaged={false} refreshTick={0} />);
  await screen.findByText("+const b = 2;");

  // 切换忽略空白 (-w)
  fireEvent.click(screen.getByRole("button", { name: "忽略空白" }));
  await waitFor(() => {
    expect(diffSpy).toHaveBeenCalledWith("s1", "src/a.ts", false, true);
  });

  // 单行选择并 Shift+点击扩展至区间 L2-L3
  fireEvent.click(await screen.findByRole("button", { name: "选择第 2 行" }));
  fireEvent.click(screen.getByRole("button", { name: "选择第 3 行" }), { shiftKey: true });
  expect(screen.getByText("src/a.ts:L2-L3")).toBeTruthy();

  // 暂存第一条批注
  fireEvent.click(screen.getByRole("button", { name: "添加批注" }));
  const input1 = screen.getByPlaceholderText(/输入行内审查批注/);
  fireEvent.change(input1, { target: { value: "请合并这两行" } });
  fireEvent.click(screen.getByRole("button", { name: "暂存批注" }));

  // 暂存第二条批注
  fireEvent.click(screen.getByRole("button", { name: "选择第 4 行" }));
  fireEvent.click(screen.getByRole("button", { name: "添加批注" }));
  const input2 = screen.getByPlaceholderText(/输入行内审查批注/);
  fireEvent.change(input2, { target: { value: "建议改为默认导出" } });
  fireEvent.click(screen.getByRole("button", { name: "暂存批注" }));

  // 浮条显示 2 条批注，一键汇总回流输入框
  expect(screen.getByText("已收集 2 条批注")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "一键汇总回流输入框" }));

  const inserted = useMesh.getState().composerInsert;
  expect(inserted?.sessionId).toBe("s1");
  expect(inserted?.text).toContain("@src/a.ts:L2-L3：请合并这两行");
  expect(inserted?.text).toContain("@src/a.ts:L4：建议改为默认导出");
  expect(screen.queryByText(/已收集/)).toBeNull();
});

it("GitTab 支持分支总改动、同仓库并发提示、跳文件面板与 Worktree 管理", async () => {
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
    repo_root: "/repo/app",
    dirty_dirs: ["src"],
    dirty_files: [{ path: "src/index.ts", status: "M", staged: false }],
    branches: [],
    commits: [],
  });
  const branchDiffSpy = vi.spyOn(workspace, "loadGitBranchDiff").mockResolvedValue({
    current_branch: "feat/demo",
    base_ref: "main",
    files: [{ path: "src/index.ts", status: "M", additions: 1, deletions: 0 }],
    diff: MULTI_FILE_DIFF,
    truncated: false,
  });
  vi.spyOn(workspace, "listWorktrees").mockResolvedValue([
    {
      path: "/repo/app",
      branch: "main",
      head_sha: "abc123",
      is_main: true,
      is_managed: false,
      dirty: true,
      active_sessions: 1,
    },
    {
      path: "/repo/app/.meshagent-worktrees/wt-dirty",
      branch: "wt/dirty",
      head_sha: "def456",
      is_main: false,
      is_managed: true,
      dirty: true,
      active_sessions: 0,
    },
  ]);
  const createWtSpy = vi.spyOn(workspace, "createWorktree").mockResolvedValue({
    path: "/repo/app/.meshagent-worktrees/wt-new",
    branch: "wt/new",
    head_sha: "123456",
    is_main: false,
    is_managed: true,
    dirty: false,
    active_sessions: 1,
  });

  render(<GitTab session={s1} />);

  // 同仓库并发提示条及其紧凑入口
  expect(await screen.findByText(/另有 1 个会话正在同一仓库工作/)).toBeTruthy();
  expect(screen.getByRole("button", { name: "建 Worktree" })).toBeTruthy();

  // 未提交列表一键跳到 FilesTab
  fireEvent.click(screen.getByRole("button", { name: "1 项未提交" }));
  fireEvent.click(screen.getByTitle("在文件面板打开"));
  expect(useMesh.getState().fileOpenRequest?.path).toBe("src/index.ts");
  expect(useMesh.getState().panels.s1?.tab).toBe("files");

  // 切换分支总改动
  fireEvent.click(screen.getByRole("button", { name: "分支总改动" }));
  await waitFor(() => {
    expect(branchDiffSpy).toHaveBeenCalledWith("s1", null, undefined, false);
  });
  expect(await screen.findByText("main...feat/demo")).toBeTruthy();

  // 打开 Worktree 弹窗：脏托管 Worktree 清理按钮禁用，新建可调用 createWorktree
  fireEvent.click(screen.getByRole("button", { name: "Worktree" }));
  const wtDialog = await screen.findByRole("dialog", { name: "隔离 Worktree 管理" });
  const dirtyCleanBtn = within(wtDialog).getByRole("button", { name: "清理" }) as HTMLButtonElement;
  expect(dirtyCleanBtn.disabled).toBe(true);

  fireEvent.change(within(wtDialog).getByPlaceholderText(/新分支名/), {
    target: { value: "wt/new" },
  });
  fireEvent.click(within(wtDialog).getByRole("button", { name: "创建隔离 Worktree" }));
  await waitFor(() => {
    expect(createWtSpy).toHaveBeenCalledWith("s1", "wt/new", "feat/demo", true);
  });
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
    repo_root: "/repo/app",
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
  fireEvent.click(screen.getByTitle("仅看 Git 改动"));
  expect(await screen.findByText("deep.ts")).toBeTruthy();
  expect(dirBtn).toBeTruthy();
});
