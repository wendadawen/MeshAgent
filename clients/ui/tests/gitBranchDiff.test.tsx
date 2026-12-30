// Git 三切页「提交 · 改动 · 分支」：独享分支总改动切页、无内联筛选框、大列表自动折叠与一键折叠/展开、单文件步进与全量 Diff 交互测试。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as workspace from "../src/state/workspace";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

describe("GitTab 分支总改动独立切页", () => {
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

  it("顶栏不展示突兀蓝块，点击「分支」切页独享目录树并支持单文件步进、切换基线与全部 Diff", async () => {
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

    const branchSpy = vi
      .spyOn(workspace, "loadGitBranchDiff")
      .mockImplementation(async (_sid, opts = {}) => {
        const base = opts.baseRef ?? "main";
        if (opts.path) {
          return {
            current_branch: "feat/login",
            base_ref: base,
            commit_count: 2,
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
            files: [],
            diff: `--- a/src/auth.ts\n+++ b/src/auth.ts\n@@ -1 +1,2 @@\n line\n+full diff vs ${base}\n`,
            truncated: false,
          };
        }
        return {
          current_branch: "feat/login",
          base_ref: base,
          commit_count: 2,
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

    // 默认在「提交」切页，顶栏无蓝色「分支改动」按钮，切页条展示「分支 2」
    const branchTab = await screen.findByRole("tab", { name: /分支\s*2/ });
    expect(screen.queryByRole("button", { name: "分支改动" })).toBeNull();
    expect(container.querySelector("[data-branch-diff-box]")).toBeNull();

    // 切到「分支」页：独享目录树，无内联筛选框，支持单文件净 Diff 与上一/下一文件步进
    fireEvent.click(branchTab);
    const box = container.querySelector("[data-branch-diff-box]") as HTMLElement;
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

    // 返回后切换基线到 release/v2 并点击全部 Diff 图标
    fireEvent.click(screen.getByTitle("返回"));
    fireEvent.click(within(box).getByRole("button", { name: "main" }));
    fireEvent.click(await screen.findByRole("option", { name: "release/v2" }));
    await screen.findByTitle("src/release.ts");
    expect(branchSpy).toHaveBeenCalledWith("s-branch", {
      baseRef: "release/v2",
      includeDiff: false,
    });

    fireEvent.click(within(box).getByRole("button", { name: "查看分支全部 Diff" }));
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
    vi.spyOn(workspace, "loadGitBranchDiff").mockResolvedValue({
      current_branch: "feat/big",
      base_ref: "main",
      commit_count: 1,
      files: manyFiles,
      diff: "",
      truncated: false,
    });

    render(<GitTab session={session} />);
    fireEvent.click(await screen.findByRole("tab", { name: /分支\s*26/ }));
    expect(screen.getByTitle("alpha")).toBeTruthy();
    expect(screen.getByTitle("beta")).toBeTruthy();
    // 超过阈值默认收起目录，不渲染内联文件筛选框
    expect(screen.queryByTitle("alpha/file-0.ts")).toBeNull();
    expect(screen.queryByPlaceholderText("筛选文件")).toBeNull();

    // 一键全部展开与再次全部折叠
    fireEvent.click(screen.getByRole("button", { name: "展开全部目录" }));
    expect(screen.getByTitle("alpha/file-0.ts")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "折叠全部目录" }));
    expect(screen.queryByTitle("alpha/file-0.ts")).toBeNull();
  });

  it("仅有一个分支且无未提交改动时不渲染切页条与分支页", async () => {
    const session = testSession({ id: "s-single", cwd: "/repo" });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      branches: [{ name: "main", current: true, remote: false, ahead: 0, behind: 0 }],
      commits: [],
    });
    const branchSpy = vi.spyOn(workspace, "loadGitBranchDiff");

    const { container } = render(<GitTab session={session} />);
    await screen.findByText("暂无提交记录");
    expect(screen.queryByRole("tablist", { name: "Git 视图切换" })).toBeNull();
    expect(container.querySelector("[data-branch-diff-box]")).toBeNull();
    expect(branchSpy).not.toHaveBeenCalled();
  });
});
