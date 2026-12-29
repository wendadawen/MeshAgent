// Mermaid 安全清洗/对比度/渲染队列与 Diff 解析/选行/虚拟化回归测试。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffFileSection, DiffRow, isLineSelected } from "../src/components/DiffFileSection";
import { DiffLines } from "../src/components/DiffLines";
import { parseDiffGitHeader, parseUnifiedDiff } from "../src/components/diffParser";
import {
  cleanCssDeclarations,
  MermaidBlock,
  sanitizeSvgStyle,
} from "../src/components/MermaidBlock";
import {
  fixMermaidContrast,
  fixMermaidDarkContrast,
  parseCssColor,
  svgElementToDataUrl,
} from "../src/components/mermaidContrast";
import { isSafeSvgHref } from "../src/components/mermaidSanitize";
import { computeLineIndents, detectIndentStep } from "../src/components/syntaxEnhance";

const SVG_NS = "http://www.w3.org/2000/svg";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(
    async () => ({ svg: `<svg xmlns="${SVG_NS}"><text>ok</text></svg>` }),
  ),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
  mermaidMock.initialize.mockReset();
  mermaidMock.render.mockReset();
  mermaidMock.render.mockImplementation(async () => ({
    svg: `<svg xmlns="${SVG_NS}"><text>ok</text></svg>`,
  }));
  delete document.documentElement.dataset.theme;
  vi.restoreAllMocks();
});

describe("Mermaid 安全清洗、命名空间与渲染队列回归", () => {
  it("阻断 UI 覆盖属性、:has()、-moz-element()、SMIL discard、非 SVG 节点、@keyframes、超深 @media 与 xlink:show", async () => {
    const cleaned = cleanCssDeclarations(
      "fill:#10b981;position:fixed;inset:0;z-index:9999;top:0;left:0;all:unset;background:-moz-element(#x)",
    );
    expect(cleaned).toBe("fill:#10b981");

    const css = sanitizeSvgStyle(
      "svg:has(+ div){display:none}.ok{fill:#22c55e;position:fixed;inset:0}",
      "mmd-safe",
    );
    expect(css).not.toContain(":has");
    expect(css).not.toContain("display:none");
    expect(css).not.toContain("position");
    expect(css).toContain("#mmd-safe .ok{fill:#22c55e}");

    const deepMedia =
      "@media all{@media all{@media all{@media all{@media all{.too-deep{fill:red}}}}}}";
    const complexCss = [
      `@keyframes spin { from { opacity: 0 } to { opacity: 1 } }`,
      `.unclosed-url { background: url(https://evil.example/unclosed }`,
      `svg { display: none; }`,
      deepMedia,
      `@media screen { .ok-rule { fill: blue } }`,
    ].join("\n");
    const svgMarkup = [
      `<svg id="app" xmlns="${SVG_NS}" xmlns:xlink="http://www.w3.org/1999/xlink">`,
      `<style><![CDATA[${complexCss}]]></style>`,
      `<discard begin="1s"/>`,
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

    const svg = container.querySelector('[class*="canvas"] svg');
    expect(svg?.getAttribute("id")).toMatch(/^mmd-/);
    expect(svg?.getAttribute("id")).not.toBe("app");
    expect(container.querySelector("discard")).toBeNull();
    expect(container.querySelector("link")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("fill")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("style")).toBeNull();
    expect(container.querySelector("#r2")?.getAttribute("style")).not.toContain("evil.example");
    const anchor = container.querySelector("a")!;
    expect(anchor.getAttribute("xlink:show")).toBeNull();
    expect(anchor.getAttributeNS("http://www.w3.org/1999/xlink", "show")).toBeNull();

    const styleText = container.querySelector("style")?.textContent ?? "";
    expect(styleText).not.toContain("#app");
    expect(styleText).not.toContain("@keyframes");
    expect(styleText).not.toContain("evil.example");
    expect(styleText).not.toContain(".too-deep");
    expect(styleText).toContain(".ok-rule");
  });

  it("非 SVG 根节点回落源码展示；isSafeSvgHref 阻断凭证 URL 与 BiDi 控制字符", async () => {
    expect(isSafeSvgHref("https://example.com/docs")).toBe(true);
    expect(isSafeSvgHref("#node-1")).toBe(true);
    expect(isSafeSvgHref("https://user:pass@evil.example/phish")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u202Egpj.exe")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u061Ctest")).toBe(false);
    expect(isSafeSvgHref("javascript:alert(1)")).toBe(false);

    mermaidMock.render.mockResolvedValue({
      svg: '<svg xmlns="http://www.w3.org/1999/xhtml"><text>bad</text></svg>',
    });
    render(<MermaidBlock code="graph TD; X-->Y;" />);
    await screen.findByText("语法待完善 · 已显示源码");
  });

  it("挂起渲染卸载后清理 sandbox 并于 4s 宽限期满后释放串行队列；宽幅 viewBox 保留固有宽度并钳制导出尺寸", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      mermaidMock.render.mockImplementation(async (_id, text) => {
        calls += 1;
        if (text.includes("HANG")) return new Promise<{ svg: string }>(() => {});
        return {
          svg: `<svg xmlns="${SVG_NS}" width="100%" style="max-width: 1200px;" viewBox="0 0 1200 400"><text>SECOND_OK</text></svg>`,
        };
      });
      const flush = async (ticks = 12) => {
        for (let i = 0; i < ticks; i += 1) await Promise.resolve();
      };

      const first = render(<MermaidBlock code="graph TD; HANG-->B;" />);
      await act(flush);
      expect(calls).toBe(1);
      expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]')).toHaveLength(1);

      first.unmount();
      await act(flush);
      expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]')).toHaveLength(0);

      const { container } = render(<MermaidBlock code="graph LR; OK-->B;" />);
      await act(flush);
      // 4s 宽限期内队列保持锁定，不被卸载后的挂起 render 并发抢跑。
      expect(calls).toBe(1);
      expect(screen.queryByText("SECOND_OK")).toBeNull();

      await act(async () => {
        vi.advanceTimersByTime(3_999);
        await flush();
      });
      expect(calls).toBe(1);

      await act(async () => {
        vi.advanceTimersByTime(1);
        await flush();
      });
      expect(calls).toBe(2);
      expect(screen.getByText("SECOND_OK")).toBeTruthy();
      const svg = container.querySelector('[class*="canvas"] svg')!;
      expect(svg.getAttribute("width")).toBe("1200");
      expect(svg.getAttribute("style")).toBeNull();

      const huge = new DOMParser().parseFromString(
        `<svg xmlns="${SVG_NS}" viewBox="0 0 100000000 50000000"><rect width="10" height="10"/></svg>`,
        "image/svg+xml",
      ).documentElement;
      const decodedHuge = atob(
        svgElementToDataUrl(huge).replace(/^data:image\/svg\+xml;base64,/, ""),
      );
      expect(decodedHuge).toContain('width="8192"');
      expect(decodedHuge).toContain('height="4096"');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("Mermaid 对比度修正回归", () => {
  it("支持具名色/hsl、尊重 !important 与祖先 opacity、亮暗双模式救援并覆写 height=100% 导出", () => {
    expect(parseCssColor("white")).toEqual([255, 255, 255]);
    expect(parseCssColor("black")).toEqual([0, 0, 0]);
    const hslRed = parseCssColor("hsl(0, 100%, 50%)");
    expect(hslRed?.map((n) => Math.round(n))).toEqual([255, 0, 0]);
    expect(parseCssColor("hsla(120, 100%, 50%, 0)")).toBeNull();

    const svg = new DOMParser().parseFromString(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 240 120" width="100%" height="100%">
        <g class="node">
          <rect style="fill:white !important;fill:black" />
          <text id="imp" fill="white">重要白底</text>
        </g>
        <g opacity="0.1">
          <g class="node">
            <rect fill="white" />
            <text id="dim" fill="#ececee">透明浅层</text>
          </g>
        </g>
        <g class="node">
          <rect fill="#1e293b" />
          <text id="light-dark" fill="#0f172a">深底黑字</text>
        </g>
        <g><rect style="fill:#111111; fill: #fef08a !important"/><text id="last-imp">无内联文字</text></g>
      </svg>`,
      "image/svg+xml",
    ).documentElement;

    fixMermaidDarkContrast(svg);
    expect(svg.querySelector("#imp")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(svg.querySelector("#dim")?.getAttribute("fill")).toBe("#ececee");
    const lastImp = svg.querySelector("#last-imp")!;
    expect(lastImp.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(lastImp.getAttribute("style")).toContain("fill:rgb(24, 24, 27) !important");

    fixMermaidContrast(svg, false);
    expect(svg.querySelector("#light-dark")?.getAttribute("fill")).toBe("rgb(236, 236, 238)");

    const xml = atob(svgElementToDataUrl(svg).replace("data:image/svg+xml;base64,", ""));
    expect(xml).toContain('width="240"');
    expect(xml).toContain('height="120"');
  });

  it("真实挂载 DOM 后按 getComputedStyle 读取暗色 sequenceDiagram actor 填充", async () => {
    const origGetComputedStyle = window.getComputedStyle.bind(window);
    vi.spyOn(window, "getComputedStyle").mockImplementation((el: Element) => {
      if (el.tagName.toLowerCase() === "rect" && el.classList.contains("actor")) {
        return {
          ...origGetComputedStyle(el),
          fill: "rgb(31, 32, 32)",
          fillOpacity: "1",
          opacity: "1",
        } as CSSStyleDeclaration;
      }
      return origGetComputedStyle(el);
    });

    mermaidMock.render.mockResolvedValue({
      svg: `<svg id="mmd-seq" xmlns="${SVG_NS}">
        <style>.actor{fill:#1f2020;}</style>
        <g>
          <rect class="actor" fill="#eaeaea" width="100" height="40"/>
          <text class="actor" fill="#d3d3d3"><tspan>Hub</tspan></text>
        </g>
      </svg>`,
    });

    document.documentElement.dataset.theme = "dark";
    const { container } = render(<MermaidBlock code="sequenceDiagram\nHub->>Link: ping" />);
    await screen.findByText("Hub");
    expect(container.querySelector("tspan")?.getAttribute("style") ?? "").not.toContain(
      "rgb(24, 24, 27)",
    );
  });
});

describe("Diff 解析、选行、虚拟化与 CRLF 缩进参考线回归", () => {
  it("CRLF 缩进参考线、parseDiffGitHeader 线性时间与含 ' b/' 重命名", () => {
    const crlfLines = ["function f() {\r", "  \r", "    run();\r", "\r", "    done();\r", "}\r"];
    expect(detectIndentStep(crlfLines, "typescript")).toBe(4);
    expect(Array.from(computeLineIndents(crlfLines, 4))).toEqual([0, 0, 1, 1, 1, 0]);

    const huge = `diff --git ${"a/x b/".repeat(400)}end`;
    const parsedHuge = parseDiffGitHeader(huge);
    expect(parsedHuge).not.toBeNull();
    expect(parsedHuge!.newPath.endsWith("end")).toBe(true);

    expect(parseDiffGitHeader("diff --git a/dir b/old.ts b/dir b/new.ts")).toEqual({
      oldPath: "dir b/old.ts",
      newPath: "dir b/new.ts",
    });
  });

  it("parseUnifiedDiff 正确处理裸/孤立 \\r、截断 hunk、活跃 hunk 内 ---/+++、二进制块、combined diff 与 targetLine", () => {
    const bareCr =
      "diff --git a/a.ts b/a.ts\r--- a/a.ts\r+++ b/a.ts\r@@ -1,1 +1,1 @@\r-old\r+new1\r";
    const bareBlocks = parseUnifiedDiff(bareCr);
    expect(bareBlocks).toHaveLength(1);
    expect(bareBlocks[0]!.added).toBe(1);
    expect(bareBlocks[0]!.removed).toBe(1);

    const inlineCr =
      "--- a/f.ts\r\n+++ b/f.ts\r\n@@ -1,3 +1,3 @@\r\n a\rb\r\n-old\r\r\n+new\r\n end\r\n";
    const inlineBlocks = parseUnifiedDiff(inlineCr);
    expect(inlineBlocks[0]?.lines.filter((l) => l.kind === "ctx")).toHaveLength(2);
    expect(inlineBlocks[0]?.lines.find((l) => l.text.startsWith(" end"))?.newLine).toBe(3);

    const shortHunk = [
      "--- a/f.ts",
      "+++ b/f.ts",
      "@@ -1,5 +1,5 @@",
      " line1",
      "@@ -20,1 +20,1 @@",
      "-old20",
      "+new20",
    ].join("\n");
    const shortBlocks = parseUnifiedDiff(shortHunk);
    expect(shortBlocks[0]?.lines.filter((l) => l.kind === "hunk")).toHaveLength(2);
    expect(shortBlocks[0]?.lines.find((l) => l.kind === "add")?.newLine).toBe(20);

    const sepInHunk = [
      "--- a/docs/guide.md",
      "+++ b/docs/guide.md",
      "@@ -1,3 +1,3 @@",
      " title",
      "--- old separator",
      "+++ new separator",
      " footer",
    ].join("\n");
    const sepBlocks = parseUnifiedDiff(sepInHunk);
    expect(sepBlocks).toHaveLength(1);
    expect(sepBlocks[0]?.added).toBe(1);
    expect(sepBlocks[0]?.removed).toBe(1);

    const binPatch = [
      "diff --git a/img.png b/img.png",
      "GIT binary patch",
      "--- a/fake",
      "+++ b/fake",
      "literal 0",
    ].join("\n");
    expect(parseUnifiedDiff(binPatch)).toHaveLength(1);

    const binThenPatch = [
      "diff --git a/logo.png b/logo.png",
      "Binary files a/logo.png and b/logo.png differ",
      "--- a/app.ts",
      "+++ b/app.ts",
      "@@ -1,1 +1,1 @@",
      "-a",
      "+b",
    ].join("\n");
    const bpBlocks = parseUnifiedDiff(binThenPatch);
    expect(bpBlocks.map((b) => b.path)).toEqual(["logo.png", "app.ts"]);
    expect(bpBlocks[1]?.lines.find((l) => l.kind === "del")?.targetLine).toBeNull();
    expect(bpBlocks[1]?.lines.find((l) => l.kind === "add")?.targetLine).toBe(1);

    const combined = ["diff --cc file.ts", "@@@ -1,2 -1,2 +1,2 @@@", " ctx", "+-mixed"].join("\n");
    expect(parseUnifiedDiff(combined)[0]!.lines.find((l) => l.text === "+-mixed")?.newLine).toBe(2);
  });

  it("DiffFileSection 区分 old/new 侧选行、DiffRow 支持删除行批注、DiffLines 跨阈值折叠保持单容器", () => {
    const diff = [
      "diff --git a/src/demo.ts b/src/demo.ts",
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -10,1 +10,1 @@",
      "-const oldVal = 1;",
      "+const newVal = 2;",
    ].join("\n");
    const block = parseUnifiedDiff(diff)[0]!;
    const delLine = block.lines.find((l) => l.kind === "del")!;
    const addLine = block.lines.find((l) => l.kind === "add")!;

    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(false);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(false);

    const onLineClick = vi.fn();
    const secView = render(
      <DiffFileSection
        block={block}
        collapsed={false}
        showHeader={false}
        selectable
        selectedRange={{ filePath: "src/demo.ts", startLine: 10, endLine: 10 }}
        onToggle={() => {}}
        onLineClick={onLineClick}
      />,
    );
    expect(secView.container.querySelectorAll('[data-selected="true"]')).toHaveLength(1);
    const selectBtns = screen.getAllByRole("button", { name: "选择第 10 行" });
    expect(selectBtns).toHaveLength(1);
    fireEvent.click(selectBtns[0]!);
    expect(onLineClick).toHaveBeenCalledWith(
      expect.objectContaining({ line: 10, newLine: 10, oldLine: null }),
    );
    secView.unmount();

    const onDelClick = vi.fn();
    const rowView = render(
      <DiffRow
        filePath="old.ts"
        line={{ kind: "del", oldLine: 7, newLine: null, text: "-removed", targetLine: null }}
        selectable
        selected={false}
        onLineClick={onDelClick}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "选择已删除第 7 行" }));
    expect(onDelClick).toHaveBeenCalledWith(
      expect.objectContaining({ filePath: "old.ts", line: 7, oldLine: 7, newLine: null }),
    );
    rowView.unmount();

    const makeBlock = (name: string, n: number) =>
      [
        `diff --git a/${name} b/${name}`,
        `--- a/${name}`,
        `+++ b/${name}`,
        `@@ -1,1 +1,${n} @@`,
        ...Array.from({ length: n }, (_, i) => `+${name}-line-${i}`),
      ].join("\n");
    const { container } = render(
      <DiffLines diff={`${makeBlock("a.ts", 130)}\n${makeBlock("b.ts", 130)}`} />,
    );
    const pre = container.querySelector("pre") as HTMLElement;
    expect(pre.style.getPropertyValue("--diff-header-h")).toBe("32px");
    expect(pre.querySelectorAll("section")).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: "a.ts" }));
    expect(pre.querySelectorAll("section")).toHaveLength(1);
    expect(pre.querySelector('[data-diff-file="a.ts"]')).not.toBeNull();
    expect(pre.querySelector('[data-diff-file="b.ts"]')).not.toBeNull();
  });
});
