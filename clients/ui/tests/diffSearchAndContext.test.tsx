// Diff 内浮层搜索（⌘F/Ctrl+F、unified/split/虚拟化滚动居中）与整文件差异测试。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffLines } from "../src/components/DiffLines";
import { fillWholeFile, needsSource } from "../src/components/diffContext";
import { parseUnifiedDiff } from "../src/components/diffParser";
import * as workspace from "../src/state/workspace";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { GitCommitDetailPane, GitDirtyDiffPane } from "../src/views/workspace/GitDiffPanes";
import { testFile } from "./fixtures/domain";
import { bootMockBridge } from "./fixtures/stubs";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const SAMPLE_DIFF = [
  "diff --git a/src/demo.ts b/src/demo.ts",
  "--- a/src/demo.ts",
  "+++ b/src/demo.ts",
  "@@ -25,2 +25,3 @@",
  " const alpha = 1;",
  "-const targetValue = alpha + 1;",
  "+const targetValue = alpha + 2;",
  "+const secondTarget = targetValue * 2;",
  "@@ -55 +56,2 @@",
  " const middle = true;",
  "+const finalTarget = middle;",
].join("\n");

function makeSourceLines(total: number): string[] {
  return Array.from({ length: total }, (_, idx) => `const line_${idx + 1} = ${idx + 1};`);
}

function demoSource(): string[] {
  const src = makeSourceLines(80);
  src[24] = "const alpha = 1;";
  src[25] = "const targetValue = alpha + 2;";
  src[26] = "const secondTarget = targetValue * 2;";
  src[55] = "const middle = true;";
  src[56] = "const finalTarget = middle;";
  return src;
}

describe("DiffLines 内置 ⌘F/Ctrl+F 浮层搜索（unified / split / 虚拟列表）", () => {
  it("unified 模式支持 Ctrl+F 呼出浮层、高亮全部与当前命中、Enter/Shift+Enter/上下箭头跳转与 Esc 关闭", () => {
    const scrollIntoViewSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollIntoViewSpy;

    const view = render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        filePath="src/demo.ts"
        collapsibleFiles={false}
      />,
    );

    // 初始零常驻搜索条
    expect(screen.queryByRole("search", { name: "Diff 内搜索" })).toBeNull();

    fireEvent.keyDown(window, { key: "f", ctrlKey: true });
    const searchBar = screen.getByRole("search", { name: "Diff 内搜索" });
    const input = within(searchBar).getByLabelText("在 Diff 内查找") as HTMLInputElement;
    expect(document.activeElement).toBe(input);

    // 输入关键词：大小写不敏感命中 4 处（targetValue x3 + secondTarget + finalTarget -> "target" 共 5 处）
    fireEvent.change(input, { target: { value: "target" } });
    expect(within(searchBar).getByText("1 / 5")).toBeTruthy();
    expect(view.container.querySelectorAll('[data-diff-search-hit="active"]')).toHaveLength(1);
    expect(view.container.querySelectorAll('[data-diff-search-hit="match"]')).toHaveLength(4);
    expect(scrollIntoViewSpy).toHaveBeenCalled();

    // Enter / ArrowDown 前进，Shift+Enter / ArrowUp 后退
    fireEvent.keyDown(input, { key: "Enter" });
    expect(within(searchBar).getByText("2 / 5")).toBeTruthy();
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(within(searchBar).getByText("3 / 5")).toBeTruthy();
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(within(searchBar).getByText("2 / 5")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Enter", shiftKey: true });
    expect(within(searchBar).getByText("1 / 5")).toBeTruthy();

    // Esc 关闭浮层并清除所有高亮 mark
    fireEvent.keyDown(input, { key: "Escape" });
    expect(screen.queryByRole("search", { name: "Diff 内搜索" })).toBeNull();
    expect(view.container.querySelectorAll("[data-diff-search-hit]")).toHaveLength(0);
  });

  it("split 左右对照模式同样支持搜索高亮（ctx 行不重复计数）与平滑居中滚动", () => {
    const scrollIntoViewSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollIntoViewSpy;

    const view = render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        layout="split"
        filePath="src/demo.ts"
        collapsibleFiles={false}
      />,
    );

    fireEvent.keyDown(window, { key: "f", metaKey: true });
    const input = screen.getByLabelText("在 Diff 内查找");
    // "alpha" 在 ctx 行出现 1 次（双侧同步高亮但只计 1 次），在 del 和 add 各出现 1 次 -> 共 3 次
    fireEvent.change(input, { target: { value: "alpha" } });
    expect(screen.getByText("1 / 3")).toBeTruthy();
    // ctx 同步高亮双侧，因此第 1 处命中在左右列各有一个 active mark
    expect(view.container.querySelectorAll('[data-diff-search-hit="active"]').length).toBe(2);

    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByText("2 / 3")).toBeTruthy();
    expect(view.container.querySelectorAll('[data-diff-search-hit="active"]').length).toBe(1);
    expect(scrollIntoViewSpy).toHaveBeenCalled();
  });

  it("超 200 行虚拟列表命中后通过 scrollTo 自动平滑滚入视口居中", () => {
    const lines = [
      "diff --git a/big.ts b/big.ts",
      "--- a/big.ts",
      "+++ b/big.ts",
      "@@ -1,240 +1,240 @@",
    ];
    for (let i = 1; i <= 240; i += 1) {
      lines.push(i === 220 ? "+const needleAtBottom = 220;" : ` const filler_${i} = ${i};`);
    }
    const bigDiff = lines.join("\n");
    const scrollToSpy = vi.fn();
    const view = render(
      <DiffLines diff={bigDiff} variant="pane" filePath="big.ts" collapsibleFiles={false} />,
    );
    const pre = view.container.querySelector("pre")!;
    Object.defineProperty(pre, "clientHeight", { configurable: true, value: 300 });
    pre.scrollTo = scrollToSpy;

    fireEvent.keyDown(window, { key: "f", ctrlKey: true });
    fireEvent.change(screen.getByLabelText("在 Diff 内查找"), {
      target: { value: "needleAtBottom" },
    });

    expect(screen.getByText("1 / 1")).toBeTruthy();
    expect(scrollToSpy).toHaveBeenCalled();
    const callArg = scrollToSpy.mock.calls.at(-1)?.[0] as { top: number; behavior: string };
    expect(callArg.behavior).toBe("smooth");
    expect(callArg.top).toBeGreaterThan(2000);
  });

  it("card 模式不响应 Ctrl+F 浮层搜索", () => {
    render(<DiffLines diff={SAMPLE_DIFF} variant="card" filePath="src/demo.ts" />);
    fireEvent.keyDown(window, { key: "f", ctrlKey: true });
    expect(screen.queryByRole("search", { name: "Diff 内搜索" })).toBeNull();
  });

  it("FilePreviewPane 在 Diff 模式下点击现有 🔍 按钮直接呼出 Diff 浮层搜索而不踢回源码", async () => {
    const boot = await bootMockBridge();
    try {
      vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
        diff: SAMPLE_DIFF,
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: false,
      });
      render(
        <FilePreviewPane
          sessionId={boot.sessions[0]!.id}
          file={testFile("src/demo.ts", makeSourceLines(80).join("\n"))}
          gitStatus="M"
          initialDiff
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );

      await screen.findByText(/secondTarget/);
      fireEvent.click(screen.getByTitle("在 Diff 内查找"));
      const input = screen.getByLabelText("在 Diff 内查找");
      fireEvent.change(input, { target: { value: "finalTarget" } });
      expect(screen.getByText("1 / 1")).toBeTruthy();
      // 仍在 Diff 视图内（不出现源码行号节点）
      expect(document.querySelector("[data-code-line]")).toBeNull();
    } finally {
      boot.stop();
    }
  });
});

describe("差异展示整个文件", () => {
  /** 按服务端规则分段返回 `src`。 */
  const pages = (src: string[], size = 1000) =>
    vi.fn(async (start: number) => ({
      start,
      total: src.length,
      size: src.join("\n").length,
      lines: src.slice(start - 1, start - 1 + size),
      clipped: false,
    }));
  const rowsOf = (root: HTMLElement) =>
    Array.from(root.querySelectorAll<HTMLElement>("[data-diff-kind]")).map((row) => {
      const nos = Array.from(row.querySelectorAll('[class*="lineNo"]')).map((n) => n.textContent);
      return `${nos.join(",")}|${row.querySelector('[class*="code"]')?.textContent ?? ""}`;
    });

  it.each(["unified", "split"] as const)(
    "补丁只带改动附近时，%s 视图仍是整个文件",
    async (layout) => {
      const readSource = pages(demoSource());
      const { container } = render(
        <DiffLines
          diff={SAMPLE_DIFF}
          variant="pane"
          layout={layout}
          filePath="src/demo.ts"
          collapsibleFiles={false}
          readSource={readSource}
        />,
      );
      await waitFor(() => expect(container.textContent).toContain("line_80 = 80;"));
      expect(container.textContent).not.toContain("@@");
      expect(readSource).toHaveBeenCalledTimes(1);
      if (layout === "split") return;
      const rows = rowsOf(container);
      // 80 行新文件加上 1 行被删的旧行，旧、新行号各自连续。
      expect(rows).toHaveLength(81);
      expect(rows[0]).toBe("1,1| const line_1 = 1;");
      expect(rows[24]).toBe("25,25| const alpha = 1;");
      expect(rows[28]).toBe("27,28| const line_28 = 28;");
      expect(rows[80]).toBe("78,80| const line_80 = 80;");
    },
  );

  it("文件很长时只读露出来的那一段，往下滚再读后面的，行数从一开始就是全的", async () => {
    const src = makeSourceLines(6000);
    src[3000] = "const changed = true;";
    const readSource = pages(src);
    const { container } = render(
      <DiffLines
        diff={
          "--- a/big.ts\n+++ b/big.ts\n@@ -3001 +3001 @@\n-const old = 1;\n+const changed = true;"
        }
        variant="pane"
        filePath="big.ts"
        collapsibleFiles={false}
        readSource={readSource}
      />,
    );
    const pre = container.querySelector("pre")!;
    Object.defineProperty(pre, "clientHeight", { value: 600, configurable: true });
    const goTo = (line: number) => {
      pre.scrollTop = line * 19;
      fireEvent.scroll(pre);
    };
    goTo(3000);
    await waitFor(() => expect(container.textContent).toContain("line_3010 = 3010;"));
    const first = readSource.mock.calls.length;
    expect(first).toBeLessThanOrEqual(3);
    goTo(5000);
    await waitFor(() => expect(container.textContent).toContain("line_5000 = 5000;"));
    expect(readSource.mock.calls.length).toBeLessThanOrEqual(first + 2);
  });

  it("读不到文件或内容与补丁对不上时只显示补丁，不拼错行", async () => {
    for (const readSource of [
      vi.fn(async () => Promise.reject(new Error("断线"))),
      pages(makeSourceLines(80)),
    ]) {
      const { container } = render(
        <DiffLines
          diff={SAMPLE_DIFF}
          variant="pane"
          filePath="src/demo.ts"
          collapsibleFiles={false}
          readSource={readSource}
        />,
      );
      await waitFor(() => expect(container.textContent).toContain("@@ -55 +56,2 @@"));
      expect(container.textContent).not.toContain("line_1 ");
      cleanup();
    }
  });

  it("补丁边界：纯插入、纯删除行号不错位，整文件补丁不再多读，截断处不补未变行", () => {
    const fill = (patch: string, total: number) =>
      fillWholeFile(parseUnifiedDiff(`--- a/z\n+++ b/z\n${patch}`, "z")[0]!, total).map(
        ({ line }) => [line.oldLine, line.newLine],
      );
    expect(fill("@@ -2,0 +3 @@\n+x", 4)).toEqual([
      [1, 1],
      [2, 2],
      [null, 3],
      [3, 4],
    ]);
    expect(fill("@@ -3 +2,0 @@\n-x", 3)).toEqual([
      [1, 1],
      [2, 2],
      [3, null],
      [4, 3],
    ]);
    // 声明 9 行只给了 2 行：后面还有没显示的改动，到此为止。
    expect(fill("@@ -1,9 +1,9 @@\n a\n-b", 20)).toEqual([
      [1, 1],
      [2, null],
    ]);
    const block = (patch: string) => parseUnifiedDiff(`--- a/z\n+++ b/z\n${patch}`, "z")[0]!;
    expect(needsSource(block("@@ -1,2 +1,3 @@\n a\n+b\n c"))).toBe(false);
    expect(needsSource(block("@@ -1,3 +0,0 @@\n-a\n-b\n-c"))).toBe(false);
    expect(needsSource(block("@@ -1,4 +1,5 @@\n+x\n a\n b\n c\n d"))).toBe(false);
    expect(needsSource(block("@@ -1,3 +1,4 @@\n+x\n a\n b\n c"))).toBe(true);
  });

  it("特别大的文件查找时不读完整个文件，命中数带「+」", async () => {
    const src = demoSource();
    const readSource = vi.fn(async (start: number) => ({
      start,
      total: 100_000,
      size: 64 * 1024 * 1024,
      lines: src.slice(start - 1),
      clipped: false,
    }));
    render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        filePath="src/demo.ts"
        collapsibleFiles={false}
        readSource={readSource}
        searchOpen
      />,
    );
    await waitFor(() => expect(readSource).toHaveBeenCalled());
    await act(async () => undefined);
    const reads = readSource.mock.calls.length;
    fireEvent.change(screen.getByRole("textbox", { name: "在 Diff 内查找" }), {
      target: { value: "alpha" },
    });
    await act(async () => undefined);
    expect(screen.getByRole("search").textContent).toMatch(/\/ \d+\+/);
    expect(readSource.mock.calls.length).toBe(reads);
  });

  it.each([
    ["改动", { path: "sub/src/demo.ts", rev: undefined }],
    ["暂存", { path: "sub/src/demo.ts", rev: "" }],
    ["提交", { path: "sub/src/demo.ts", rev: "deadbeef" }],
  ])("Git「%s」的整文件各读各的版本", async (_name, { path, rev }) => {
    const read = pages(demoSource());
    const spy = vi
      .spyOn(workspace, "readWorkspaceLines")
      .mockImplementation(async (_sid, _version, start) => read(start));
    const shared = {
      sessionId: "s1",
      repoPrefix: "sub",
      diff: SAMPLE_DIFF,
      truncated: false,
      onClose: vi.fn(),
    };
    const { container } = render(
      rev ? (
        <GitCommitDetailPane {...shared} sha={rev} filePath={path} loading={false} error={null} />
      ) : (
        <GitDirtyDiffPane {...shared} title={path} path={path} staged={rev === ""} />
      ),
    );
    await waitFor(() => expect(container.textContent).toContain("line_80 = 80;"));
    expect(spy.mock.calls[0]![1]).toEqual(
      rev === undefined ? { path: "src/demo.ts" } : { path, rev, pathInRepo: true },
    );
    fireEvent.click(screen.getByTitle("在 Diff 内查找"));
    expect(screen.getByRole("search", { name: "Diff 内搜索" })).toBeTruthy();
  });

  it("已提交的回合从那次提交里读整个文件", async () => {
    const read = pages(demoSource());
    const spy = vi
      .spyOn(workspace, "readWorkspaceLines")
      .mockImplementation(async (_sid, _version, start) => read(start));
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: SAMPLE_DIFF,
      truncated: false,
      source: "turn_commit",
      has_unstaged: false,
      has_staged: false,
      commit: { sha: "c0ffee1", short_sha: "c0ffee1", message: "改", commit_count: 1 },
    });
    const { container } = render(
      <FileDiffView
        sessionId="s1"
        path="src/demo.ts"
        turnReview
        gitBaseSha="aaaaaaa"
        gitHeadSha="c0ffee1"
        refreshTick={0}
      />,
    );
    await waitFor(() => expect(container.textContent).toContain("line_80 = 80;"));
    expect(spy.mock.calls[0]![1]).toEqual({
      path: "src/demo.ts",
      rev: "c0ffee1",
      pathInRepo: false,
    });
  });

  it("自动剥离 index 哈希与首行全文件 @@ 噪声、定位到首处改动行，且提交详情顶栏将 SHA 收敛进更多菜单", async () => {
    // 1) 全上下文 260 行 Diff（改动位于第 160 行）：隐藏 index 哈希与首行 @@，并自动滚至第 160 行附近
    const fullLines = [
      "diff --git a/vllm/op_backends.py b/vllm/op_backends.py",
      "index 7038addc24..e667bbbac3 100644",
      "--- a/vllm/op_backends.py",
      "+++ b/vllm/op_backends.py",
      "@@ -1,258 +1,260 @@",
      ...Array.from({ length: 159 }, (_, i) => ` line_${i + 1} = ${i + 1}`),
      "+added_line_160 = True",
      "+added_line_161 = True",
      ...Array.from({ length: 99 }, (_, i) => ` line_${i + 160} = ${i + 160}`),
    ].join("\n");

    const view = render(
      <GitCommitDetailPane
        sessionId="s1"
        sha="4071cb70deadbeef1234567890abcdef12345678"
        filePath="vllm/op_backends.py"
        diff={fullLines}
        truncated={false}
        loading={false}
        error={null}
        fileIndex={5}
        fileCount={14}
        onStepFile={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    // 顶栏不再渲染独立的 SHA 按钮块（把横向宽度还给文件路径），而是在 `···` 菜单内提供复制 SHA
    expect(screen.queryByTitle("复制完整 SHA")).toBeNull();
    expect(screen.getByText("6 / 14")).toBeTruthy();
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.getByRole("menuitem", { name: "复制 SHA (4071cb70)" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    // 正文不展示 index 哈希与冗余首行 @@ 头，且已自动滚至第 160 行附近
    expect(view.container.textContent).not.toContain("7038addc24..e667bbbac3");
    expect(view.container.textContent).not.toContain("@@ -1,258 +1,260 @@");
    const pre = view.container.querySelector("pre") as HTMLElement;
    expect(pre.scrollTop).toBeGreaterThan(2000);
    cleanup();

    // 2) 重命名与纯权限变更等有效元信息仍保留，同时过滤 similarity index / index 哈希噪声
    const modeOnlyDiff = [
      "diff --git a/bin/run.sh b/bin/run.sh",
      "old mode 100644",
      "new mode 100755",
      "index 1111111..2222222",
    ].join("\n");
    const modeView = render(
      <DiffLines
        diff={modeOnlyDiff}
        variant="pane"
        filePath="bin/run.sh"
        collapsibleFiles={false}
      />,
    );
    expect(modeView.container.textContent).toContain("new mode 100755");
    expect(modeView.container.textContent).not.toContain("1111111..2222222");
    cleanup();
  });
});
