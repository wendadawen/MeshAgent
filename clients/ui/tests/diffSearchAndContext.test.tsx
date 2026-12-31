// Diff 内浮层搜索（⌘F/Ctrl+F、unified/split/虚拟化滚动居中）与 Hunk 上下文按需展开（±20 行、懒加载源码）测试。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffLines } from "../src/components/DiffLines";
import { expandBlockDisplayItems, splitSourceLines } from "../src/components/diffContext";
import { parseUnifiedDiff } from "../src/components/diffParser";
import { usePrefs } from "../src/state/prefs";
import * as workspace from "../src/state/workspace";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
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
  "@@ -25,3 +25,4 @@",
  " const alpha = 1;",
  "-const targetValue = alpha + 1;",
  "+const targetValue = alpha + 2;",
  "+const secondTarget = targetValue * 2;",
  "@@ -55,2 +56,3 @@",
  " const middle = true;",
  "+const finalTarget = middle;",
].join("\n");

function makeSourceLines(total: number): string[] {
  return Array.from({ length: total }, (_, idx) => `const line_${idx + 1} = ${idx + 1};`);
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

describe("DiffLines Hunk 按需展开上下文（±20 行与源码懒加载）", () => {
  it("首 hunk 上方、hunk 之间与末 hunk 下方支持按 20 行分步展开，首次点击才懒加载源码", async () => {
    const allLines = makeSourceLines(85);
    const loadSourceLines = vi.fn(async () => allLines);

    render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        filePath="src/demo.ts"
        collapsibleFiles={false}
        loadSourceLines={loadSourceLines}
      />,
    );

    // 首次点击前不主动加载完整源码
    expect(loadSourceLines).not.toHaveBeenCalled();

    // 首 hunk 从第 25 行开始（上方 24 行隐藏），两 hunk 间有 27 行隐藏（new 29..55）
    const topBtn = screen.getAllByRole("button", { name: "↑ 展开上方 20 行" })[0]!;
    expect(screen.getByText("隐藏 27 行")).toBeTruthy();
    // 源码总行数未知时暂不显示末 hunk 下方分隔行
    expect(screen.queryByRole("button", { name: /展开下方 27 行/ })).toBeNull();

    // 点击展开首 hunk 上方 20 行（第 5..24 行）
    fireEvent.click(topBtn);
    await waitFor(() => expect(loadSourceLines).toHaveBeenCalledTimes(1));
    await screen.findByText(/line_5/);
    const expandedRow5 = screen.getByText(/line_5/).closest("[data-expanded-context]");
    expect(expandedRow5?.textContent).toContain("const line_5 = 5;");
    expect(expandedRow5?.querySelector(".hljs-keyword")).not.toBeNull();
    expect(screen.getByText(/line_24/)).toBeTruthy();
    // 剩余 4 行 -> 按钮更新为「↑ 展开上方 4 行」
    const topRestBtn = screen.getByRole("button", { name: "↑ 展开上方 4 行" });
    fireEvent.click(topRestBtn);
    expect(screen.getByText(/line_1\b/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /展开上方 4 行/ })).toBeNull();

    // 源码总行数（85）已加载，末 hunk（56..58）下方应出现「↓ 展开下方 20 行」
    const downBtns = screen.getAllByRole("button", { name: "↓ 展开下方 20 行" });
    expect(downBtns.length).toBe(2);

    // 点击两 hunk 之间的「↓ 展开下方 20 行」-> 剩余 7 行合并为单个「展开隐藏的 7 行」
    fireEvent.click(downBtns[0]!);
    expect(screen.getByText(/line_29/)).toBeTruthy();
    expect(screen.getByText(/line_48/)).toBeTruthy();
    const restBetweenBtn = screen.getByRole("button", { name: "展开隐藏的 7 行" });
    fireEvent.click(restBetweenBtn);
    expect(screen.getByText(/line_55/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "展开隐藏的 7 行" })).toBeNull();

    // 点击末 hunk 下方两次（20 行 + 剩余 7 行）直到文末
    fireEvent.click(screen.getByRole("button", { name: "↓ 展开下方 20 行" }));
    expect(screen.getByText(/line_59/)).toBeTruthy();
    expect(screen.getByText(/line_78/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "↓ 展开下方 7 行" }));
    expect(screen.getByText(/line_85/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /展开下方/ })).toBeNull();

    // 全程仅懒加载一次源码
    expect(loadSourceLines).toHaveBeenCalledTimes(1);
  });

  it("split 左右对照模式同样支持展开上下文并保持双栏行号准确", async () => {
    const allLines = makeSourceLines(40);
    const diff = [
      "diff --git a/src/s.ts b/src/s.ts",
      "--- a/src/s.ts",
      "+++ b/src/s.ts",
      "@@ -10,2 +10,3 @@",
      " const a = 10;",
      "+const added = 11;",
      " const b = 12;",
    ].join("\n");

    const view = render(
      <DiffLines
        diff={diff}
        variant="pane"
        layout="split"
        filePath="src/s.ts"
        collapsibleFiles={false}
        sourceLines={allLines}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "↑ 展开上方 9 行" }));
    const leftAndRight = view.container.querySelectorAll('[class*="splitScrollPane"]');
    expect(leftAndRight).toHaveLength(2);
    expect(leftAndRight[0]!.textContent).toContain("line_1 = 1;");
    expect(leftAndRight[1]!.textContent).toContain("line_1 = 1;");
  });

  it("GitDirtyDiffPane 遇到 -U3 回退补丁自动复用 readWorkspaceFile 补拉全文，全文补丁零多余请求，并支持顶部搜索按钮", async () => {
    const boot = await bootMockBridge();
    try {
      usePrefs.setState({ diffLayout: "unified" });
      const fullSrc = makeSourceLines(80);
      fullSrc[24] = "const alpha = 1;";
      fullSrc[25] = "const targetValue = alpha + 2;";
      fullSrc[26] = "const secondTarget = targetValue * 2;";
      fullSrc[55] = "const middle = true;";
      fullSrc[56] = "const finalTarget = middle;";
      const src = fullSrc.join("\n") + "\n";
      expect(splitSourceLines(src)).toHaveLength(80);
      const readSpy = vi
        .spyOn(workspace, "readWorkspaceFile")
        .mockResolvedValue(testFile("src/demo.ts", src));

      render(
        <GitDirtyDiffPane
          sessionId={boot.sessions[0]!.id}
          title="src/demo.ts"
          path="src/demo.ts"
          diff={SAMPLE_DIFF}
          truncated={false}
          onClose={vi.fn()}
        />,
      );

      await waitFor(() =>
        expect(readSpy).toHaveBeenCalledWith(boot.sessions[0]!.id, "src/demo.ts"),
      );
      await screen.findByText(/line_1\b/);
      expect(screen.getByText(/line_80\b/)).toBeTruthy();
      expect(screen.queryByRole("button", { name: /展开上方|展开下方|展开隐藏/ })).toBeNull();

      // 顶栏搜索按钮同样可打开 Diff 浮层搜索
      fireEvent.click(screen.getByTitle("在 Diff 内查找"));
      expect(screen.getByRole("search", { name: "Diff 内搜索" })).toBeTruthy();
    } finally {
      boot.stop();
    }
  });

  it("零长度 hunk 消除 off-by-1 行号错位，暂存/历史提交不误读磁盘，且临时报错后允许重试", async () => {
    const src = makeSourceLines(10);
    // 纯插入：在 old 第 5 行后插入 2 行（new 第 6..7 行），上方应完整露出 1..5 且旧新行号相等。
    const insertBlock = parseUnifiedDiff(
      "--- a/z.ts\n+++ b/z.ts\n@@ -5,0 +6,2 @@\n+const ins1 = 1;\n+const ins2 = 2;",
      "z.ts",
    )[0]!;
    const insertItems = expandBlockDisplayItems(
      insertBlock,
      src,
      { [`${insertBlock.key}:gap:top`]: { fromTop: 0, fromBottom: 5 } },
      true,
    );
    const expandedInsert = insertItems.filter((it) => it.kind === "line" && it.expanded);
    expect(expandedInsert).toHaveLength(5);
    expect(
      expandedInsert.map((it) => (it.kind === "line" ? [it.line.oldLine, it.line.newLine] : [])),
    ).toEqual([
      [1, 1],
      [2, 2],
      [3, 3],
      [4, 4],
      [5, 5],
    ]);

    // 纯删除：删除 old 第 6..7 行（new 锚点为 5），上方应同样露出 1..5 且旧新行号相等。
    const delBlock = parseUnifiedDiff(
      "--- a/z.ts\n+++ b/z.ts\n@@ -6,2 +5,0 @@\n-const d1 = 1;\n-const d2 = 2;",
      "z.ts",
    )[0]!;
    const delItems = expandBlockDisplayItems(
      delBlock,
      src,
      { [`${delBlock.key}:gap:top`]: { fromTop: 0, fromBottom: 5 } },
      true,
    );
    const expandedDel = delItems.filter((it) => it.kind === "line" && it.expanded);
    expect(
      expandedDel.map((it) => (it.kind === "line" ? [it.line.oldLine, it.line.newLine] : [])),
    ).toEqual([
      [1, 1],
      [2, 2],
      [3, 3],
      [4, 4],
      [5, 5],
    ]);

    // 临时失败后允许再次点击重试成功
    const flakeyLoad = vi
      .fn<() => Promise<string[] | null>>()
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(makeSourceLines(40));
    render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        filePath="src/demo.ts"
        collapsibleFiles={false}
        loadSourceLines={flakeyLoad}
      />,
    );
    const btn = screen.getAllByRole("button", { name: "↑ 展开上方 20 行" })[0]!;
    fireEvent.click(btn);
    await waitFor(() => expect(flakeyLoad).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getAllByRole("button", { name: "↑ 展开上方 20 行" })[0]!);
    await waitFor(() => expect(flakeyLoad).toHaveBeenCalledTimes(2));
    await screen.findByText(/line_5/);

    // 暂存区 Diff 与历史提交 Diff 禁用从磁盘读当前文件展开上下文
    cleanup();
    const readSpy = vi.spyOn(workspace, "readWorkspaceFile");
    render(
      <GitDirtyDiffPane
        sessionId="s1"
        title="src/demo.ts"
        path="src/demo.ts"
        staged
        diff={SAMPLE_DIFF}
        truncated={false}
        onClose={vi.fn()}
      />,
    );
    expect(screen.queryByRole("button", { name: /展开上方/ })).toBeNull();
    cleanup();
    render(
      <GitCommitDetailPane
        sessionId="s1"
        sha="deadbeef"
        filePath="src/demo.ts"
        diff={SAMPLE_DIFF}
        truncated={false}
        loading={false}
        error={null}
        onClose={vi.fn()}
      />,
    );
    expect(screen.queryByRole("button", { name: /展开上方/ })).toBeNull();
    expect(readSpy).not.toHaveBeenCalled();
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

    // 3) FilePreviewPane 切到 Diff 遇到 -U3 回退补丁时，利用已有全文源码自动无缝展开整文件（零手动展开按钮）
    const boot = await bootMockBridge();
    try {
      const fullSrc = makeSourceLines(80);
      fullSrc[24] = "const alpha = 1;";
      fullSrc[25] = "const targetValue = alpha + 2;";
      fullSrc[26] = "const secondTarget = targetValue * 2;";
      fullSrc[55] = "const middle = true;";
      fullSrc[56] = "const finalTarget = middle;";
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
          file={testFile("src/demo.ts", fullSrc.join("\n") + "\n")}
          gitStatus="M"
          initialDiff
          onBack={vi.fn()}
          onRefresh={vi.fn()}
        />,
      );
      await screen.findByText(/secondTarget/);
      expect(screen.getByText(/line_1\b/)).toBeTruthy();
      expect(screen.getByText(/line_80\b/)).toBeTruthy();
      expect(screen.queryByRole("button", { name: /展开上方|展开下方|展开隐藏/ })).toBeNull();
    } finally {
      boot.stop();
    }
  });

  it("autoExpandAll + loadSourceLines 在遇到 -U3 折叠补丁时自动补拉全文，全文补丁则跳过多余 RPC", async () => {
    const matchingSrc = makeSourceLines(80);
    matchingSrc[24] = "const alpha = 1;";
    matchingSrc[25] = "const targetValue = alpha + 2;";
    matchingSrc[26] = "const secondTarget = targetValue * 2;";
    matchingSrc[55] = "const middle = true;";
    matchingSrc[56] = "const finalTarget = middle;";
    const loadForU3 = vi.fn(async () => matchingSrc);
    render(
      <DiffLines
        diff={SAMPLE_DIFF}
        variant="pane"
        filePath="src/demo.ts"
        collapsibleFiles={false}
        autoExpandAll
        loadSourceLines={loadForU3}
      />,
    );
    await waitFor(() => expect(loadForU3).toHaveBeenCalledTimes(1));
    await screen.findByText(/line_1\b/);
    expect(screen.getByText(/line_80\b/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /展开上方|展开下方|展开隐藏/ })).toBeNull();
    cleanup();

    const fullDiff = [
      "diff --git a/src/full.ts b/src/full.ts",
      "--- a/src/full.ts",
      "+++ b/src/full.ts",
      "@@ -1,2 +1,3 @@",
      " const a = 1;",
      "+const b = 2;",
      " const c = 3;",
    ].join("\n");
    const loadForFull = vi.fn(async () => ["const a = 1;", "const b = 2;", "const c = 3;"]);
    render(
      <DiffLines
        diff={fullDiff}
        variant="pane"
        filePath="src/full.ts"
        collapsibleFiles={false}
        autoExpandAll
        loadSourceLines={loadForFull}
      />,
    );
    await Promise.resolve();
    expect(loadForFull).not.toHaveBeenCalled();
  });
});
