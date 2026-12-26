// Markdown、KaTeX、流式分块、Diff 解析与 CRLF 缩进参考线定向回归测试。

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { parseDiffGitHeader, parseUnifiedDiff } from "../src/components/diffParser";
import { extractLatexSelectionText } from "../src/components/katexCopy";
import { Markdown, resolveSafeHref } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { computeLineIndents, detectIndentStep } from "../src/components/syntaxEnhance";

afterEach(() => {
  cleanup();
  window.getSelection()?.removeAllRanges();
  vi.restoreAllMocks();
});

describe("Markdown 安全链接、图片、HTML 嵌套与 CJK 删除线", () => {
  it("BUG-027/125/666/740: 支持无扩展名、+号、中文、%20、Windows 反斜杠/空格与 line:col-endLine 链接", () => {
    for (const href of [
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
      expect(resolveSafeHref(href)).toBe(href);
    }
    // Windows 反斜杠被 micromark 编码为 %5C 后还原为真实盘符路径。
    expect(resolveSafeHref("C:%5Cproj%5Ca.ts:10")).toBe("C:\\proj\\a.ts:10");
    // 仍严格拒绝目录路径伪装进受保护前缀与控制字符注入。
    expect(resolveSafeHref("file://mesh-local/src/app.ts:42")).toBeNull();
    expect(resolveSafeHref("file://mesh-local/a%00b.ts:1")).toBeNull();

    const md = [
      "[J](Justfile:10)",
      "[C](中文文档.md:10)",
      "[W](C:\\proj\\a.ts:10)",
      "[S](my%20file.ts:42)",
      "[P](foo+bar.ts:42)",
      "[R](app.ts:10:4-20)",
    ].join(" ");
    const { container } = render(<Markdown text={md} />);
    const hrefs = Array.from(container.querySelectorAll("a")).map((a) => a.getAttribute("href"));
    expect(hrefs).toEqual([
      "Justfile:10",
      "%E4%B8%AD%E6%96%87%E6%96%87%E6%A1%A3.md:10",
      "C:\\proj\\a.ts:10",
      "my%20file.ts:42",
      "foo+bar.ts:42",
      "app.ts:10:4-20",
    ]);
  });

  it("BUG-584: 阻断反斜杠协议相对 URL 与 UNC 路径", () => {
    for (const bad of ["//evil.com/phish", "\\\\evil.com/phish", "/\\evil.com", "\\/evil.com"]) {
      expect(resolveSafeHref(bad)).toBeNull();
    }
    const { container } = render(
      <Markdown text="[a](\\\\evil.com/x) [b](/\\evil.com) [c](\\/evil.com)" />,
    );
    for (const a of Array.from(container.querySelectorAll("a"))) {
      expect(a.getAttribute("href")).toBeNull();
    }
  });

  it("BUG-124/126: 含 < 的正文保留 Windows 本地图片与安全栅格 data:image/，拦截 svg+xml 与 text/html", async () => {
    const onResolveImage = vi.fn(async (src: string) => `https://resolved.local/${src}`);
    const pngData = "data:image/png;base64,iVBORw0KGgo=";
    const md = [
      "条件 a < b 成立：",
      "![win](C:/proj/pic.png)",
      `![png](${pngData})`,
      "![svg](data:image/svg+xml;base64,PHN2Zz4=)",
      "![html](data:text/html,<script>alert(1)</script>)",
    ].join("\n\n");
    const { container } = render(<Markdown text={md} onResolveImage={onResolveImage} />);
    expect(onResolveImage).toHaveBeenCalledWith("C:/proj/pic.png");
    const srcs = Array.from(container.querySelectorAll("img")).map((img) =>
      img.getAttribute("src"),
    );
    expect(srcs).toContain(pngData);
    expect(srcs.some((s) => s?.includes("svg+xml") || s?.includes("text/html"))).toBe(false);
  });

  it("BUG-154: 链接内图片不再嵌套 button", () => {
    const onPreviewImage = vi.fn();
    const { container } = render(
      <Markdown
        text="[![cover](https://example.com/a.png)](https://example.com)"
        onPreviewImage={onPreviewImage}
      />,
    );
    const link = container.querySelector("a");
    expect(link).toBeTruthy();
    expect(link?.querySelector("img")).toBeTruthy();
    expect(link?.querySelector("button")).toBeNull();
  });

  it("BUG-306: <math><mtext><table> 清洗后自动拆出 <p>，无非法块嵌套", () => {
    const { container } = render(
      <Markdown text="前置 <math><mtext><table><tr><td>cell</td></tr></table></mtext></math> 后置" />,
    );
    const table = container.querySelector("table");
    expect(table).toBeTruthy();
    expect(table?.closest("p")).toBeNull();
    expect(container.querySelector("p div")).toBeNull();
  });

  it("BUG-658: 中文全角标点两处 ~~ 删除线独立配对，不划掉中间正文", () => {
    const { container } = render(<Markdown text="这是~~旧（版本）~~和~~新（版本）~~！" />);
    const dels = Array.from(container.querySelectorAll("del")).map((d) => d.textContent);
    expect(dels).toEqual(["旧（版本）", "新（版本）"]);
  });
});

describe("KaTeX 选区复制还原", () => {
  it("BUG-028: 起点落在 .katex-html 并跨正文/第二公式时保留首公式 LaTeX", () => {
    const host = document.createElement("div");
    host.innerHTML =
      '<span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">\\frac{1}{2}</annotation></span><span class="katex-html">12</span></span> 到 ' +
      '<span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">x^2</annotation></span><span class="katex-html">x2</span></span>';
    document.body.appendChild(host);
    const range = document.createRange();
    const firstHtml = host.querySelectorAll(".katex-html")[0]!.firstChild!;
    const secondHtml = host.querySelectorAll(".katex-html")[1]!.firstChild!;
    range.setStart(firstHtml, 0);
    range.setEnd(secondHtml, 2);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(range);
    expect(extractLatexSelectionText(host)).toBe("$\\frac{1}{2}$ 到 $x^2$");
    host.remove();
  });

  it("BUG-665: 跨代码块复制保留首行缩进、过滤按钮文字且无 annotation 不双份输出", () => {
    const host = document.createElement("div");
    host.innerHTML =
      '<p><span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">a</annotation></span><span class="katex-html">a</span></span></p>' +
      '<div><div data-copy-ignore=""><span>ts</span><button data-copy-ignore="">换行</button><button data-copy-ignore="">复制</button></div><pre><code>  const x = 1;</code></pre></div>' +
      '<p><span class="katex"><span class="katex-mathml">y2</span><span class="katex-html">y2</span></span></p>';
    document.body.appendChild(host);
    const range = document.createRange();
    range.selectNodeContents(host);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(range);
    const copied = extractLatexSelectionText(host);
    expect(copied).toContain("\n\n  const x = 1;");
    expect(copied).not.toContain("换行");
    expect(copied).not.toContain("复制");
    expect(copied).toContain("y2");
    expect(copied).not.toContain("y2y2");
    host.remove();
  });
});

describe("数学公式状态机、流式分块与性能", () => {
  it("BUG-032/663/667: 保护跨空行 HTML 注释、<pre> 与 $$$ 块公式，4 空格缩进 <details> 不锁死分块", () => {
    const doc = [
      "<!-- 注释第一行",
      "",
      "注释第二行 -->",
      "",
      "<pre>",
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
    expect(blocks).toHaveLength(4);
    expect(blocks[0]).toContain("注释第二行 -->");
    expect(blocks[1]).toContain("line2\n</pre>");
    expect(blocks[2]).toContain("b = 2\n$$$");
    expect(blocks[3]).toBe("独立结尾段");
  });

  it("BUG-123/656: 列表围栏、4 空格缩进码内反引号与引用未闭合围栏不破坏后文公式", () => {
    const doc = [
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
    const norm = normalizeMathDelimiters(doc);
    expect(norm).toContain("const s = '\\(not math\\)';");
    expect(norm).toContain("const y = '\\(also code\\)';");
    expect(norm).toContain("正文公式 $$x = 1$$ 正常转换");
  });

  it("BUG-127/659/660: 引用跨行单 $、空白填充单 $ 与货币区间均保持原样不误渲染 KaTeX", () => {
    const md = [
      "> 预算 $100",
      "> 实际 $200",
      "",
      "区间 $ 100 to $ 200 与 $ {foo} $ 与 $ 中文 $",
      "",
      "报价 $100~$200 / $100 ($200) / $100k-$200k / $100→$200",
    ].join("\n");
    const { container } = render(<Markdown text={md} />);
    expect(container.querySelector(".katex")).toBeNull();
    expect(container.textContent).toContain("$100");
    expect(container.textContent).not.toContain("$$100");
    expect(container.textContent).toContain("$ 中文 $");
    expect(container.textContent).not.toContain("$$中文$$");
    expect(container.textContent).toContain("$ 100 to $ 200");
  });

  it("BUG-657: 跳过 Markdown 链接目标/文本与引用定义内的 \\(...\\) 和 \\[...\\]", () => {
    const src = [
      "[说明 \\[1\\]](https://example.com/wiki/Foo_\\(bar\\)) 与 [文本][ref]",
      "",
      "[ref]: https://example.com/\\(x\\)",
    ].join("\n");
    expect(normalizeMathDelimiters(src)).toBe(src);
  });

  it("BUG-661/662/664: 反引号不跨空行、检测引用/列表/多行定义、列表 - \\[x = 1\\] 不拆断 ul", () => {
    const crossBlank = "前置 `未闭反引号\n\n后段 \\(x = 1\\) ` 结束";
    const expected = splitStreamingBlocks(crossBlank).map((b) => normalizeMathDelimiters(b));
    const cache = createStreamingBlockCache();
    updateStreamingBlocks(cache, crossBlank.slice(0, 10));
    updateStreamingBlocks(cache, crossBlank);
    expect(cache.blocks).toEqual(expected);
    expect(cache.blocks[1]).toContain("$$x = 1$$");

    expect(hasCrossBlockDefinitions("> [ref]: https://example.com")).toBe(true);
    expect(hasCrossBlockDefinitions("- [ref]: https://example.com")).toBe(true);
    expect(hasCrossBlockDefinitions("[long\nlabel]: https://example.com")).toBe(true);

    const { container } = render(<Markdown text={"- \\[x = 1\\]\n- 第二项"} />);
    expect(container.querySelectorAll("ul")).toHaveLength(1);
    const items = container.querySelectorAll("li");
    expect(items).toHaveLength(2);
    expect(items[0]?.querySelector(".katex-display")).not.toBeNull();
  });

  it("BUG-302/303: 50KB 连续反斜杠与 40KB 空白公式在 O(N) 时间内完成", () => {
    const slashes = `${"\\".repeat(50_000)} \\(x = 1\\)`;
    const t1 = performance.now();
    normalizeMathDelimiters(slashes);
    splitStreamingBlocks(slashes);
    expect(performance.now() - t1).toBeLessThan(300);

    const spaces = `\\(${" ".repeat(40_000)}\nx = 1\\)`;
    const t2 = performance.now();
    normalizeMathDelimiters(spaces);
    expect(performance.now() - t2).toBeLessThan(300);
  });
});

describe("Diff 解析与 CRLF 缩进参考线", () => {
  it("BUG-401/844: CRLF 拆行残留 \\r 不破坏缩进宽度识别与块内空行参考线", () => {
    const crlfLines = ["function f() {\r", "  \r", "    run();\r", "\r", "    done();\r", "}\r"];
    expect(detectIndentStep(crlfLines, "typescript")).toBe(4);
    expect(Array.from(computeLineIndents(crlfLines, 4))).toEqual([0, 0, 1, 1, 1, 0]);
  });

  it("BUG-403/404/405/406/703: 孤立 \\r、截断 hunk、含 ' b/' 重命名、二进制块后补丁与删除行 targetLine", () => {
    // BUG-403: 行内孤立 \r 和 \r\r\n 不拆伪上下文行。
    const crDiff =
      "--- a/f.ts\r\n+++ b/f.ts\r\n@@ -1,3 +1,3 @@\r\n a\rb\r\n-old\r\r\n+new\r\n end\r\n";
    const crBlocks = parseUnifiedDiff(crDiff);
    expect(crBlocks[0]?.lines.filter((l) => l.kind === "ctx")).toHaveLength(2);
    expect(crBlocks[0]?.lines.find((l) => l.text.startsWith(" end"))?.newLine).toBe(3);

    // BUG-404: 前一 hunk 短缺时后续 @@ 仍解析为 hunk 头。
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

    // BUG-405: 目录含 " b/" 的未加引号重命名。
    expect(parseDiffGitHeader("diff --git a/dir b/old.ts b/dir b/new.ts")).toEqual({
      oldPath: "dir b/old.ts",
      newPath: "dir b/new.ts",
    });

    // BUG-406: 二进制元信息块后紧跟无 diff --git 的补丁不覆写前块。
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

    // BUG-703: 删除行无新侧对应，targetLine 为 null，避免与新增行撞号。
    const delLine = bpBlocks[1]?.lines.find((l) => l.kind === "del");
    const addLine = bpBlocks[1]?.lines.find((l) => l.kind === "add");
    expect(delLine?.oldLine).toBe(1);
    expect(delLine?.targetLine).toBeNull();
    expect(addLine?.targetLine).toBe(1);
  });
});
