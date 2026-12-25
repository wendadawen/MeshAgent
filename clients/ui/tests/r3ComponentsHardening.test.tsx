// R3-H 终审回归测试：SVG 命名空间与未闭合 CSS 封堵、暗色对比度、多文件虚拟化前缀和、抽屉不弹键盘/StrictMode 焦点、中键拦截、引用块公式、锁异常捕获与扫码重试。

import { StrictMode } from "react";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffLines } from "../src/components/DiffLines";
import { Markdown } from "../src/components/Markdown";
import { hasCrossBlockDefinitions } from "../src/components/markdownBlocks";
import { MermaidBlock } from "../src/components/MermaidBlock";
import { fixMermaidDarkContrast, svgElementToDataUrl } from "../src/components/mermaidContrast";
import { Dialog, Popover } from "../src/components/overlays";
import { QrScanner } from "../src/components/QrScanner";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { useHubActionLock } from "../src/views/hooks";

const SVG_NS = "http://www.w3.org/2000/svg";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(
    async () => ({ svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>ok</text></svg>' }),
  ),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
  mermaidMock.initialize.mockReset();
  mermaidMock.render.mockReset();
  mermaidMock.render.mockImplementation(async () => ({
    svg: '<svg xmlns="http://www.w3.org/2000/svg"><text>ok</text></svg>',
  }));
  vi.restoreAllMocks();
});

describe("R3-H P0 & P2: MermaidBlock 命名空间、未闭合 CSS、注释、xlink:show、@keyframes 与 @media 深度", () => {
  it("移除非 SVG 命名空间节点并阻断未闭合 url(、内联 style 注释、xlink:show、@keyframes 与超深 @media", async () => {
    const deepMedia =
      "@media all{@media all{@media all{@media all{@media all{.too-deep{fill:red}}}}}}";
    const css = [
      `@keyframes spin { from { opacity: 0 } to { opacity: 1 } }`,
      `.unclosed-url { background: url(https://evil.example/unclosed }`,
      `${deepMedia}`,
      `@media screen { .ok-rule { fill: blue } }`,
    ].join("\n");
    const svgMarkup = [
      `<svg id="mmd-r3" xmlns="${SVG_NS}" xmlns:xlink="http://www.w3.org/1999/xlink">`,
      `<style><![CDATA[${css}]]></style>`,
      `<link xmlns="http://www.w3.org/1999/xhtml" rel="stylesheet" href="https://evil.example/x.css" />`,
      `<img xmlns="http://www.w3.org/1999/xhtml" src="https://evil.example/p.png" />`,
      `<rect id="r1" fill="url(https://evil.example/no-close" style="background:image-/*x*/set('https://evil.example/a.png' 1x)" />`,
      `<rect id="r2" style="color:green;background:url(/* */https://evil.example/b.png)" />`,
      `<a xlink:href="https://docs.example.com" xlink:show="new"><text>安全节点</text></a>`,
      `</svg>`,
    ].join("");
    mermaidMock.render.mockResolvedValue({ svg: svgMarkup });

    const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
    await screen.findByText("安全节点");

    expect(container.querySelector("link")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("fill")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("style")).toBeNull();
    expect(container.querySelector("#r2")?.getAttribute("style")).not.toContain("evil.example");
    const anchor = container.querySelector("#mmd-r3 a")!;
    expect(anchor.getAttribute("xlink:show")).toBeNull();
    expect(anchor.getAttributeNS("http://www.w3.org/1999/xlink", "show")).toBeNull();

    const styleText = container.querySelector("#mmd-r3 style")?.textContent ?? "";
    expect(styleText).not.toContain("@keyframes");
    expect(styleText).not.toContain("evil.example");
    expect(styleText).not.toContain(".too-deep");
    expect(styleText).toContain("#mmd-r3 .ok-rule");
  });

  it("非 SVG 命名空间根节点被拒绝并回落源码展示", async () => {
    mermaidMock.render.mockResolvedValue({
      svg: '<svg xmlns="http://www.w3.org/1999/xhtml"><text>bad</text></svg>',
    });
    render(<MermaidBlock code="graph TD; X-->Y;" />);
    await screen.findByText("语法待完善 · 已显示源码");
  });
});

describe("R3-H P1: mermaidContrast、DiffLines、Popover/FocusTrap、SafeLink 与 P2 细节", () => {
  it("mermaidContrast 取最后一条声明并剥离 !important，始终写 !important 内联样式，导出覆写 height=100%", () => {
    const doc = new DOMParser().parseFromString(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 240 120" width="100%" height="100%">` +
        `<g><rect style="fill:#111111; fill: #fef08a !important"/><text>无内联样式文字</text></g>` +
        `</svg>`,
      "image/svg+xml",
    );
    const svg = doc.documentElement;
    fixMermaidDarkContrast(svg);
    const text = svg.querySelector("text")!;
    expect(text.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(text.getAttribute("style")).toContain("fill:rgb(24, 24, 27) !important");

    const xml = atob(svgElementToDataUrl(svg).replace("data:image/svg+xml;base64,", ""));
    expect(xml).toContain('width="240"');
    expect(xml).toContain('height="120"');
  });

  it("DiffLines 多文件虚拟化写入 --diff-header-h、按前缀和定位，折叠跨 200 行阈值保持统一容器不突变", () => {
    const makeBlock = (name: string, n: number) =>
      [
        `diff --git a/${name} b/${name}`,
        `--- a/${name}`,
        `+++ b/${name}`,
        `@@ -1,1 +1,${n} @@`,
        ...Array.from({ length: n }, (_, i) => `+${name}-line-${i}`),
      ].join("\n");
    const diff = `${makeBlock("a.ts", 130)}\n${makeBlock("b.ts", 130)}`;
    const { container } = render(<DiffLines diff={diff} />);
    const pre = container.querySelector("pre") as HTMLElement;
    expect(pre.style.getPropertyValue("--diff-header-h")).toBe("32px");
    expect(pre.querySelectorAll("section")).toHaveLength(1);

    // 折叠 a.ts 使活跃行从 264 降到 133（跨越 200 阈值），容器仍保持单 section 无结构突变
    fireEvent.click(screen.getByRole("button", { name: "a.ts" }));
    expect(pre.querySelectorAll("section")).toHaveLength(1);
    expect(pre.querySelector('[data-diff-file="a.ts"]')).not.toBeNull();
    expect(pre.querySelector('[data-diff-file="b.ts"]')).not.toBeNull();
  });

  it("移动端 Popover 抽屉关闭不回焦先前失焦的 textarea，StrictMode 下 Dialog 保留 autoFocus 并在卸载后归还焦点", () => {
    const origMatchMedia = window.matchMedia;
    window.matchMedia = vi.fn().mockImplementation((query: string) => ({
      matches: query.includes("959px"),
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    }));
    const ta = document.createElement("textarea");
    const trigger = document.createElement("button");
    document.body.append(ta, trigger);
    try {
      ta.focus();
      expect(document.activeElement).toBe(ta);
      const pop = render(
        <Popover placement="above-start" mobileSheet sheetTitle="菜单" onDismiss={() => {}}>
          <button type="button">选项</button>
        </Popover>,
      );
      expect(document.activeElement).not.toBe(ta);
      pop.unmount();
      expect(document.activeElement).not.toBe(ta);

      trigger.focus();
      const dlg = render(
        <StrictMode>
          <Dialog title="严格模式聚焦" onClose={() => {}}>
            <input autoFocus aria-label="严格输入" />
          </Dialog>
        </StrictMode>,
      );
      expect(document.activeElement).toBe(screen.getByLabelText("严格输入"));
      dlg.unmount();
      expect(document.activeElement).toBe(trigger);
    } finally {
      ta.remove();
      trigger.remove();
      window.matchMedia = origMatchMedia;
    }
  });

  it("Markdown SafeLink 中键 auxclick 拦截并转交 onOpenLink，阻断不安全链接", () => {
    const opened: string[] = [];
    render(
      <Markdown
        text={'[文档](https://example.com/a)\n\n<a href="custom://evil/run">危险</a>'}
        onOpenLink={(u) => opened.push(u)}
      />,
    );
    const safeLink = screen.getByText("文档");
    const auxEv = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 1 });
    safeLink.dispatchEvent(auxEv);
    expect(auxEv.defaultPrevented).toBe(true);
    expect(opened).toEqual(["https://example.com/a"]);

    const badLink = screen.getByText("危险");
    const badAux = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 1 });
    badLink.dispatchEvent(badAux);
    expect(badAux.defaultPrevented).toBe(true);
    expect(opened).toEqual(["https://example.com/a"]);
  });

  it("引用块内行内 \\[...\\] 升格块公式保留前导引用前缀，多行 CommonMark 引用定义被识别", () => {
    const out = normalizeMathDelimiters("> [!NOTE]\n> 公式为 \\[E = mc^2\\] 结束");
    expect(out).toBe("> [!NOTE]\n> 公式为 \n> $$\n> E = mc^2\n> $$\n>  结束");
    expect(hasCrossBlockDefinitions("[doc]:\n  https://example.org/docs")).toBe(true);
  });

  it("useHubActionLock 捕获任务异常并交由 onError 处理，不产生未捕获拒绝且正确释放锁", async () => {
    const onError = vi.fn();
    const { result } = renderHook(() => useHubActionLock<"save">(onError));
    await act(async () => {
      await result.current.run("save", () => Promise.reject(new Error("boom")));
    });
    expect(onError).toHaveBeenCalledTimes(1);
    expect(result.current.busy).toBe(false);
  });

  it("QrScanner 权限被拒后支持点击重试按钮重新请求相机", async () => {
    const stopTrack = vi.fn();
    const fakeStream = { getTracks: () => [{ stop: stopTrack }] } as unknown as MediaStream;
    const origMediaDevices = navigator.mediaDevices;
    const getUserMedia = vi.fn(async () => fakeStream);
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia },
      configurable: true,
    });
    const playSpy = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
    const prepare = vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(true);

    try {
      const { unmount } = render(
        <QrScanner prepareCamera={prepare} onScanned={() => {}} onClose={() => {}} />,
      );
      await screen.findByText(/未授予相机权限/);
      fireEvent.click(screen.getByRole("button", { name: "重试" }));
      await waitFor(() => expect(getUserMedia).toHaveBeenCalledTimes(1));
      expect(prepare).toHaveBeenCalledTimes(2);
      unmount();
    } finally {
      playSpy.mockRestore();
      Object.defineProperty(navigator, "mediaDevices", {
        value: origMediaDevices,
        configurable: true,
      });
    }
  });
});
