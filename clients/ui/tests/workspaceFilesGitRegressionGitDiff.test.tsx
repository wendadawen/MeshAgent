// 工作区 Git 提交图谱、单文件 Diff 竞态与 FileDiffView 回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { GitCommitDetail, GitStatusFile } from "../src/state/types";
import * as uiState from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { GitCommitFilesPanel } from "../src/views/workspace/GitCommitDetail";
import { GitTab } from "../src/views/workspace/GitTab";
import { repoPathToWorkspacePath } from "../src/views/workspace/fileReviewHelpers";
import { resolveGitTargetPath, sanitizeBidiDisplay } from "../src/views/workspace/filesTreeHelpers";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

const diffLine = (expected: string) => (_: string, el: Element | null) =>
  Boolean(el?.matches("[data-diff-kind] > span:last-child")) && el?.textContent === expected;

function makeGraph(overrides?: Partial<workspace.GitGraphResult>): workspace.GitGraphResult {
  return {
    branch: "main",
    repo_prefix: "",
    branches: [{ name: "main", current: true, remote: false, ahead: 0, behind: 0 }],
    commits: [
      {
        sha: "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
        short_sha: "aaaa1111",
        parents: ["bbbb2222cccc3333dddd4444eeee5555ffff6666"],
        refs: ["main"],
        author: "Alice",
        timestamp: 1_700_000_000,
        message: "feat: first",
      },
      {
        sha: "bbbb2222cccc3333dddd4444eeee5555ffff6666",
        short_sha: "bbbb2222",
        parents: [],
        refs: [],
        author: "Bob",
        timestamp: 1_699_999_000,
        message: "chore: init",
      },
    ],
    dirty_files: [],
    ...overrides,
  };
}

function makeDetail(sha: string, files: GitCommitDetail["files"]): GitCommitDetail {
  return {
    sha,
    author: "Alice",
    timestamp: 1_700_000_000,
    message: "feat: first",
    files,
    diff: "",
    truncated: false,
  };
}

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("GitTab 与提交详情竞态、安全显示与分支切换回归", () => {
  it("变更文件名里的 BiDi 与零宽字符转义显示", () => {
    const bidiName = "dir/invoice\u202egpj.exe";
    const zwName = "src/index\u200b.ts";
    expect(sanitizeBidiDisplay(bidiName)).toBe("dir/invoice[U+202E]gpj.exe");
    expect(sanitizeBidiDisplay(zwName)).toBe("src/index[U+200B].ts");

    const detail = makeDetail("aaaa1111", [
      { path: bidiName, status: "M", additions: 1, deletions: 0 },
      { path: zwName, status: "M", additions: 1, deletions: 0 },
    ]);
    render(
      <GitCommitFilesPanel
        sessionId="s1"
        detail={detail}
        now={1_700_000_100}
        onSelectFile={() => {}}
      />,
    );
    expect(screen.getByText("invoice[U+202E]gpj.exe").tagName.toLowerCase()).toBe("bdi");
    expect(screen.getByTitle("dir/invoice[U+202E]gpj.exe")).toBeTruthy();
    expect(screen.getByText("index[U+200B].ts").tagName.toLowerCase()).toBe("bdi");
  });

  it("resolveGitTargetPath 拆分重命名路径后再传给 openWorkspaceFile", () => {
    expect(resolveGitTargetPath("old/a.ts => new/b.ts")).toBe("new/b.ts");
    expect(resolveGitTargetPath("src/{old.ts => new.ts}")).toBe("src/new.ts");
    expect(resolveGitTargetPath("src/{ => sub}/file.ts")).toBe("src/sub/file.ts");
    expect(resolveGitTargetPath("src/{sub => }/file.ts")).toBe("src/file.ts");

    const openSpy = vi.spyOn(uiState, "openWorkspaceFile").mockImplementation(() => {});
    const detail = makeDetail("aaaa1111", [
      { path: "src/{old.ts => new.ts}", status: "R", additions: 2, deletions: 1 },
    ]);
    render(
      <GitCommitFilesPanel
        sessionId="s1"
        detail={detail}
        now={1_700_000_100}
        onSelectFile={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "在文件面板打开" }));
    expect(openSpy).toHaveBeenCalledWith("s1", "src/new.ts");
  });

  it("展开提交详情时渲染贯通 SVG 续接泳道线", async () => {
    const graph = makeGraph();
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitCommit").mockResolvedValue(
      makeDetail(graph.commits[0]!.sha, [
        { path: "src/a.ts", status: "M", additions: 1, deletions: 0 },
      ]),
    );

    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    fireEvent.click(await screen.findByRole("button", { name: /feat: first/ }));
    await screen.findByText("修改了 1 个文件");
    expect(container.querySelector('line[y1="0"][y2="100%"]')).toBeTruthy();
  });

  it("慢速 openDirtyDiff 在 fetchSingleFileDiff 之后返回不得劫持提交单文件 Diff", async () => {
    const dirtyFile: GitStatusFile = { path: "dirty.ts", status: "M", staged: false };
    const graph = makeGraph({ dirty_files: [dirtyFile] });
    const slowDirty = deferred<Awaited<ReturnType<typeof workspace.loadGitDiff>>>();

    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitDiff").mockReturnValue(slowDirty.promise);
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, filePath) => {
      if (!filePath) {
        return makeDetail(sha, [{ path: "src/a.ts", status: "M", additions: 1, deletions: 0 }]);
      }
      return { ...makeDetail(sha, []), diff: "@@ -1 +1 @@\n+commit line" };
    });

    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    fireEvent.click(await screen.findByRole("tab", { name: /改动\s*1/ }));
    fireEvent.click(await screen.findByTitle("dirty.ts"));

    fireEvent.click(await screen.findByTitle("返回"));
    fireEvent.click(screen.getByRole("tab", { name: "提交" }));
    fireEvent.click(screen.getByRole("button", { name: /feat: first/ }));
    fireEvent.click(await screen.findByTitle("src/a.ts"));
    await waitFor(() => expect(container.textContent).toContain("+commit line"));

    await act(async () => {
      slowDirty.resolve({
        diff: "@@ -1 +1 @@\n+stale dirty",
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: false,
      });
      await Promise.resolve();
    });
    expect(container.textContent).toContain("+commit line");
    expect(container.textContent).not.toContain("+stale dirty");
  });

  it("单文件 Diff 加载中遇断线给出错误与重试；RPC 失败仅内联展示不重复弹 Toast", async () => {
    const graph = makeGraph();
    const pendingDiff = deferred<GitCommitDetail>();
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, filePath) => {
      if (!filePath) {
        return makeDetail(sha, [{ path: "src/a.ts", status: "M", additions: 1, deletions: 0 }]);
      }
      return pendingDiff.promise;
    });

    render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    fireEvent.click(await screen.findByRole("button", { name: /feat: first/ }));
    fireEvent.click(await screen.findByTitle("src/a.ts"));
    await screen.findByRole("status", { name: "正在读取文件" });

    act(() => useMesh.setState({ connection: { state: "disconnected", reason: null } }));
    expect(await screen.findByText(/连接已断开/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "重试" })).toBeTruthy();

    vi.spyOn(workspace, "loadGitCommit").mockRejectedValueOnce({
      code: "io_error",
      detail: "permission denied",
    });
    const toastsBefore = useMesh.getState().toasts.length;
    act(() => useMesh.setState({ connection: testConnectedState("hub-1", "Hub 1") }));
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText(/permission denied/)).toBeTruthy();
    expect(useMesh.getState().toasts.length).toBe(toastsBefore);
  });

  it("切换分支清空旧提交、返回空分支列表重置 selectedBranch；loadMore 被搜索打断失败时不误回滚 limit", async () => {
    const loadSpy = vi
      .spyOn(workspace, "loadGitGraph")
      .mockResolvedValueOnce(
        makeGraph({
          branches: [
            { name: "main", current: true, remote: false, ahead: 0, behind: 0 },
            { name: "feat", current: false, remote: false, ahead: 0, behind: 0 },
          ],
        }),
      )
      .mockRejectedValueOnce({ code: "unknown", detail: "boom" });

    const first = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    await screen.findByText("feat: first");

    fireEvent.click(screen.getByRole("button", { name: "main" }));
    fireEvent.click(await screen.findByRole("option", { name: "feat" }));
    await waitFor(() => expect(screen.queryByText("feat: first")).toBeNull());
    expect(loadSpy).toHaveBeenCalledWith("s1", 80, "feat", null);

    loadSpy.mockResolvedValueOnce(makeGraph({ branches: [] }));
    loadSpy.mockResolvedValueOnce(makeGraph({ branches: [] }));
    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新" }));
    await waitFor(() => expect(loadSpy).toHaveBeenLastCalledWith("s1", 80, "HEAD", null));
    first.unmount();

    const commits80 = Array.from({ length: 80 }, (_, i) => ({
      sha: `c${String(i).padStart(39, "0")}`,
      short_sha: `c${String(i).padStart(7, "0")}`,
      parents: i === 79 ? [] : [`c${String(i + 1).padStart(39, "0")}`],
      refs: [],
      author: "Alice",
      timestamp: 1_700_000_000 - i,
      message: `commit ${i}`,
    }));
    const pendingMore = deferred<workspace.GitGraphResult>();
    loadSpy.mockReset();
    loadSpy
      .mockResolvedValueOnce(makeGraph({ commits: commits80 }))
      .mockReturnValueOnce(pendingMore.promise)
      .mockRejectedValueOnce({ code: "unknown", detail: "search failed" });

    const { container: scrollView } = render(
      <GitTab session={testSession({ id: "s1", cwd: "/repo" })} />,
    );
    await screen.findByText("commit 0");
    // 滚动到提交列表底部附近自动触发加载下一页，无需手动点击
    const listScroller = scrollView.querySelector('[class*="paneList"]') as HTMLElement;
    Object.defineProperty(listScroller, "scrollHeight", { value: 2400, configurable: true });
    Object.defineProperty(listScroller, "clientHeight", { value: 500, configurable: true });
    Object.defineProperty(listScroller, "scrollTop", { value: 1800, configurable: true });
    fireEvent.scroll(listScroller);
    await waitFor(() => expect(loadSpy).toHaveBeenCalledWith("s1", 140, "HEAD", null));

    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "搜索提交" }));
    fireEvent.change(screen.getByPlaceholderText("搜索提交或 SHA"), {
      target: { value: "needle" },
    });
    await waitFor(() => expect(loadSpy).toHaveBeenCalledWith("s1", 140, "HEAD", "needle"));

    loadSpy.mockResolvedValueOnce(makeGraph({ commits: commits80 }));
    fireEvent.click(screen.getByTitle("Git 操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新" }));
    await waitFor(() => expect(loadSpy).toHaveBeenLastCalledWith("s1", 140, "HEAD", "needle"));
  });
});

describe("FileDiffView 与 repoPathToWorkspacePath 回归", () => {
  it("repoPathToWorkspacePath 保留首尾空格；切换 gitHeadSha 清空旧 Diff 且不发陈旧 scope 请求", async () => {
    expect(repoPathToWorkspacePath(" leading.ts", "")).toBe(" leading.ts");
    expect(repoPathToWorkspacePath("sub/ trailing.ts ", "sub")).toBe(" trailing.ts ");

    const pendingSecond = deferred<Awaited<ReturnType<typeof workspace.loadGitDiff>>>();
    const diffSpy = vi
      .spyOn(workspace, "loadGitDiff")
      .mockResolvedValueOnce({
        diff: ["--- a/src/a.ts", "+++ b/src/a.ts", "@@ -1,1 +1,2 @@", " a", "+b"].join("\n"),
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: true,
      })
      .mockResolvedValueOnce({
        diff: ["--- a/src/a.ts", "+++ b/src/a.ts", "@@ -1,1 +1,2 @@", " a", "+staged"].join("\n"),
        truncated: false,
        source: "staged",
        has_unstaged: true,
        has_staged: true,
      })
      .mockReturnValueOnce(pendingSecond.promise);

    const { rerender } = render(
      <FileDiffView sessionId="s1" path="src/a.ts" gitHeadSha="sha1" refreshTick={0} />,
    );
    await screen.findByText(diffLine("+b"));

    fireEvent.click(screen.getByRole("button", { name: "已暂存" }));
    await screen.findByText(diffLine("+staged"));

    rerender(<FileDiffView sessionId="s1" path="src/a.ts" gitHeadSha="sha2" refreshTick={0} />);
    await screen.findByRole("status", { name: "正在读取文件" });
    expect(screen.queryByText(diffLine("+staged"))).toBeNull();
    expect(diffSpy).toHaveBeenLastCalledWith("s1", "src/a.ts", {
      scope: "auto",
      pathInRepo: false,
      baseSha: undefined,
      headSha: "sha2",
    });

    await act(async () => {
      pendingSecond.resolve({
        diff: ["--- a/src/a.ts", "+++ b/src/a.ts", "@@ -1,1 +1,2 @@", " a", "+sha2"].join("\n"),
        truncated: false,
        source: "turn_commit",
        has_unstaged: false,
        has_staged: false,
      });
      await Promise.resolve();
    });
    expect(await screen.findByText(diffLine("+sha2"))).toBeTruthy();
  });
});
