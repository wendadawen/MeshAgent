// Markdown 安全链接、富文本边界、KaTeX 复制、流式分块与公式状态机回归测试。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { extractLatexSelectionText } from "../src/components/katexCopy";
import { looksLikeWorkspaceFileRef, Markdown, resolveSafeHref } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  scanDetailsDepth,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
import { isSafeImageUrl } from "../src/components/markdownSecurity";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { detectCodeLanguage } from "../src/components/syntax";

afterEach(() => {
  cleanup();
  window.getSelection()?.removeAllRanges();
  vi.restoreAllMocks();
});

describe("Markdown 安全链接、图片与富文本边界", () => {
  it("resolveSafeHref 与 looksLikeWorkspaceFileRef 拦截编码协议、UNC、BiDi 与 userinfo，放行合法工作区路径", () => {
    for (const bad of [
      "javascript%3aalert(1)",
      "javascript%253aalert(1)",
      "data%3atext/html,<script>alert(1)</script>",
      "%2f%2fevil.com%ZZ",
      "https://evil.com/\u202Egpj.exe",
      "https://user:pass@evil.com/phish",
      "http:evil.com",
      "https:/evil.com",
      "//evil.com/phish",
      "\\\\evil.com/phish",
      "/\\evil.com",
      "\\/evil.com",
      "file://mesh-local/src/app.ts:42",
      "file://mesh-local/a%00b.ts:1",
    ]) {
      expect(resolveSafeHref(bad), bad).toBeNull();
    }

    for (const good of [
      "https://example.com/path?a=1",
      "Justfile:10",
      "Gemfile:5",
      "Containerfile:1",
      "foo+bar.ts:42",
      "中文文档.md:10",
      "%E4%B8%AD%E6%96%87%E6%96%87%E6%A1%A3.md:10",
      "my%20file.ts:42",
      "app.ts:10:4-20",
      "C:\\Program Files\\App\\main.rs",
    ]) {
      expect(resolveSafeHref(good), good).toBe(good);
    }
    expect(resolveSafeHref("C:%5Cproj%5Ca.ts:10")).toBe("C:\\proj\\a.ts:10");

    expect(looksLikeWorkspaceFileRef("src/app.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("src/\u200Bapp.ts")).toBe(false);
    expect(looksLikeWorkspaceFileRef("src/\u202Egpj.ts")).toBe(false);

    const md = [
      "[J](Justfile:10)",
      "[C](中文文档.md:10)",
      "[W](C:\\proj\\a.ts:10)",
      "[S](my%20file.ts:42)",
      "[P](foo+bar.ts:42)",
      "[R](app.ts:10:4-20)",
      "[bad1](\\\\\\\\evil.com/x)",
      "[bad2](/\\\\evil.com)",
      "[bad3](\\\\/evil.com)",
    ].join(" ");
    const { container } = render(<Markdown text={md} onOpenLink={() => undefined} />);
    const hrefs = Array.from(container.querySelectorAll("a")).map((a) => a.getAttribute("href"));
    expect(hrefs).toEqual([
      "Justfile:10",
      "%E4%B8%AD%E6%96%87%E6%96%87%E6%A1%A3.md:10",
      "C:\\proj\\a.ts:10",
      "my%20file.ts:42",
      "foo+bar.ts:42",
      "app.ts:10:4-20",
      null,
      null,
      null,
    ]);
  });

  it("SafeLink 中键 auxclick 拦截并转交 onOpenLink，阻断不安全链接", () => {
    const opened: string[] = [];
    render(
      <Markdown
        text={'[文档](https://example.com/a)\n\n<a href="custom://evil/run">危险</a>'}
        onOpenLink={(u) => opened.push(u)}
      />,
    );
    const safeAux = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 1 });
    screen.getByText("文档").dispatchEvent(safeAux);
    expect(safeAux.defaultPrevented).toBe(true);
    expect(opened).toEqual(["https://example.com/a"]);

    const badAux = new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 1 });
    screen.getByText("危险").dispatchEvent(badAux);
    expect(badAux.defaultPrevented).toBe(true);
    expect(opened).toEqual(["https://example.com/a"]);
  });

  it("SafeImage 校验异步返回值与栅格 data URL、降级破图、链接内图片不嵌套 button", async () => {
    expect(isSafeImageUrl("data:image/svg+xml,<svg/>")).toBeNull();
    expect(isSafeImageUrl("javascript:alert(1)")).toBeNull();
    expect(isSafeImageUrl("https://user:pass@evil.com/a.png")).toBeNull();
    expect(isSafeImageUrl("https://example.com/a.png")).toBe("https://example.com/a.png");

    const onPreview = vi.fn();
    const { container, rerender } = render(
      <Markdown
        text="![bad](local.png)"
        onResolveImage={async () => "data:image/svg+xml,<svg onload=alert(1)/>"}
        onPreviewImage={onPreview}
      />,
    );
    await waitFor(() => expect(container.querySelector("img")).toBeNull());

    rerender(
      <Markdown text="![broken](https://example.com/missing.png)" onPreviewImage={onPreview} />,
    );
    fireEvent.error(container.querySelector("img")!);
    expect(container.textContent).toContain("图片加载失败：broken");
    expect(onPreview).not.toHaveBeenCalled();

    const onResolveImage = vi.fn(async (src: string) => `https://resolved.local/${src}`);
    const pngData = "data:image/png;base64,iVBORw0KGgo=";
    rerender(
      <Markdown
        text={[
          "条件 a < b 成立：",
          "![win](C:/proj/pic.png)",
          `![png](${pngData})`,
          "![svg](data:image/svg+xml;base64,PHN2Zz4=)",
          "![html](data:text/html,<script>alert(1)</script>)",
          "[![cover](https://example.com/a.png)](https://example.com)",
        ].join("\n\n")}
        onResolveImage={onResolveImage}
        onPreviewImage={onPreview}
      />,
    );
    expect(onResolveImage).toHaveBeenCalledWith("C:/proj/pic.png");
    const srcs = Array.from(container.querySelectorAll("img")).map((img) =>
      img.getAttribute("src"),
    );
    expect(srcs).toContain(pngData);
    expect(srcs.some((s) => s?.includes("svg+xml") || s?.includes("text/html"))).toBe(false);
    const link = container.querySelector("a");
    expect(link?.querySelector("img")).toBeTruthy();
    expect(link?.querySelector("button")).toBeNull();

    // 受控本地解析返回的 base64 SVG 渲染为 <img>；Windows 相对路径带行号链接不被 defaultUrlTransform 清空
    const svgBase64 = "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=";
    const openedLinks: string[] = [];
    rerender(
      <Markdown
        text={[
          "![diagram](docs/arch.svg)",
          "[main](src\\main.rs:42)",
          "[guide](docs\\指南.md:10-20)",
        ].join("\n\n")}
        onResolveImage={async () => svgBase64}
        onOpenLink={(u) => openedLinks.push(u)}
      />,
    );
    await waitFor(() =>
      expect(container.querySelector("img")?.getAttribute("src")).toBe(svgBase64),
    );
    expect(screen.getByText("main").getAttribute("href")).toBe("src\\main.rs:42");
    expect(screen.getByText("guide").getAttribute("href")).toBe("docs\\指南.md:10-20");
    fireEvent.click(screen.getByText("main"));
    fireEvent.click(screen.getByText("guide"));
    expect(openedLinks).toEqual(["src\\main.rs:42", "docs\\指南.md:10-20"]);
  });

  it("HTML 块嵌套清洗、CJK 删除线、重复脚注唯一 DOM id、raw math 隔离、KaTeX maxSize 与语言识别原型安全", async () => {
    const { container } = render(
      <>
        <Markdown text="前置 <math><mtext><table><tr><td>cell</td></tr></table></mtext></math> 后置" />
        <Markdown text="这是~~旧（版本）~~和~~新（版本）~~！" />
        <Markdown text={'x $a$ <span class="math-inline">\\rule{99em}{99em}</span>'} />
        <Markdown text={"$$\\rule{999999em}{999999em}$$"} />
        <Markdown text={"内容A[^1]\n\n[^1]: 脚注A"} />
        <Markdown text={"内容B[^1]\n\n[^1]: 脚注B"} />
      </>,
    );
    const table = container.querySelector("table");
    expect(table).toBeTruthy();
    expect(table?.closest("p")).toBeNull();
    expect(container.querySelector("p div")).toBeNull();
    expect(Array.from(container.querySelectorAll("del")).map((d) => d.textContent)).toEqual([
      "旧（版本）",
      "新（版本）",
    ]);
    // 只有合法 $a$ 与 $$...$$ 触发 KaTeX，原始 HTML span.math-inline 不触发且 maxSize 封顶 10em
    await waitFor(() => expect(container.querySelectorAll(".katex")).toHaveLength(2));
    const dosHtml = container.querySelectorAll(".katex-html")[1]?.innerHTML ?? "";
    expect(dosHtml).toContain("10em");
    expect(dosHtml).not.toContain("999999em");

    const ids = Array.from(container.querySelectorAll("[id]")).map((el) => el.id);
    expect(ids.length).toBeGreaterThan(0);
    expect(new Set(ids).size).toBe(ids.length);

    expect(detectCodeLanguage("constructor")).toBeNull();
    expect(detectCodeLanguage("toString")).toBeNull();
    expect(detectCodeLanguage("file.__proto__")).toBeNull();
    expect(detectCodeLanguage("app.ts")).toBe("typescript");
  });
});

describe("KaTeX 选区复制还原", () => {
  it("起点落在 .katex-html、跨代码块缩进/空行/忽略按钮与无 annotation 去重均正确还原", () => {
    const host1 = document.createElement("div");
    host1.innerHTML =
      '<span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">\\frac{1}{2}</annotation></span><span class="katex-html">12</span></span> 到 ' +
      '<span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">x^2</annotation></span><span class="katex-html">x2</span></span>';
    document.body.appendChild(host1);
    const r1 = document.createRange();
    r1.setStart(host1.querySelectorAll(".katex-html")[0]!.firstChild!, 0);
    r1.setEnd(host1.querySelectorAll(".katex-html")[1]!.firstChild!, 2);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(r1);
    expect(extractLatexSelectionText(host1)).toBe("$\\frac{1}{2}$ 到 $x^2$");
    host1.remove();

    const host2 = document.createElement("div");
    host2.innerHTML =
      '<p><span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">a</annotation></span><span class="katex-html">a</span></span></p>' +
      '<div><div data-copy-ignore=""><span>ts</span><button data-copy-ignore="">换行</button><button data-copy-ignore="">复制</button></div><pre><code>  const x = 1;\n\n\n  const y = 2;</code></pre></div>' +
      '<p><span class="katex"><span class="katex-mathml">y2</span><span class="katex-html">y2</span></span></p>';
    document.body.appendChild(host2);
    const r2 = document.createRange();
    r2.selectNodeContents(host2);
    sel.removeAllRanges();
    sel.addRange(r2);
    const copied = extractLatexSelectionText(host2);
    expect(copied).toContain("\n\n  const x = 1;\n\n\n  const y = 2;");
    expect(copied).not.toContain("换行");
    expect(copied).not.toContain("复制");
    expect(copied).toContain("y2");
    expect(copied).not.toContain("y2y2");
    host2.remove();
  });
});

describe("流式分块、HTML 保护、公式状态机与线性性能", () => {
  it("保护 HTML 注释、<table>、<pre>、$$$ 块公式，准确计算 <details> 深度与跨块引用定义", () => {
    const doc = [
      "<!-- 注释第一行",
      "",
      "注释第二行 -->",
      "",
      "<table>",
      "<tr><td>1</td></tr>",
      "",
      "<tr><td>2</td></tr>",
      "</table>",
      "",
      "<pre>",
      "<details>",
      "line1",
      "",
      "line2",
      "</pre>",
      "",
      "$$$",
      "a = 1",
      "",
      "b = 2",
      "$$$",
      "",
      "    <details>",
      "",
      "独立结尾段",
    ].join("\n");
    const blocks = splitStreamingBlocks(doc);
    expect(blocks).toHaveLength(5);
    expect(blocks[0]).toContain("注释第二行 -->");
    expect(blocks[1]).toContain("</table>");
    expect(blocks[2]).toContain("line2\n</pre>");
    expect(blocks[3]).toContain("b = 2\n$$$");
    expect(blocks[4]).toBe("独立结尾段");

    expect(scanDetailsDepth("<details/>", 0)).toBe(1);
    expect(scanDetailsDepth("\\`<details>\\`", 0)).toBe(1);

    for (const def of [
      "> [ref]: https://example.com",
      "- [ref]: https://example.com",
      "[long\nlabel]: https://example.com",
      "[a\nb\nc]: https://example.com\n\n正文",
      "[doc]:\n  https://example.org/docs",
    ]) {
      expect(hasCrossBlockDefinitions(def), def).toBe(true);
    }
  });

  it("围栏/缩进码/引用、链接/定义、金额单 $、跨空行反引号、引用块与列表内公式均正确转换", async () => {
    const fenced = [
      "- ```js",
      "  const s = '\\(not math\\)';",
      "  ```",
      "",
      "独立段落。",
      "",
      "    ```js",
      "    const y = '\\(also code\\)';",
      "",
      "> ```js",
      "> unclosed",
      "",
      "正文公式 \\(x = 1\\) 正常转换",
    ].join("\n");
    const norm = normalizeMathDelimiters(fenced);
    expect(norm).toContain("const s = '\\(not math\\)';");
    expect(norm).toContain("const y = '\\(also code\\)';");
    expect(norm).toContain("正文公式 $$x = 1$$ 正常转换");

    const linkSrc = [
      "[说明 \\[1\\]](https://example.com/wiki/Foo_\\(bar\\)) 与 [文本][ref]",
      "",
      "[ref]: https://example.com/\\(x\\)",
    ].join("\n");
    expect(normalizeMathDelimiters(linkSrc)).toBe(linkSrc);

    expect(normalizeMathDelimiters("> [!NOTE]\n> 公式为 \\[E = mc^2\\] 结束")).toBe(
      "> [!NOTE]\n> 公式为 \n> $$\n> E = mc^2\n> $$\n>  结束",
    );

    const crossBlank = "前置 `未闭反引号\n\n后段 \\(x = 1\\) ` 结束";
    const expected = splitStreamingBlocks(crossBlank).map((b) => normalizeMathDelimiters(b));
    const cache = createStreamingBlockCache();
    updateStreamingBlocks(cache, crossBlank.slice(0, 10));
    updateStreamingBlocks(cache, crossBlank);
    expect(cache.blocks).toEqual(expected);
    expect(cache.blocks[1]).toContain("$$x = 1$$");

    const currencyMd = [
      "> 预算 $100",
      "> 实际 $200",
      "",
      "区间 $ 100 to $ 200 与 $ {foo} $ 与 $ 中文 $",
      "",
      "报价 $100~$200 / $100 ($200) / $100k-$200k / $100→$200",
    ].join("\n");
    const curView = render(<Markdown text={currencyMd} />);
    expect(curView.container.querySelector(".katex")).toBeNull();
    expect(curView.container.textContent).toContain("$ 中文 $");
    expect(curView.container.textContent).toContain("$ 100 to $ 200");
    curView.unmount();

    const listView = render(<Markdown text={"- \\[x = 1\\]\n- 第二项"} />);
    await waitFor(() => {
      const items = listView.container.querySelectorAll("li");
      expect(items).toHaveLength(2);
      expect(items[0]?.querySelector(".katex-display")).not.toBeNull();
    });
    expect(listView.container.querySelectorAll("ul")).toHaveLength(1);
  });

  it("未闭合围栏、大量未闭合 [、50KB 反斜杠与 40KB 空白公式均为确定性线性输出", () => {
    const cache = createStreamingBlockCache();
    let buf = "```ts\n";
    for (let i = 0; i < 300; i += 1) {
      buf += `const x${i} = ${i};\n`;
      updateStreamingBlocks(cache, buf);
    }
    expect(cache.blocks).toHaveLength(1);
    expect(cache.blocks[0]).toContain("const x299 = 299;");

    const bracketPrefix = "[".repeat(8000);
    const bracketOut = normalizeMathDelimiters(`${bracketPrefix} \\(a+b\\)`);
    expect(bracketOut).toBe(`${bracketPrefix} $$a+b$$`);

    const slashes = `${"\\".repeat(50_000)} \\(x = 1\\)`;
    expect(normalizeMathDelimiters(slashes)).toContain("$$x = 1$$");
    expect(splitStreamingBlocks(slashes).length).toBeGreaterThan(0);

    const spacedMath = normalizeMathDelimiters(`\\(${" ".repeat(40_000)}\nx = 1\\)`);
    expect(spacedMath).toContain("x = 1");
  });
});
