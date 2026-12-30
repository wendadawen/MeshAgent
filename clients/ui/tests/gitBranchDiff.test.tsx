// Git 分支总改动折叠区：自动识别切出基线、切换基线分支、展开文件统计清单、单文件步进与全量 Diff 交互测试。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as workspace from "../src/state/workspace";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

describe("GitTab 分支总改动对比区", () => {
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

  it("自动展示折叠对比区、支持展开看单文件净 Diff 与切换基线及查看全部 Diff", async () => {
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

    // 默认不占额外行，仅在顶栏紧凑展示改动文件数；点击顶栏分支改动按钮再展开清单
    const toggleBtn = await screen.findByRole("button", { name: "分支改动" });
    await waitFor(() => expect(toggleBtn.textContent).toContain("2"));
    expect(container.querySelector("[data-branch-diff-box]")).toBeNull();
    expect(screen.queryByTitle("src/auth.ts")).toBeNull();

    // 点击展开看到合并后的按文件清单（含未跟踪新文件），点击单文件加载单文件净 Diff 并支持上一/下一文件步进
    fireEvent.click(toggleBtn);
    const box = container.querySelector("[data-branch-diff-box]") as HTMLElement;
    expect(box).not.toBeNull();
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

  it("仅有一个分支的本地单分支仓库不展示分支改动按钮", async () => {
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
    expect(screen.queryByRole("button", { name: "分支改动" })).toBeNull();
    expect(container.querySelector("[data-branch-diff-box]")).toBeNull();
    expect(branchSpy).not.toHaveBeenCalled();
  });
});
