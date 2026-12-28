import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { clearReviewAnnotations } from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import type { GitCommitDetail, GitStatusFile } from "../src/state/types";
import * as uiState from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { GitCommitFilesPanel, GitDirtyFilesBox } from "../src/views/workspace/GitCommitDetail";
import { GitDirtyDiffPane } from "../src/views/workspace/GitDiffPanes";
import { GitTab } from "../src/views/workspace/GitTab";
import { resolveGitTargetPath, sanitizeBidiDisplay } from "../src/views/workspace/filesTreeHelpers";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

function deferred<T>() {
  let resolveFn!: (v: T) => void;
  let rejectFn!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolveFn = res;
    rejectFn = rej;
  });
  return { promise, resolve: resolveFn, reject: rejectFn };
}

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

function testSession() {
  return makeSession({
    id: "s1",
    title: "S1",
    provider: "mock",
    model: "mock-1",
    cwd: "/repo",
  });
}

beforeEach(() => {
  resetMeshState({ connection: testConnectedState("hub", "Hub") });
  clearReviewAnnotations("s1");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("workspace Git 修复回归 (fix2)", () => {
  it("V50-270/V50-277: BiDi 与零宽字符在 GitDirtyFilesBox 与 GitCommitFilesPanel 转义并包裹 <bdi>", () => {
    const bidiName = "dir/invoice\u202egpj.exe";
    const zwName = "src/index\u200b.ts";
    expect(sanitizeBidiDisplay(bidiName)).toBe("dir/invoice[U+202E]gpj.exe");
    expect(sanitizeBidiDisplay(zwName)).toBe("src/index[U+200B].ts");

    const dirty: GitStatusFile[] = [{ path: bidiName, status: "M", staged: false }];
    const { unmount } = render(
      <GitDirtyFilesBox
        sessionId="s1"
        files={dirty}
        totalCount={1}
        filter=""
        onFilterChange={() => {}}
        onOpenDiff={() => {}}
      />,
    );
    const bdiText = screen.getByText("invoice[U+202E]gpj.exe");
    expect(bdiText.tagName.toLowerCase()).toBe("bdi");
    expect(screen.getByTitle("dir/invoice[U+202E]gpj.exe")).toBeTruthy();
    unmount();

    const detail = makeDetail("aaaa1111", [
      { path: zwName, status: "M", additions: 1, deletions: 0 },
    ]);
    render(
      <GitCommitFilesPanel
        sessionId="s1"
        detail={detail}
        now={1_700_000_100}
        filter=""
        onFilterChange={() => {}}
        onSelectFile={() => {}}
      />,
    );
    expect(screen.getByText("index[U+200B].ts").tagName.toLowerCase()).toBe("bdi");
  });

  it("V50-918: resolveGitTargetPath 拆分重命名路径后再传给 openWorkspaceFile", () => {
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
        filter=""
        onFilterChange={() => {}}
        onSelectFile={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "在文件面板打开" }));
    expect(openSpy).toHaveBeenCalledWith("s1", "src/new.ts");
  });

  it("V50-458: 展开提交详情时渲染贯通 SVG 续接泳道线", async () => {
    const graph = makeGraph();
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitCommit").mockResolvedValue(
      makeDetail(graph.commits[0]!.sha, [
        { path: "src/a.ts", status: "M", additions: 1, deletions: 0 },
      ]),
    );

    const { container } = render(<GitTab session={testSession()} />);
    const rowBtn = await screen.findByRole("button", { name: /feat: first/ });
    fireEvent.click(rowBtn);
    await screen.findByText("修改了 1 个文件");

    const contLine = container.querySelector('line[y1="0"][y2="100%"]');
    expect(contLine).toBeTruthy();
  });

  it("V50-905: 慢速 openDirtyDiff 在 fetchSingleFileDiff 之后返回不得劫持提交单文件 Diff", async () => {
    const dirtyFile: GitStatusFile = { path: "dirty.ts", status: "M", staged: false };
    const graph = makeGraph({ dirty_files: [dirtyFile] });
    const slowDirty = deferred<Awaited<ReturnType<typeof workspace.loadGitDiff>>>();

    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitDiff").mockReturnValue(slowDirty.promise);
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, filePath) => {
      if (!filePath) {
        return makeDetail(sha, [{ path: "src/a.ts", status: "M", additions: 1, deletions: 0 }]);
      }
      return {
        ...makeDetail(sha, []),
        diff: "@@ -1 +1 @@\n+commit line",
      };
    });

    const { container } = render(<GitTab session={testSession()} />);
    await screen.findByRole("button", { name: "1 项未提交" });
    fireEvent.click(await screen.findByTitle("dirty.ts"));

    // 切入提交单文件 Diff（应作废慢速 dirty 槽位）
    fireEvent.click(screen.getByRole("button", { name: /feat: first/ }));
    const fileBtn = await screen.findByTitle("src/a.ts");
    fireEvent.click(fileBtn);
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

  it("V50-906/V50-707: 单文件 Diff 加载中遇断线给出错误与重试；RPC 失败仅内联展示详情不重复弹 Toast", async () => {
    const graph = makeGraph();
    const pendingDiff = deferred<GitCommitDetail>();
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue(graph);
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, filePath) => {
      if (!filePath) {
        return makeDetail(sha, [{ path: "src/a.ts", status: "M", additions: 1, deletions: 0 }]);
      }
      return pendingDiff.promise;
    });

    render(<GitTab session={testSession()} />);
    fireEvent.click(await screen.findByRole("button", { name: /feat: first/ }));
    fireEvent.click(await screen.findByTitle("src/a.ts"));
    await screen.findByText("正在加载文件 Diff…");

    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    expect(await screen.findByText(/连接已断开/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "重试" })).toBeTruthy();

    // 重新连接并触发一次明确失败，确认只内联展示且不弹 Toast
    vi.spyOn(workspace, "loadGitCommit").mockRejectedValueOnce({
      code: "io_error",
      detail: "permission denied",
    });
    const toastsBefore = useMesh.getState().toasts.length;
    act(() => {
      useMesh.setState({ connection: testConnectedState("hub", "Hub") });
    });
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText(/permission denied/)).toBeTruthy();
    expect(useMesh.getState().toasts.length).toBe(toastsBefore);
  });

  it("V50-909/V50-913: 切换分支清空旧提交；返回空分支列表时重置 selectedBranch", async () => {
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

    render(<GitTab session={testSession()} />);
    await screen.findByText("feat: first");

    // 切分支触发失败后，旧分支提交不得残留
    const branchBtn = screen.getByTitle("全部分支");
    fireEvent.click(branchBtn);
    fireEvent.click(await screen.findByRole("option", { name: "feat" }));
    await waitFor(() => {
      expect(screen.queryByText("feat: first")).toBeNull();
    });
    expect(loadSpy).toHaveBeenCalledWith("s1", 80, "feat", null);

    // 返回空分支列表时，下一次刷新应回退到 branch=null
    loadSpy.mockResolvedValueOnce(makeGraph({ branches: [] }));
    loadSpy.mockResolvedValueOnce(makeGraph({ branches: [] }));
    fireEvent.click(screen.getByTitle("刷新"));
    await waitFor(() => {
      expect(loadSpy).toHaveBeenLastCalledWith("s1", 80, null, null);
    });
  });

  it("V50-910: loadMore 失败仅回滚同查询分支，被搜索打断失败时不误回滚 limit", async () => {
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
    const loadSpy = vi
      .spyOn(workspace, "loadGitGraph")
      .mockResolvedValueOnce(makeGraph({ commits: commits80 }))
      .mockReturnValueOnce(pendingMore.promise)
      .mockRejectedValueOnce({ code: "unknown", detail: "search failed" });

    render(<GitTab session={testSession()} />);
    await screen.findByText("commit 0");
    fireEvent.click(screen.getByRole("button", { name: "加载更多" }));
    await waitFor(() => expect(loadSpy).toHaveBeenCalledWith("s1", 140, null, null));

    const searchInput = screen.getByPlaceholderText("搜索提交或 SHA");
    fireEvent.change(searchInput, { target: { value: "needle" } });
    await waitFor(() => expect(loadSpy).toHaveBeenCalledWith("s1", 140, null, "needle"));

    // 再点刷新，确认 limit 仍为 140（未被失败的搜索错误回滚为 80）
    loadSpy.mockResolvedValueOnce(makeGraph({ commits: commits80 }));
    fireEvent.click(screen.getByTitle("刷新"));
    await waitFor(() => expect(loadSpy).toHaveBeenLastCalledWith("s1", 140, null, "needle"));
  });

  it("V50-914: GitDirtyDiffPane 在 repoPrefix 或 sessionId 变更时清空行选区", () => {
    const diff = ["--- a/src/a.ts", "+++ b/src/a.ts", "@@ -1,1 +1,2 @@", " a", "+b"].join("\n");
    const { rerender } = render(
      <GitDirtyDiffPane
        sessionId="s1"
        title="src/a.ts"
        path="src/a.ts"
        repoPrefix="sub"
        diff={diff}
        truncated={false}
        onClose={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /选择第 2 行/ }));
    expect(document.querySelector('[data-selected="true"]')).toBeTruthy();

    rerender(
      <GitDirtyDiffPane
        sessionId="s1"
        title="src/a.ts"
        path="src/a.ts"
        repoPrefix="other"
        diff={diff}
        truncated={false}
        onClose={() => {}}
      />,
    );
    expect(document.querySelector('[data-selected="true"]')).toBeNull();
  });

  it("S2-88/V50-208/V50-564: Git 与 workspaceChrome CSS 文本状态色统一使用 -fg 令牌且触控热区达标", () => {
    const chromeCss = readFileSync(
      resolve(__dirname, "../src/views/workspace/workspaceChrome.module.css"),
      "utf8",
    );
    expect(chromeCss).toContain("--git-fg: var(--color-warn-fg);");
    expect(chromeCss).toContain("--git-fg: var(--color-ok-fg);");
    expect(chromeCss).toContain("--git-fg: var(--color-err-fg);");

    const detailCss = readFileSync(
      resolve(__dirname, "../src/views/workspace/GitCommitDetail.module.css"),
      "utf8",
    );
    expect(detailCss).toContain("color: var(--color-warn-fg);");
    expect(detailCss).toContain("color: var(--color-ok-fg);");
    expect(detailCss).toContain("color: var(--color-err-fg);");
    expect(detailCss).toContain("min-block-size: 32px;");
  });
});
