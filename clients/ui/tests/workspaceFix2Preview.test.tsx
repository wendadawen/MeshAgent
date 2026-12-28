import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import { dispatchBack } from "../src/state/back";
import { usePrefs } from "../src/state/prefs";
import { clearReviewAnnotations } from "../src/state/reviewAnnotations";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  highlightDocumentLines,
  parseDelimitedWithMeta,
} from "../src/views/workspace/filePreviewHelpers";
import { applyMarkdownSearchHighlight } from "../src/views/workspace/markdownHighlight";
import { usePdfNavigation } from "../src/views/workspace/usePdfNavigation";
import { VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile } from "./fixtures/domain";

beforeEach(() => {
  resetMeshState({ connection: testConnectedState("hub", "Hub") });
  clearReviewAnnotations("s1");
  usePrefs.setState({ fontScale: 1 });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("workspace 文件预览、搜索与 PDF 导航修复回归 (fix2)", () => {
  it("V50-342: highlightDocumentLines 拦截超长单行避免同步阻塞", () => {
    const longLine = "const x = " + "1+".repeat(60_000) + "0;";
    const start = performance.now();
    const res = highlightDocumentLines([longLine], "typescript", longLine.length);
    const elapsed = performance.now() - start;
    expect(res).toBeNull();
    expect(elapsed).toBeLessThan(200);
  });

  it("V50-607: parseDelimitedWithMeta 在超过 200 行时标记 truncated 并在表格视图提示", () => {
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

  it("V50-600/V50-606: 未知 MIME 且截断的二进制文件展示 20 MB 上限提示；含 NUL 字节兜底识别为二进制", () => {
    const { rerender } = render(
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

    rerender(
      <FilePreviewPane
        sessionId="s1"
        file={{
          ...testFile("fake.txt", "abc\0def"),
          binary: false,
          truncated: false,
          mime_type: null,
          size: 7,
        }}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.getByText(/二进制文件/)).toBeTruthy();
  });

  it("V50-601: highlightEndLine 为 NaN 时仍保留 targetLine 高亮", () => {
    const { container } = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("a.ts", "line1\nline2\nline3")}
        highlightLine={2}
        highlightEndLine={Number.NaN}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    const line2 = container.querySelector('[data-code-line="2"]');
    expect(line2?.className).toContain("codeLineHit");
  });

  it("V50-604/V50-605/V50-608: Markdown 预览与源码搜索态对称、切文件重置搜索与 prettyJson、非法 JSON 自动复位", async () => {
    const { rerender } = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("doc.md", "# Hello\nworld")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    fireEvent.click(screen.getByTitle("文件内搜索"));
    const input = screen.getByPlaceholderText("在文件内查找…") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "world" } });

    // 预览 -> 源码 -> 预览 均保留搜索
    fireEvent.click(screen.getByRole("button", { name: "源码" }));
    expect((screen.getByPlaceholderText("在文件内查找…") as HTMLInputElement).value).toBe("world");
    fireEvent.click(screen.getByRole("button", { name: "预览" }));
    expect((screen.getByPlaceholderText("在文件内查找…") as HTMLInputElement).value).toBe("world");

    // 切换 file.path 重置搜索态
    rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", '{"a":1}')}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    await waitFor(() => expect(screen.queryByPlaceholderText("在文件内查找…")).toBeNull());

    // 开启 JSON 格式化 -> 内容变非法 -> 修复为合法 JSON，保持原文态而不静默跳回格式化
    fireEvent.click(screen.getByRole("button", { name: "格式化" }));
    expect(screen.getByRole("button", { name: "原文" })).toBeTruthy();

    rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", "{broken")}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    await waitFor(() => {
      const btn = screen.getByRole("button", { name: "格式化" }) as HTMLButtonElement;
      expect(btn.disabled).toBe(true);
    });

    rerender(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("cfg.json", '{"a":2}')}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(screen.getByRole("button", { name: "格式化" })).toBeTruthy();
  });

  it("V50-281/V50-672/V50-671: 更多菜单键盘导航、刷新归还焦点、打开菜单时阻断 Mod+F", async () => {
    const onRefresh = vi.fn();
    render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("a.ts", "export const a = 1;")}
        onBack={() => {}}
        onRefresh={onRefresh}
      />,
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "全屏阅读" }));
    const moreBtn = screen.getByTitle("更多操作");
    fireEvent.click(moreBtn);

    const menu = await screen.findByRole("menu", { name: "文件操作" });
    const items = Array.from(
      menu.querySelectorAll<HTMLElement>('[role^="menuitem"]:not(:disabled)'),
    );
    expect(items.length).toBeGreaterThanOrEqual(2);
    expect(document.activeElement).toBe(items[0]);

    fireEvent.keyDown(menu, { key: "ArrowDown" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.keyDown(menu, { key: "End" });
    expect(document.activeElement).toBe(items[items.length - 1]);
    fireEvent.keyDown(menu, { key: "Home" });
    expect(document.activeElement).toBe(items[0]);

    // 菜单打开时按 Mod+F 不应穿透打开搜索条
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(screen.queryByPlaceholderText("在文件内查找…")).toBeNull();

    // 点击「刷新」关闭菜单后焦点归还至「更多操作」按钮，而非掉到 body
    fireEvent.click(screen.getByText("刷新"));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(document.activeElement).toBe(moreBtn));
  });

  it("V50-438/S2-88: 同行数刷新清空选区、空文件禁用选择第 1 行、fontScale 变更重测行高", () => {
    const empty = render(
      <VirtualCodeLines
        sessionId="s1"
        filePath="empty.ts"
        lines={[""]}
        sourceLength={0}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey=""
      />,
    );
    expect(empty.queryByRole("button", { name: /选择第 1 行/ })).toBeNull();
    empty.unmount();

    const { rerender, container } = render(
      <VirtualCodeLines
        sessionId="s1"
        filePath="a.ts"
        lines={["a", "b"]}
        sourceLength={3}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey=""
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "选择第 1 行" }));
    expect(container.querySelector('[data-selected="true"]')).toBeTruthy();

    // 同行数内容变更 -> 选区清空
    rerender(
      <VirtualCodeLines
        sessionId="s1"
        filePath="a.ts"
        lines={["c", "d"]}
        sourceLength={3}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey=""
      />,
    );
    expect(container.querySelector('[data-selected="true"]')).toBeNull();

    // fontScale 变化时应重新测量行高
    const firstLine = container.querySelector("[data-code-line]") as HTMLElement;
    const rectSpy = vi.spyOn(firstLine, "getBoundingClientRect").mockReturnValue({
      height: 28,
      width: 100,
      top: 0,
      left: 0,
      right: 100,
      bottom: 28,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const wrap = container.querySelector('[class*="codeWrap"]') as HTMLDivElement;
    Object.defineProperty(wrap, "clientHeight", { value: 200, configurable: true });
    act(() => {
      usePrefs.setState({ fontScale: 1.35 });
    });
    expect(rectSpy).toHaveBeenCalled();
  });

  it("V50-493: prefers-reduced-motion 为 reduce 时 Markdown 搜索滚动使用 auto", () => {
    vi.stubGlobal("matchMedia", (q: string) => ({
      matches: q.includes("prefers-reduced-motion: reduce"),
      media: q,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    const root = document.createElement("div");
    const p = document.createElement("p");
    p.textContent = "hello world";
    const scrollSpy = vi.fn();
    p.scrollIntoView = scrollSpy;
    root.appendChild(p);
    document.body.appendChild(root);

    applyMarkdownSearchHighlight(root, "world", 0);
    expect(scrollSpy).toHaveBeenCalledWith({ block: "center", behavior: "auto" });
    root.remove();
  });

  it("V50-205/V50-599/V50-338: PDF 空白压缩高亮、搜索完成不打断手动翻页、全屏下返回先关 PDF 搜索", async () => {
    vi.useFakeTimers();
    const host = document.createElement("div");
    host.setAttribute("data-fullscreen-overlay", "true");
    host.setAttribute("role", "dialog");
    const textLayer = document.createElement("div");
    const span = document.createElement("span");
    span.textContent = "foo bar";
    textLayer.appendChild(span);
    host.appendChild(textLayer);
    document.body.appendChild(host);

    const mockPdf = {
      numPages: 2,
      getPage: async (p: number) => ({
        getTextContent: async () => ({
          items: [{ str: p === 1 ? "foo bar" : "other" }],
        }),
        cleanup: () => {},
      }),
    } as unknown as PDFDocumentProxy;

    const pdfRef = { current: mockPdf };
    const textLayerRef = { current: textLayer };
    const currentPageRef = { current: 1 };
    const onSelectPage = vi.fn();
    const onJumpPage = vi.fn();
    const { result } = renderHook(() =>
      usePdfNavigation({
        pdf: mockPdf,
        pdfRef,
        page: 1,
        currentPageRef,
        active: true,
        rendering: false,
        textLayerTick: 1,
        textLayerRef,
        onSelectPage,
        onJumpPage,
      }),
    );

    act(() => {
      result.current.setSearchOpen(true);
      result.current.setSearchQuery("foo   bar");
    });
    // 搜索进行期间用户手动翻到第 2 页
    currentPageRef.current = 2;
    await act(async () => {
      vi.advanceTimersByTime(200);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.searchHits.length).toBe(1);
    expect(onJumpPage).not.toHaveBeenCalled();
    expect(span.className.length).toBeGreaterThan(0);

    // 全屏内按下返回优先关闭 PDF 搜索
    act(() => {
      const handled = dispatchBack();
      expect(handled).toBe(true);
    });
    expect(result.current.searchOpen).toBe(false);
    host.remove();
  });
});
