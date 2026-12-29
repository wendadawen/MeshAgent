// 文件预览、源码虚拟行、Markdown 搜索高亮与 ImageZoomView 缩放平移回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { syntaxLowlight } from "../src/components/syntax";
import { usePrefs } from "../src/state/prefs";
import * as workspace from "../src/state/workspace";
import { ImageZoomView, clampImagePan, clampImageZoom } from "../src/views/workspace/ImageZoomView";
import { VirtualCodeLines, computeLineWindow } from "../src/views/workspace/VirtualCodeLines";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  fileExt,
  fileName,
  highlightDocumentLines,
  parseDelimited,
  parseDelimitedWithMeta,
} from "../src/views/workspace/filePreviewHelpers";
import {
  MD_SEARCH_ACTIVE_HIGHLIGHT,
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  collectCrossNodeMatches,
} from "../src/views/workspace/markdownHighlight";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile } from "./fixtures/domain";

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  usePrefs.setState({ fontScale: 1 });
});

afterEach(() => {
  clearMarkdownSearchHighlight();
  delete (globalThis as { CSS?: unknown }).CSS;
  delete (globalThis as { Highlight?: unknown }).Highlight;
  cleanup();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("文件预览辅助函数、虚拟代码行与 FilePreviewPane 边界回归", () => {
  it("fileExt/fileName、parseDelimited 与 highlightDocumentLines 超长单行保护", () => {
    expect(fileName("C:\\Users\\dev\\docs\\README.md")).toBe("README.md");
    expect(fileExt("C:\\Users\\dev\\docs\\README.md")).toBe("md");
    expect(fileExt(".json")).toBe("");
    expect(fileExt(".csv")).toBe("");
    expect(fileExt("/repo/.eslintrc.json")).toBe("json");
    expect(fileExt("C:\\repo\\.hidden\\Makefile")).toBe("makefile");

    expect(parseDelimited('item,price\nMonitor 27",300\nKeyboard,100', ",")).toEqual([
      ["item", "price"],
      ['Monitor 27"', "300"],
      ["Keyboard", "100"],
    ]);
    expect(parseDelimited("a,b\r1,2\r3,4", ",")).toEqual([
      ["a", "b"],
      ["1", "2"],
      ["3", "4"],
    ]);

    const longLine = "const x = " + "1+".repeat(60_000) + "0;";
    const highlightSpy = vi.spyOn(syntaxLowlight, "highlight");
    expect(highlightDocumentLines([longLine], "typescript", longLine.length)).toBeNull();
    expect(highlightDocumentLines(["const a = 1;"], "typescript", 200_001)).toBeNull();
    expect(highlightSpy).not.toHaveBeenCalled();
    highlightSpy.mockRestore();

    const csv = ["id,name", ...Array.from({ length: 205 }, (_, i) => `${i},row-${i}`)].join("\n");
    const parsed = parseDelimitedWithMeta(csv, ",");
    expect(parsed.rows.length).toBe(200);
    expect(parsed.truncated).toBe(true);
    render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("data.csv", csv)}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.getByText(/表格仅展示前 200 行/)).toBeTruthy();
  });

  it("处理超限二进制、NUL 兜底、空 CSV、坏 PDF、二进制 SVG 与 NaN highlightEndLine", async () => {
    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={{
          ...testFile("blob.bin", ""),
          binary: true,
          truncated: true,
          mime_type: null,
          size: 25 * 1024 * 1024,
        }}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.getByText(/文件超过 20 MB 预览上限/)).toBeTruthy();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={{ ...testFile("fake.txt", "abc\0def"), binary: false, size: 7 }}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.getByText(/二进制文件/)).toBeTruthy();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("empty.csv", "")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.queryByRole("button", { name: "源码" })).toBeNull();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("icon.svg", "", {
          binary: true,
          mime_type: "image/svg+xml",
          data_base64: btoa("<svg xmlns='http://www.w3.org/2000/svg'></svg>"),
        })}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.queryByRole("button", { name: "源码" })).toBeNull();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("bad.pdf", "", {
          binary: true,
          mime_type: "application/pdf",
          data_base64: "!!!invalid!!!",
        })}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    await waitFor(() => expect(screen.getByText(/PDF 文件数据无效/)).toBeTruthy());

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("a.ts", "line1\nline2\nline3")}
        highlightLine={2}
        highlightEndLine={Number.NaN}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.container.querySelector('[data-code-line="2"]')?.className).toContain(
      "codeLineHit",
    );
  });

  it("Markdown 搜索态对称、切文件重置搜索与 prettyJson、非法 JSON 自动复位且 jumpTick 关闭搜索并稳留视图", async () => {
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "--- a/doc.md\n+++ b/doc.md\n@@ -1 +1 @@\n-old\n+new\n",
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });
    const mdFile = testFile("doc.md", "# Hello\nworld\nline3");
    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={mdFile}
        gitStatus="M"
        jumpTick={1}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    fireEvent.click(screen.getByTitle("文件内搜索"));
    fireEvent.change(screen.getByPlaceholderText("在文件内查找…"), { target: { value: "world" } });

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "源码" }));
    expect((screen.getByPlaceholderText("在文件内查找…") as HTMLInputElement).value).toBe("world");
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "预览" }));
    expect((screen.getByPlaceholderText("在文件内查找…") as HTMLInputElement).value).toBe("world");

    // jumpTick 跳转关闭已打开搜索条，随后切换 Diff 与预览不弹回源码
    await act(async () => {
      view.rerender(
        <FilePreviewPane
          sessionId="s1"
          file={mdFile}
          gitStatus="M"
          highlightLine={2}
          jumpTick={2}
          onBack={() => {}}
          onRefresh={() => {}}
        />,
      );
    });
    expect(screen.queryByPlaceholderText("在文件内查找…")).toBeNull();
    expect(screen.queryByRole("heading", { name: "Hello" })).toBeNull();

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "查看 Diff" }));
    await waitFor(() => expect(view.container.textContent).toContain("+new"));

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "预览" }));
    expect(screen.getByRole("heading", { name: "Hello" })).toBeTruthy();

    // 切文件重置搜索，且非法 JSON 自动复位 prettyJson 并在恢复后可重新格式化
    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", '{"a":1}')}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "格式化" }));
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.getByRole("menuitem", { name: "原文" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", "{broken")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    await waitFor(() =>
      expect((screen.getByRole("menuitem", { name: "格式化" }) as HTMLButtonElement).disabled).toBe(
        true,
      ),
    );
    fireEvent.keyDown(window, { key: "Escape" });

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", '{"a":2}')}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    expect((screen.getByRole("menuitem", { name: "格式化" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
  });

  it("全屏更多菜单键盘导航、阻断 Mod+F、刷新归焦与精简项；VirtualCodeLines 防 NaN/负行号并重测 fontScale", async () => {
    const onRefresh = vi.fn();
    const preview = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("src/main.ts", "export const a = 1;")}
        onBack={() => {}}
        onRefresh={onRefresh}
      />,
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "全屏阅读" }));
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).not.toBeNull();

    const moreBtn = screen.getByTitle("更多操作");
    fireEvent.click(moreBtn);
    expect(screen.queryByRole("menuitem", { name: "插入路径到输入框" })).toBeNull();
    expect(screen.getByRole("menuitem", { name: "复制路径" })).toBeTruthy();

    const menu = await screen.findByRole("menu", { name: "文件操作" });
    const items = Array.from(
      menu.querySelectorAll<HTMLElement>('[role^="menuitem"]:not(:disabled)'),
    );
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.keyDown(menu, { key: "End" });
    expect(document.activeElement).toBe(items[items.length - 1]);
    fireEvent.keyDown(menu, { key: "Home" });
    expect(document.activeElement).toBe(items[0]);

    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(screen.queryByPlaceholderText("在文件内查找…")).toBeNull();

    fireEvent.click(screen.getByText("刷新"));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(document.activeElement).toBe(moreBtn));

    fireEvent.click(screen.getByTitle("退出全屏"));
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
    preview.unmount();

    // computeLineWindow 与 VirtualCodeLines 边界
    const shrunk = computeLineWindow(300, 99999, 400, 20);
    expect(shrunk.start).toBeLessThanOrEqual(shrunk.end);
    expect(shrunk.end).toBe(299);
    const nanWin = computeLineWindow(500, Number.NaN, Number.NaN, Number.NaN);
    expect(nanWin.start).toBe(0);
    expect(nanWin.end).toBeGreaterThanOrEqual(0);

    const { container } = render(
      <VirtualCodeLines
        sessionId="s1"
        filePath="a.ts"
        lines={["a", "b", "c"]}
        sourceLength={6}
        lang="typescript"
        targetLine={-5}
        endLine={2}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey=""
      />,
    );
    expect(container.querySelectorAll('[class*="codeLineHit"]').length).toBe(0);
    expect(screen.queryByRole("button", { name: /选择第 1 行/ })).toBeNull();

    const firstLine = container.querySelector("[data-code-line]") as HTMLElement;
    const rectSpy = vi
      .spyOn(firstLine, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 100, 28));
    const wrap = container.querySelector('[class*="codeWrap"]') as HTMLDivElement;
    Object.defineProperty(wrap, "clientHeight", { value: 200, configurable: true });
    act(() => usePrefs.setState({ fontScale: 1.35 }));
    expect(rectSpy).toHaveBeenCalled();
  });
});

describe("Markdown 搜索高亮与 ImageZoomView 缩放平移回归", () => {
  it("prefers-reduced-motion 使用 auto 滚动，且处理 U+0130 (İ) 跨节点不越界", () => {
    vi.stubGlobal("matchMedia", (q: string) => ({
      matches: q.includes("prefers-reduced-motion: reduce"),
      media: q,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    const root1 = document.createElement("div");
    const p = document.createElement("p");
    p.textContent = "hello world";
    const scrollSpy = vi.fn();
    p.scrollIntoView = scrollSpy;
    root1.appendChild(p);
    document.body.appendChild(root1);
    applyMarkdownSearchHighlight(root1, "world", 0);
    expect(scrollSpy).toHaveBeenCalledWith({ block: "center", behavior: "auto" });
    root1.remove();

    const map = new Map<string, unknown>();
    class FakeHighlight {
      ranges: AbstractRange[];
      constructor(...ranges: AbstractRange[]) {
        this.ranges = ranges;
      }
    }
    (globalThis as { CSS?: unknown }).CSS = { highlights: map };
    (globalThis as { Highlight?: unknown }).Highlight = FakeHighlight;

    const root2 = document.createElement("div");
    root2.innerHTML = "<p>İstanbul</p><p>hello</p>";
    const res = applyMarkdownSearchHighlight(root2, "İstanbul", 0, { scroll: false });
    expect(res.mode).toBe("css-highlight");
    expect(res.total).toBe(1);
    const activeRanges = (map.get(MD_SEARCH_ACTIVE_HIGHLIGHT) as FakeHighlight).ranges;
    expect(activeRanges[0]?.startOffset).toBe(0);
    expect(activeRanges[0]?.endOffset).toBe(8);
    expect(collectCrossNodeMatches(root2, "stanbul")[0]).toMatchObject({
      startOffset: 1,
      endOffset: 8,
    });
    expect(collectCrossNodeMatches(root2, "hello")[0]).toMatchObject({
      startOffset: 0,
      endOffset: 5,
    });
  });

  it("ImageZoomView 钳制非有限值与 -0、支持键盘与连发滚轮、原寸边缘拖拽及错误态禁用缩放", () => {
    expect(clampImageZoom(Number.POSITIVE_INFINITY)).toBe(5);
    expect(clampImageZoom(Number.NEGATIVE_INFINITY)).toBe(0.25);
    expect(clampImageZoom(Number.NaN)).toBe(1);
    const zeroPan = clampImagePan(
      { x: 0, y: 0 },
      1,
      { width: 400, height: 300 },
      { width: 200, height: 100 },
    );
    expect(Object.is(zeroPan.x, -0)).toBe(false);
    expect(Object.is(zeroPan.y, -0)).toBe(false);
    expect(
      clampImagePan(
        { x: Number.NaN, y: Number.POSITIVE_INFINITY },
        2,
        { width: 100, height: 100 },
        { width: 200, height: 200 },
      ),
    ).toEqual({ x: 0, y: 150 });
    expect(
      clampImagePan(
        { x: 2500, y: -2000 },
        1,
        { width: 600, height: 400 },
        { width: 4000, height: 3000 },
      ),
    ).toEqual({ x: 1700, y: -1300 });

    const view = render(<ImageZoomView src="data:image/png;base64,AA==" alt="big" meta="PNG" />);
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    const img = view.container.querySelector("img") as HTMLImageElement;

    // 键盘缩放与横向滚轮忽略
    fireEvent.wheel(stage, { ctrlKey: true, deltaX: 40, deltaY: 0 });
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
    fireEvent.keyDown(stage, { key: "+" });
    expect(stage.getAttribute("data-zoom-percent")).toBe("125");
    expect(view.getByRole("button", { name: "适应" }).getAttribute("aria-pressed")).toBe("false");
    fireEvent.keyDown(stage, { key: "-" });
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
    fireEvent.keyDown(stage, { key: "+" });
    fireEvent.keyDown(stage, { key: "0" });
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");

    // 连续 Ctrl+wheel 累乘不丢步
    act(() => {
      for (let i = 0; i < 4; i += 1) {
        fireEvent.wheel(stage, { deltaY: -100, ctrlKey: true });
      }
    });
    expect(Number(stage.getAttribute("data-zoom-percent"))).toBeGreaterThanOrEqual(150);

    // 100% 实际尺寸下允许拖到大图真实边缘
    vi.spyOn(stage, "clientWidth", "get").mockReturnValue(600);
    vi.spyOn(stage, "clientHeight", "get").mockReturnValue(400);
    Object.defineProperty(img, "naturalWidth", { value: 4000, configurable: true });
    Object.defineProperty(img, "naturalHeight", { value: 3000, configurable: true });
    fireEvent.click(screen.getByRole("button", { name: "原寸", pressed: false }));
    expect(stage.getAttribute("data-zoom-mode")).toBe("actual");
    fireEvent.pointerDown(stage, { pointerId: 1, button: 0, clientX: 0, clientY: 0 });
    fireEvent.pointerMove(stage, { pointerId: 1, button: 0, clientX: -1650, clientY: 1250 });
    fireEvent.pointerUp(stage, { pointerId: 1, button: 0, clientX: -1650, clientY: 1250 });
    expect(img.style.transform).toContain("translate3d(-1650px, 1250px, 0");
    expect(img.style.transform).toContain("scale(1)");

    // 图片加载错误态显示提示并禁用双击、捏合与缩放按钮
    fireEvent.click(view.getByRole("button", { name: "适应" }));
    fireEvent.pointerDown(stage, { pointerId: 1, button: 0, clientX: 0, clientY: 0 });
    fireEvent.pointerDown(stage, { pointerId: 2, button: 0, clientX: 10, clientY: 0 });
    fireEvent.error(img);
    expect(view.getByRole("alert").textContent).toContain("图片加载失败");
    expect((view.getByRole("button", { name: "放大图片" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    fireEvent.pointerMove(stage, { pointerId: 2, clientX: 100, clientY: 0 });
    fireEvent.doubleClick(stage);
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
  });
});
