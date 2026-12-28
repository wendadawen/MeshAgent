import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { repoPathToWorkspacePath } from "../src/views/workspace/fileReviewHelpers";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

const diffLine = (expected: string) => (_: string, el: Element | null) =>
  Boolean(el?.matches("[data-diff-kind] > span:last-child")) && el?.textContent === expected;

function deferred<T>() {
  let resolveFn!: (v: T) => void;
  const promise = new Promise<T>((res) => {
    resolveFn = res;
  });
  return { promise, resolve: resolveFn };
}

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("workspace Diff 修复回归 (fix2)", () => {
  it("V50-915: repoPathToWorkspacePath 保留 Unix/macOS 文件名首尾空格", () => {
    expect(repoPathToWorkspacePath(" leading.ts", "")).toBe(" leading.ts");
    expect(repoPathToWorkspacePath("sub/ trailing.ts ", "sub")).toBe(" trailing.ts ");
  });

  it("V50-907/V50-437/V50-916: 切换 gitHeadSha 立即清空旧 Diff，且 staged 模式不发陈旧 scope 请求", async () => {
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

    // 切到「已暂存」模式
    fireEvent.click(screen.getByRole("button", { name: "已暂存" }));
    await screen.findByText(diffLine("+staged"));

    // 切换 gitHeadSha -> 不应保留旧 Diff，也不应发 scope="staged" 的陈旧请求
    rerender(<FileDiffView sessionId="s1" path="src/a.ts" gitHeadSha="sha2" refreshTick={0} />);
    await waitFor(() => {
      expect(screen.getByText("正在加载 Diff…")).toBeTruthy();
    });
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
