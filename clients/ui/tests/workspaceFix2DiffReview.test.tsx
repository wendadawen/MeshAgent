import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { addReviewAnnotation, clearReviewAnnotations } from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { ReviewBatchDock, ReviewSelectionBar } from "../src/views/workspace/ReviewQuoteBar";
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

const MULTI_FILE_DIFF = [
  "diff --git a/src/a.ts b/src/a.ts",
  "--- a/src/a.ts",
  "+++ b/src/a.ts",
  "@@ -1,1 +1,2 @@",
  " const a = 1;",
  "+const a2 = 2;",
  "diff --git a/src/b.ts b/src/b.ts",
  "--- a/src/b.ts",
  "+++ b/src/b.ts",
  "@@ -10,1 +10,2 @@",
  " export const b = 1;",
  "+export const b2 = 2;",
].join("\n");

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  clearReviewAnnotations("s1", "hub-1");
  clearReviewAnnotations("s1", "hub-2");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("workspace Diff 与批注修复回归 (fix2)", () => {
  it("V50-915: repoPathToWorkspacePath 保留 Unix/macOS 文件名首尾空格", () => {
    expect(repoPathToWorkspacePath(" leading.ts", "")).toBe(" leading.ts");
    expect(repoPathToWorkspacePath("sub/ trailing.ts ", "sub")).toBe(" trailing.ts ");
  });

  it("V50-434: 多文件 fallbackDiff 点击非首文件行号时批注路径绑定到目标文件 src/b.ts", async () => {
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
        path="src/a.ts"
        fallbackDiff={MULTI_FILE_DIFF}
        refreshTick={0}
      />,
    );
    await screen.findByText(diffLine("+export const b2 = 2;"));
    const line11Btn = screen.getByRole("button", { name: /选择第 11 行/ });
    fireEvent.click(line11Btn);
    expect(screen.getByTitle("src/b.ts:L11")).toBeTruthy();
  });

  it("V50-907/V50-437/V50-916: 切换 gitHeadSha 立即清空旧 Diff 与选区，且 staged 模式不发陈旧 scope 请求", async () => {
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
    fireEvent.click(screen.getByRole("button", { name: /选择第 2 行/ }));
    expect(document.querySelector('[data-selected="true"]')).toBeTruthy();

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
    expect(document.querySelector('[data-selected="true"]')).toBeNull();
  });

  it("V50-908/V50-677: ReviewSelectionBar 切换 hubId 清空草稿，Escape 阻止冒泡", () => {
    const parentEsc = vi.fn();
    render(
      <div onKeyDown={parentEsc}>
        <ReviewSelectionBar
          sessionId="s1"
          selection={{ path: "src/a.ts", startLine: 2, endLine: 2 }}
          onClear={() => {}}
        />
      </div>,
    );
    fireEvent.click(screen.getByRole("button", { name: "添加批注" }));
    const input = screen.getByPlaceholderText(/输入行内审查批注/) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "old hub draft" } });

    // Escape 应关闭输入框且不冒泡到父容器
    fireEvent.keyDown(input, { key: "Escape" });
    expect(parentEsc).not.toHaveBeenCalled();

    // 重新输入后切换 hubId，草稿必须重置
    fireEvent.click(screen.getByRole("button", { name: "添加批注" }));
    const input2 = screen.getByPlaceholderText(/输入行内审查批注/) as HTMLInputElement;
    fireEvent.change(input2, { target: { value: "hub1 draft" } });
    act(() => {
      useMesh.setState({ hubId: "hub-2" });
    });
    expect(screen.queryByPlaceholderText(/输入行内审查批注/)).toBeNull();
  });

  it("V50-445/V50-901/V50-904: ReviewBatchDock 清空后重置展开、目录与文件名分离且在文件树可见", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 10 }],
    });
    act(() => {
      addReviewAnnotation({
        sessionId: "s1",
        hubId: "hub-1",
        path: "crates/server/src/gateway/workspace.rs",
        startLine: 12,
        endLine: 15,
        note: "check bounds",
      });
    });

    render(
      <FilesTab
        session={makeSession({
          id: "s1",
          title: "S1",
          provider: "mock",
          model: "mock-1",
          cwd: "/repo",
        })}
      />,
    );
    expect(await screen.findByText("a.ts")).toBeTruthy();

    // 文件树模式下仍可见暂存批注 Dock
    const toggle = screen.getByRole("button", { name: /已收集 1 条批注/ });
    fireEvent.click(toggle);
    expect(screen.getByText("crates/server/src/gateway/")).toBeTruthy();
    expect(screen.getByText("workspace.rs:L12-L15")).toBeTruthy();

    // 清空后重新新增，expanded 必须已重置为折叠
    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    act(() => {
      addReviewAnnotation({
        sessionId: "s1",
        hubId: "hub-1",
        path: "src/b.ts",
        startLine: 3,
        endLine: 3,
        note: "second",
      });
    });
    expect(screen.queryByText("second")).toBeNull();

    // 独立 ReviewBatchDock 也保持一致
    cleanup();
    render(<ReviewBatchDock sessionId="s1" />);
    expect(
      screen.getByRole("button", { name: /已收集 1 条批注/ }).getAttribute("aria-expanded"),
    ).toBe("false");
  });
});
