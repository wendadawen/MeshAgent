// 源码阅读器全面升级回归测试：单行横滑与虚拟滚动、滚动位置记忆与恢复、符号大纲跳行、源码搜索分色与词级高亮、Diff 宽屏分栏与双栏顶栏开关。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  getFileScroll,
  makeCodeReaderScopeKey,
  saveFileScroll,
  useCodeReader,
} from "../src/state/codeReader";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { FileDiffView } from "../src/views/workspace/FileDiffView";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession } from "./fixtures/domain";

function mockMatchMedia(narrow: boolean) {
  vi.spyOn(window, "matchMedia").mockImplementation((query: string): MediaQueryList => ({
    matches: query.includes("max-width") ? narrow : false,
    media: query,
    onchange: null,
    addListener: () => undefined,
    removeListener: () => undefined,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    dispatchEvent: () => false,
  }));
}

function setSelectionText(text: string) {
  vi.spyOn(window, "getSelection").mockReturnValue({
    toString: () => text,
  } as unknown as Selection);
}

describe("源码阅读器全面升级 UI 回归", () => {
  beforeEach(() => {
    resetMeshState();
    useCodeReader.setState({ scopes: Object.create(null), scopeOrder: [] });
    usePrefs.setState({ diffLayout: "split" });
    mockMatchMedia(false);
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    useMesh.setState({
      hubId: "hub-1",
      sessions: [s1],
      activeId: "s1",
      connection: testConnectedState("hub-1", "Hub 1"),
      fileOpenRequest: null,
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("源码阅读器始终保持不换行横滑且不暴露自动换行开关，窄屏亦如此", () => {
    mockMatchMedia(true);
    const manyLines = Array.from(
      { length: 750 },
      (_, i) => `const line_${i + 1} = "long content";`,
    );
    const file = testFile("src/big.ts", manyLines.join("\n"));

    const view = render(
      <FilePreviewPane sessionId="s1" file={file} onBack={() => {}} onRefresh={() => {}} />,
    );

    expect(view.queryByRole("button", { name: "自动换行" })).toBeNull();
    expect(view.container.querySelector('[data-word-wrap="true"]')).toBeNull();
    fireEvent.click(view.getByTitle("更多操作"));
    expect(view.queryByRole("menuitem", { name: /自动换行/ })).toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });
  });

  it("VirtualCodeLines 按作用域与文件记忆并恢复滚动位置，有显式 targetLine 时让位定位", () => {
    const scopeKey = makeCodeReaderScopeKey("hub-1", "s1");
    const lines = Array.from({ length: 120 }, (_, i) => `row ${i + 1}`);
    const emptyMatches = new Set<number>();

    const view = render(
      <VirtualCodeLines
        scopeKey={scopeKey}
        filePath="src/a.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={emptyMatches}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );

    const scroller = view.container.querySelector('[class*="codeWrap"]') as HTMLDivElement;
    expect(scroller).not.toBeNull();
    Object.defineProperty(scroller, "scrollTop", {
      value: 360,
      writable: true,
      configurable: true,
    });
    fireEvent.scroll(scroller);

    // 切换到 b.ts 时刷入 a.ts 的滚动位置
    view.rerender(
      <VirtualCodeLines
        scopeKey={scopeKey}
        filePath="src/b.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={emptyMatches}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    expect(getFileScroll(scopeKey, "src/a.ts")).toBe(360);
    expect(scroller.scrollTop).toBe(0);

    // 切回 a.ts（无 targetLine）自动恢复上次滚动位置
    view.rerender(
      <VirtualCodeLines
        scopeKey={scopeKey}
        filePath="src/a.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={emptyMatches}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    expect(scroller.scrollTop).toBe(360);

    // 存在显式 targetLine 时不强行恢复旧滚动位置
    saveFileScroll(scopeKey, "src/c.ts", 520);
    view.rerender(
      <VirtualCodeLines
        scopeKey={scopeKey}
        filePath="src/c.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        targetLine={10}
        endLine={10}
        matchedLineSet={emptyMatches}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    expect(scroller.scrollTop).toBe(0);
  });

  it("源码视图显示符号大纲按钮，超过阈值展示筛选框，点击符号精准跳行并高亮", async () => {
    const src = [
      "export interface AlphaConfig {",
      "  enabled: boolean;",
      "}",
      "export class BetaService {",
      "  start() {}",
      "}",
      "export function gammaTask() {}",
      "export function deltaTask() {}",
      "export function epsilonTask() {}",
      "export function zetaTask() {}",
      "export function etaTask() {}",
      "export function thetaTask() {}",
    ].join("\n");
    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("src/service.ts", src)}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "符号大纲" }));
    const filterInput = await screen.findByLabelText("筛选符号");
    expect(screen.getByRole("option", { name: /BetaService/ })).toBeTruthy();
    expect(screen.getByText("cls")).toBeTruthy();
    expect(screen.getByText("typ")).toBeTruthy();

    fireEvent.change(filterInput, { target: { value: "theta" } });
    const option = await screen.findByRole("option", { name: /thetaTask/ });
    fireEvent.click(option);

    await waitFor(() => {
      const hit = view.container.querySelector('[data-code-line="12"]');
      expect(hit?.className).toContain("codeLineHit");
    });
  });

  it("选中源码标识符时不弹出全仓引用横条，保持阅读区纯净", () => {
    const lines = ["export function fetchSessions() { return []; }"];
    const emptyMatches = new Set<number>();

    const view = render(
      <VirtualCodeLines
        filePath="src/api.ts"
        lines={lines}
        sourceLength={lines[0]!.length}
        lang="typescript"
        endLine={0}
        matchedLineSet={emptyMatches}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );

    const codeArea = view.container.querySelector('[class*="codeWrap"]') as HTMLDivElement;
    setSelectionText("fetchSessions");
    fireEvent.doubleClick(codeArea);
    fireEvent.mouseUp(codeArea);
    expect(view.queryByRole("region", { name: "标识符引用搜索" })).toBeNull();
    expect(view.queryByText(/全仓引用/)).toBeNull();
  });

  it("在蓝色跳转区间内搜索源码时展示命中行号、用暖琥珀区分当前命中行并词级高亮关键词", async () => {
    const src = [
      "#!/usr/bin/env bash",
      "install_kunlun() {",
      "  # TARGET_HARDWARE is the ARG",
      '  LAUNCH_DIR="/etc/kickStart.d/"',
      '  case "${TARGET_HARDWARE:-}" in',
      "    kunlun) install_kunlun ;;",
      "  esac",
      "}",
      'echo "$TARGET_HARDWARE"',
    ].join("\n");

    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("scripts/install.sh", src)}
        highlightLine={2}
        highlightEndLine={6}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    fireEvent.click(view.getByTitle("文件内搜索"));
    const input = await view.findByLabelText("在文件内查找");
    fireEvent.change(input, { target: { value: "TARGET_HARDWARE" } });

    // 搜索栏明确展示当前命中行号 L3 与进度 1 / 3
    expect(view.getByText("L3")).toBeTruthy();
    expect(view.getByText("1 / 3")).toBeTruthy();

    // 蓝色跳转区间内非命中行保持 codeLineHit；当前搜索命中行 L3 走独立暖琥珀轨（不与蓝色混淆）
    const line2 = view.container.querySelector('[data-code-line="2"]') as HTMLElement;
    const line3 = view.container.querySelector('[data-code-line="3"]') as HTMLElement;
    const line5 = view.container.querySelector('[data-code-line="5"]') as HTMLElement;
    const line9 = view.container.querySelector('[data-code-line="9"]') as HTMLElement;
    expect(line2.className).toContain("codeLineHit");
    expect(line3.getAttribute("data-search-active")).toBe("true");
    expect(line3.className).toContain("codeLineSearchActive");
    expect(line3.className).not.toContain("codeLineHit");

    // 词级 <mark> 高亮：当前命中行用 active，其它命中行（无论在蓝区内或蓝区外）用 match
    const activeMarks = line3.querySelectorAll('mark[data-code-search-hit="active"]');
    expect(activeMarks).toHaveLength(1);
    expect(activeMarks[0]?.textContent).toBe("TARGET_HARDWARE");
    expect(line5.querySelector('mark[data-code-search-hit="match"]')?.textContent).toBe(
      "TARGET_HARDWARE",
    );
    expect(line9.querySelector('mark[data-code-search-hit="match"]')?.textContent).toBe(
      "TARGET_HARDWARE",
    );

    // 按 Enter 跳至下一处命中：更新为 L5 与 2 / 3，高亮同步切换
    fireEvent.keyDown(input, { key: "Enter" });
    expect(view.getByText("L5")).toBeTruthy();
    expect(view.getByText("2 / 3")).toBeTruthy();
    expect(line5.getAttribute("data-search-active")).toBe("true");
    expect(line5.querySelector('mark[data-code-search-hit="active"]')?.textContent).toBe(
      "TARGET_HARDWARE",
    );
    expect(line3.querySelector('mark[data-code-search-hit="match"]')?.textContent).toBe(
      "TARGET_HARDWARE",
    );
  });

  it("FileDiffView 正确透传 split 布局到 DiffLines，且不在正文中冗余绘制第二行开关条", async () => {
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-const a = 1;\n+const a = 2;\n",
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });

    const view = render(
      <FileDiffView sessionId="s1" path="src/a.ts" layout="split" refreshTick={0} />,
    );

    await waitFor(() =>
      expect(view.container.querySelector('[class*="splitColumns"]')).not.toBeNull(),
    );
    expect(view.queryByRole("button", { name: "自动换行" })).toBeNull();
    expect(view.queryByRole("button", { name: "单栏视图" })).toBeNull();
  });

  it("FilePreviewPane 在宽屏 Diff 模式下于更多菜单提供左右对照切换且不提供自动换行", async () => {
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(() => ({
        width: 820,
        height: 600,
        top: 0,
        left: 0,
        right: 820,
        bottom: 600,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }));
    try {
      vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
        diff: "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-const a = 1;\n+const a = 2;\n",
        truncated: false,
        source: "unstaged",
        has_unstaged: true,
        has_staged: false,
      });

      const view = render(
        <FilePreviewPane
          sessionId="s1"
          file={testFile("src/a.ts", "const a = 2;\n", { git_status: "M" })}
          gitStatus="M"
          initialDiff
          onBack={() => {}}
          onRefresh={() => {}}
        />,
      );

      expect(view.queryByRole("button", { name: "自动换行" })).toBeNull();
      expect(view.queryByRole("button", { name: "单栏视图" })).toBeNull();

      fireEvent.click(await view.findByTitle("更多操作"));
      expect(view.queryByRole("menuitem", { name: /自动换行/ })).toBeNull();
      fireEvent.click(view.getByRole("menuitem", { name: "单栏视图" }));
      expect(usePrefs.getState().diffLayout).toBe("unified");
    } finally {
      rectSpy.mockRestore();
    }
  });

  it("桌面端将全屏阅读收进更多菜单消除双放大按钮混淆，双栏模式左侧显示目录树开关", async () => {
    const onToggleTree = vi.fn();
    const onEnterTest = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("src/index.ts", "export const ok = true;\n")}
        embeddedInSplit
        treePinned
        onToggleTree={onToggleTree}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    expect(onEnterTest.queryByTitle("返回文件树")).toBeNull();
    expect(onEnterTest.queryByTitle("全屏阅读")).toBeNull();

    const treeBtn = onEnterTest.getByRole("button", { name: "收起目录树" });
    expect(treeBtn.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(treeBtn);
    expect(onToggleTree).toHaveBeenCalledTimes(1);

    fireEvent.click(onEnterTest.getByTitle("更多操作"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "全屏阅读" }));
    expect(onEnterTest.getByRole("dialog")).toBeTruthy();
    expect(onEnterTest.getByTitle("退出全屏")).toBeTruthy();
  });
});
