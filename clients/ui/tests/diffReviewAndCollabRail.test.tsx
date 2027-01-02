// 文件变更/Diff 审阅、Git 压缩目录树、返回原位置导航与宽屏右侧协作栏回归单测。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import type { Part } from "../src/state/types";
import { openWorkspaceCommit, openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { ChatView } from "../src/views/chat/ChatView";
import { TurnChangesBar, collectTurnFileChanges } from "../src/views/chat/TurnChangesBar";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { repoPathToWorkspacePath } from "../src/views/workspace/fileReviewHelpers";
import { buildGitFileTree } from "../src/views/workspace/gitFileTree";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession } from "./fixtures/domain";

const diffLine = (expected: string) => (_: string, el: Element | null) =>
  Boolean(el?.matches("[data-diff-kind] > span:last-child")) && el?.textContent === expected;

const EMPTY_TIMELINE = {
  entries: [],
  open: null,
  firstSeq: null,
  lastSeq: 0,
  loaded: true,
  hasMore: false,
  loadingMore: false,
  loadEarlierFailed: false,
  lastUser: null,
  userPending: false,
  context: null,
  contextHistory: [],
  contextPeak: 0,
  contextCompactions: 0,
  turnCount: 0,
  totalUsage: {
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
  },
  hasUsage: false,
  statsSeq: 0,
  statsAuthoritative: false,
};

function mockWideViewport() {
  const origMatch = window.matchMedia;
  vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
    matches: query.includes("1440px"),
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(),
  }));
  return () => {
    window.matchMedia = origMatch;
  };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("方案 A 文件变更与 Diff 审阅全链路回归", () => {
  beforeEach(() => {
    resetMeshState();
    const s1 = testSession({ id: "s1", cwd: "/repo/sub" });
    useMesh.setState({
      hubId: "hub-1",
      sessions: [s1],
      activeId: "s1",
      connection: testConnectedState("hub-1", "Hub 1"),
    });
  });

  it("同文件在一轮内编辑多次时合并为单文件头且不产生重复块", () => {
    const parts: Part[] = [
      {
        kind: "tool",
        id: "e1",
        name: "edit_file",
        input: "src/app.ts",
        output:
          "--- a/src/app.ts\n+++ b/src/app.ts\n@@ -1,2 +1,2 @@\n-const a = 1;\n+const a = 2;\n const b = 3;",
        ok: true,
        startedAt: 1,
        durationMs: 10,
      },
      {
        kind: "tool",
        id: "e2",
        name: "edit_file",
        input: "src/app.ts",
        output:
          "--- a/src/app.ts\n+++ b/src/app.ts\n@@ -10,2 +10,2 @@\n-const c = 4;\n+const c = 5;\n const d = 6;",
        ok: true,
        startedAt: 2,
        durationMs: 10,
      },
    ];
    const summary = collectTurnFileChanges(parts, "/repo/sub");
    expect(summary.files).toHaveLength(1);
    const diff = summary.files[0]?.diff ?? "";
    expect(diff.match(/^--- a\/src\/app\.ts$/gm)?.length).toBe(1);
    expect(diff).toContain("@@ -1,2 +1,2 @@");
    expect(diff).toContain("@@ -10,2 +10,2 @@");
  });

  it("FileDiffView 展示已提交回合 Diff 并一键跳转 Git 页打开该提交，且双侧改动支持全部/工作区/已暂存切换", async () => {
    const diffSpy = vi.spyOn(workspace, "loadGitDiff").mockResolvedValueOnce({
      diff: "--- a/src/app.ts\n+++ b/src/app.ts\n@@ -1 +1 @@\n-old\n+new\n",
      truncated: false,
      source: "turn_commit",
      has_unstaged: false,
      has_staged: false,
      commit: {
        sha: "abcdef1234567890",
        short_sha: "abcdef1",
        message: "fix: 提交后照样看 diff",
        base_short_sha: "1111111",
        commit_count: 2,
      },
    });

    const view = render(
      <FileDiffView
        sessionId="s1"
        path="src/app.ts"
        turnReview
        gitBaseSha="111111100000"
        gitHeadSha="abcdef1234567890"
        refreshTick={0}
      />,
    );

    await screen.findByText(diffLine("+new"));
    expect(diffSpy).toHaveBeenCalledWith(
      "s1",
      "src/app.ts",
      expect.objectContaining({
        scope: "turn",
        baseSha: "111111100000",
        headSha: "abcdef1234567890",
      }),
    );
    expect(screen.getByText("本轮提交 (2 笔)")).toBeTruthy();
    expect(screen.getByText("1111111..abcdef1")).toBeTruthy();
    expect(screen.getByText("fix: 提交后照样看 diff")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "查看提交" }));
    expect(useMesh.getState().panels["s1"]?.tab).toBe("git");
    expect(useMesh.getState().gitCommitRequest?.sha).toBe("abcdef1234567890");
    view.unmount();

    // 同时有未暂存与已暂存改动时出现三档切换器
    diffSpy
      .mockResolvedValueOnce({
        diff: "--- a/src/app.ts\n+++ b/src/app.ts\n@@ -1 +1 @@\n-v1\n+v3\n",
        truncated: false,
        source: "head",
        has_unstaged: true,
        has_staged: true,
      })
      .mockResolvedValueOnce({
        diff: "--- a/src/app.ts\n+++ b/src/app.ts\n@@ -1 +1 @@\n-v2\n+v3\n",
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: true,
      });

    render(<FileDiffView sessionId="s1" path="src/app.ts" refreshTick={0} />);
    await screen.findByText(diffLine("+v3"));
    expect(screen.getByText("全部未提交")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "工作区" }));
    await waitFor(() =>
      expect(diffSpy).toHaveBeenLastCalledWith("s1", "src/app.ts", {
        scope: "unstaged",
        pathInRepo: false,
        baseSha: undefined,
        headSha: undefined,
      }),
    );
  });

  it("FileDiffView 回退至静态本轮修改差异时直接展示本轮修改提示", async () => {
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "",
      truncated: false,
      source: "empty",
      has_unstaged: false,
      has_staged: false,
    });
    render(
      <FileDiffView
        sessionId="s1"
        turnReview
        path="plain/note.txt"
        fallbackDiff={"--- a/plain/note.txt\n+++ b/plain/note.txt\n@@ -1 +1 @@\n-a\n+b\n"}
        refreshTick={0}
      />,
    );
    await screen.findByText("本轮修改差异");
    expect(workspace.loadGitDiff).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "忽略空白" })).toBeNull();
  });

  it("FilesTab 对未展开目录文件使用后端实时 git_status 保留 Diff 按钮，且已删除文件可直入 Diff 审阅", async () => {
    const session = useMesh.getState().sessions[0]!;
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, p) => {
      if (p === "deep/deleted.ts") {
        throw { code: "path_not_found", detail: "源文件已移动或删除" };
      }
      return {
        ...testFile(p, "export const x = 2;\n"),
        git_status: "M",
        git_staged: false,
        git_path: `sub/${p}`,
      };
    });
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "--- a/sub/deep/deleted.ts\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone();\n",
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });

    render(<FilesTab session={session} active />);

    // 1) 打开未展开深层目录文件（源码模式），后端下发的 git_status 使「更多操作」菜单保留「查看 Diff」
    openWorkspaceFile(session.id, "deep/mod.ts");
    await screen.findByTitle("deep/mod.ts");
    expect(screen.queryByRole("button", { name: "Diff" })).toBeNull();
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.getByRole("menuitem", { name: "查看 Diff" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    // 2) 打开已删除文件（Diff 模式），不弹窗报错，直接显示「已删除」与删除 Diff，且无「源码」菜单项
    openWorkspaceFile(session.id, "deep/deleted.ts", undefined, undefined, { initialDiff: true });
    await screen.findByText(diffLine("-gone();"));
    expect(screen.getByText("已删除")).toBeTruthy();
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.queryByRole("menuitem", { name: "源码" })).toBeNull();
  });

  it("TurnChangesBar 发起多文件连续审阅，FilesTab 顶部支持 1/2 与 上一个/下一个 流畅翻阅", async () => {
    const session = useMesh.getState().sessions[0]!;
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, p) =>
      testFile(p, `// ${p}\n`),
    );
    vi.spyOn(workspace, "loadGitDiff").mockImplementation(async (_sid, p) => ({
      diff: `--- a/${p}\n+++ b/${p}\n@@ -1 +1 @@\n-old-${p}\n+new-${p}\n`,
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    }));

    const parts: Part[] = [
      {
        kind: "tool",
        id: "t1",
        name: "edit_file",
        input: "a.ts",
        output: "Made 1 replacement in a.ts (+1/-1)",
        ok: true,
        startedAt: 1,
        durationMs: 10,
      },
      {
        kind: "tool",
        id: "t2",
        name: "edit_file",
        input: "b.ts",
        output: "Made 1 replacement in b.ts (+1/-1)",
        ok: true,
        startedAt: 2,
        durationMs: 10,
      },
    ];

    render(
      <>
        <TurnChangesBar
          sessionId={session.id}
          parts={parts}
          gitBaseSha="aaaa1111"
          gitHeadSha="bbbb2222"
        />
        <FilesTab session={session} active />
      </>,
    );

    fireEvent.click(screen.getByText(/修改了 2 个文件/));
    fireEvent.click(screen.getByText("a.ts"));

    await screen.findByText(diffLine("+new-a.ts"));
    expect(screen.getByText("1 / 2")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "下一个变更文件" }));
    await screen.findByText(diffLine("+new-b.ts"));
    expect(screen.getByText("2 / 2")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "上一个变更文件" }));
    await screen.findByText(diffLine("+new-a.ts"));
    expect(screen.getByText("1 / 2")).toBeTruthy();
  });

  it("GitTab 响应 gitCommitRequest 直达对应提交，且 repoPathToWorkspacePath 精确换算子目录与兄弟目录路径", async () => {
    expect(repoPathToWorkspacePath("sub/src/a.rs", "sub")).toBe("src/a.rs");
    expect(repoPathToWorkspacePath("docs/b.md", "sub")).toBe("../docs/b.md");
    expect(repoPathToWorkspacePath("a/b/c.rs", "a/b")).toBe("c.rs");

    const session = useMesh.getState().sessions[0]!;
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      repo_prefix: "sub",
      dirty_files: [],
      dirty_dirs: [],
      branches: [],
      commits: [],
    });
    const commitSpy = vi.spyOn(workspace, "loadGitCommit").mockResolvedValue({
      sha: "abcdef1234567890",
      author: "dev",
      timestamp: Date.now(),
      message: "feat: 目标提交",
      files: [{ path: "sub/src/a.rs", status: "M", additions: 2, deletions: 1 }],
      diff: "diff --git a/sub/src/a.rs b/sub/src/a.rs\n--- a/sub/src/a.rs\n+++ b/sub/src/a.rs\n@@ -1 +1 @@\n-x\n+y\n",
      truncated: false,
    });

    render(<GitTab session={session} active />);
    openWorkspaceCommit(session.id, "abcdef1234567890", "sub/src/a.rs");

    await screen.findByText("feat: 目标提交");
    expect(commitSpy).toHaveBeenCalledWith(session.id, "abcdef1234567890");
    // 在子目录会话下点击「在文件面板打开」应剥离 repo_prefix "sub/"
    fireEvent.click(screen.getByTitle("在文件面板打开"));
    expect(useMesh.getState().fileOpenRequest?.path).toBe("src/a.rs");
  });
});

describe("Git 压缩目录树、返回原位置与宽屏协作栏", () => {
  beforeEach(() => {
    usePrefs.getState().set({ collabRailCollapsed: false });
    resetMeshState({
      hubId: "hub-1",
      connection: testConnectedState("hub-1", "Hub 1"),
    });
  });

  it("buildGitFileTree 按目录分层、单链目录压缩、目录在前文件在后并归类重命名", () => {
    const paths = [
      "Cargo.toml",
      "clients/ui/src/components/SearchableSelect.module.css",
      "clients/ui/src/views/workspace/GitTab.tsx",
      "clients/ui/src/views/workspace/GitTab.module.css",
      "clients/ui/tests/gitHistory.test.tsx",
      "clients/ui/tests/{old.ts => renamed.ts}",
    ];
    const tree = buildGitFileTree(
      paths,
      (p) => p,
      (p) => p,
    );
    expect(
      tree.map((n) => (n.kind === "dir" ? `dir:${n.label}(${n.fileCount})` : `file:${n.name}`)),
    ).toEqual(["dir:clients/ui(5)", "file:Cargo.toml"]);
    const uiDir = tree[0]!;
    expect(uiDir.kind).toBe("dir");
    if (uiDir.kind === "dir") {
      expect(
        uiDir.children.map((n) => (n.kind === "dir" ? `${n.label}(${n.fileCount})` : n.name)),
      ).toEqual(["src(3)", "tests(2)"]);
      const srcDir = uiDir.children[0]!;
      if (srcDir.kind === "dir") {
        expect(
          srcDir.children.map((n) => (n.kind === "dir" ? `${n.label}(${n.fileCount})` : n.name)),
        ).toEqual(["components(1)", "views/workspace(2)"]);
      }
      const testsDir = uiDir.children[1]!;
      if (testsDir.kind === "dir") {
        expect(testsDir.children.map((n) => (n.kind === "file" ? n.name : ""))).toEqual([
          "gitHistory.test.tsx",
          "old.ts → renamed.ts",
        ]);
      }
    }
  });

  it("从对话或 Git 跳入文件预览后，点击返回精准回到原位置而不强跳文件树", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 12 }],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(testFile("a.ts", "const x = 1;"));

    const session = testSession({ id: "s-ret", cwd: "/repo" });
    useMesh.setState({
      sessions: [session],
      activeId: session.id,
      panels: { [session.id]: { open: true, tab: "git" } },
    });

    render(<FilesTab session={session} active />);
    // 1) 从 Git 标签跳进文件预览 -> 返回应直接切回 Git 标签
    act(() => openWorkspaceFile(session.id, "a.ts"));
    await waitFor(() => expect(document.querySelector("[data-code-line]")).not.toBeNull());
    fireEvent.click(screen.getByTitle("返回 Git"));
    expect(useMesh.getState().panels[session.id]?.tab).toBe("git");

    // 2) 从对话（工作区关闭态）跳进文件预览 -> 返回应直接收起工作区回到对话
    useMesh.setState({
      panels: { [session.id]: { open: false, tab: "git" } },
    });
    act(() => openWorkspaceFile(session.id, "a.ts"));
    await waitFor(() => expect(document.querySelector("[data-code-line]")).not.toBeNull());
    fireEvent.click(screen.getByTitle("返回对话"));
    expect(useMesh.getState().panels[session.id]?.open).toBe(false);
    expect(useMesh.getState().panels[session.id]?.tab).toBe("git");
  });

  it("宽屏（≥1440px）且工作区关闭时右侧自动展开协作栏并隐藏底部重复协作条，可收起与重开", async () => {
    const restoreMatchMedia = mockWideViewport();
    try {
      const session = testSession({ id: "s-wide", title: "宽屏协作", cwd: "/repo" });
      useMesh.setState({
        sessions: [session],
        activeId: session.id,
        timelines: { [session.id]: EMPTY_TIMELINE },
        collabs: {
          [session.id]: [
            {
              child_id: "c1",
              title: "子代理一",
              provider: "agy",
              model: "gemini",
              status: "running",
              archived: false,
              active_bg_tasks: 0,
              turns: [],
            },
          ],
        },
      });

      const { container } = render(
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />,
      );
      expect(container.querySelector("[data-collab-rail]")).not.toBeNull();
      // 右侧常驻栏激活时，消息流底部不再重复渲染内联协作卡片
      expect(screen.queryByRole("region", { name: "协作会话" })).toBeNull();

      // 收起后顶栏出现「展开右侧协作栏」入口，且内联协作恢复
      fireEvent.click(screen.getByRole("button", { name: "收起协作栏" }));
      await waitFor(() => expect(container.querySelector("[data-collab-rail]")).toBeNull());
      expect(screen.getByRole("region", { name: "协作会话" })).toBeTruthy();

      // 再次点顶栏按钮重新展开右侧栏
      fireEvent.click(screen.getByRole("button", { name: "展开右侧协作栏" }));
      await waitFor(() => expect(container.querySelector("[data-collab-rail]")).not.toBeNull());
    } finally {
      restoreMatchMedia();
    }
  });

  it("进入子代理后右侧家族协作栏常驻且高亮当前项，支持点击兄弟子代理与顶栏面包屑零折返切换", async () => {
    const restoreMatchMedia = mockWideViewport();
    try {
      const parent = testSession({ id: "p-fam", title: "总控主会话", cwd: "/repo" });
      const c1 = testSession({
        id: "c-fam-1",
        parent_id: "p-fam",
        title: "子代理一",
        cwd: "/repo",
        status: "running",
      });
      const c2 = testSession({
        id: "c-fam-2",
        parent_id: "p-fam",
        title: "子代理二",
        cwd: "/repo",
        status: "idle",
      });
      useMesh.setState({
        sessions: [parent, c1, c2],
        activeId: c1.id,
        timelines: {
          [parent.id]: EMPTY_TIMELINE,
          [c1.id]: EMPTY_TIMELINE,
          [c2.id]: EMPTY_TIMELINE,
        },
        collabs: {
          [parent.id]: [
            {
              child_id: c1.id,
              title: c1.title,
              provider: "agy",
              model: "gemini",
              status: "running",
              archived: false,
              active_bg_tasks: 0,
              turns: [],
            },
            {
              child_id: c2.id,
              title: c2.title,
              provider: "agy",
              model: "gemini",
              status: "idle",
              archived: false,
              active_bg_tasks: 1,
              turns: [],
            },
          ],
        },
      });

      const { container } = render(
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />,
      );
      const curRail = () => container.querySelector("[data-collab-rail]") as HTMLElement;
      // 标签上的数字与“完成 x/N”的总数一致
      expect(within(curRail()).getByRole("tab", { name: "协作2" })).toBeTruthy();
      expect(curRail().textContent).toContain("完成 0/2");
      expect(curRail()).not.toBeNull();
      expect(curRail().querySelector('[data-collab-parent="p-fam"]')).not.toBeNull();
      expect(
        curRail().querySelector('[data-collab-child="c-fam-1"]')?.getAttribute("data-current"),
      ).toBe("true");

      // 在右侧栏直接点击兄弟子代理二，零折返直切
      fireEvent.click(curRail().querySelector('[data-collab-child="c-fam-2"] button')!);
      await waitFor(() => expect(useMesh.getState().activeId).toBe("c-fam-2"));
      expect(
        curRail().querySelector('[data-collab-child="c-fam-2"]')?.getAttribute("data-current"),
      ).toBe("true");

      // 点击顶栏左上父会话面包屑一秒回主会话
      fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
      await waitFor(() => expect(useMesh.getState().activeId).toBe("p-fam"));
      expect(
        curRail().querySelector('[data-collab-parent="p-fam"]')?.getAttribute("data-current"),
      ).toBe("true");
    } finally {
      restoreMatchMedia();
    }
  });
});
