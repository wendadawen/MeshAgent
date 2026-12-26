import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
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
  vi.restoreAllMocks();
});

describe("Markdown 安全与富文本边界 (V50-227 / V50-345 / V50-350 / V50-746 / V50-747 / V50-748 / V50-751 / V50-775)", () => {
  it("resolveSafeHref 阻断编码协议、非法 %ZZ、BiDi 控制符、畸形 HTTP 与 userinfo", () => {
    expect(resolveSafeHref("javascript%3aalert(1)")).toBeNull();
    expect(resolveSafeHref("javascript%253aalert(1)")).toBeNull();
    expect(resolveSafeHref("data%3atext/html,<script>alert(1)</script>")).toBeNull();
    expect(resolveSafeHref("%2f%2fevil.com%ZZ")).toBeNull();
    expect(resolveSafeHref("https://evil.com/\u202Egpj.exe")).toBeNull();
    expect(resolveSafeHref("https://user:pass@evil.com/phish")).toBeNull();
    expect(resolveSafeHref("http:evil.com")).toBeNull();
    expect(resolveSafeHref("https:/evil.com")).toBeNull();
    expect(resolveSafeHref("https://example.com/path?a=1")).toBe("https://example.com/path?a=1");
  });

  it("looksLikeWorkspaceFileRef 拒绝零宽字符与 BiDi 覆写符", () => {
    expect(looksLikeWorkspaceFileRef("src/app.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("src/\u200Bapp.ts")).toBe(false);
    expect(looksLikeWorkspaceFileRef("src/\u202Egpj.ts")).toBe(false);
  });

  it("SafeImage 校验异步返回值并降级破图不打开灯箱", async () => {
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
    await waitFor(() => {
      expect(container.querySelector("img")).toBeNull();
    });

    rerender(
      <Markdown text="![broken](https://example.com/missing.png)" onPreviewImage={onPreview} />,
    );
    const img = container.querySelector("img")!;
    fireEvent.error(img);
    expect(container.textContent).toContain("图片加载失败：broken");
    expect(onPreview).not.toHaveBeenCalled();
  });

  it("原始 HTML span.math-inline 不触发 KaTeX 且 KaTeX 限制 maxSize", () => {
    const { container } = render(
      <Markdown text={'x $a$ <span class="math-inline">\\rule{99em}{99em}</span>'} />,
    );
    expect(container.querySelectorAll(".katex").length).toBe(1);

    const dos = render(<Markdown text={"$$\\rule{999999em}{999999em}$$"} />);
    const renderedHtml = dos.container.querySelector(".katex-html")?.innerHTML ?? "";
    expect(renderedHtml).toContain("10em");
    expect(renderedHtml).not.toContain("999999em");
  });

  it("多条消息渲染相同脚注与 id 不产生重复全局 DOM id", () => {
    const { container } = render(
      <>
        <Markdown text={"内容A[^1]\n\n[^1]: 脚注A"} />
        <Markdown text={"内容B[^1]\n\n[^1]: 脚注B"} />
      </>,
    );
    const ids = Array.from(container.querySelectorAll("[id]")).map((el) => el.id);
    expect(ids.length).toBeGreaterThan(0);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it("detectCodeLanguage 忽略原型链属性名", () => {
    expect(detectCodeLanguage("constructor")).toBeNull();
    expect(detectCodeLanguage("toString")).toBeNull();
    expect(detectCodeLanguage("file.__proto__")).toBeNull();
    expect(detectCodeLanguage("app.ts")).toBe("typescript");
  });

  it("katexCopy 不折叠 <pre> 代码块内的连续空行", () => {
    const host = document.createElement("div");
    host.innerHTML =
      '<span class="katex"><span class="katex-mathml"><annotation encoding="application/x-tex">x^2</annotation></span></span><pre>a\n\n\nb</pre>';
    document.body.appendChild(host);
    const range = document.createRange();
    range.selectNodeContents(host);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(range);
    const out = extractLatexSelectionText(host);
    sel.removeAllRanges();
    host.remove();
    expect(out).toContain("a\n\n\nb");
    expect(out).toContain("$x^2$");
  });
});

describe("流式分块、HTML 保护与公式性能 (V50-203 / V50-220 / V50-222 / V50-349 / V50-749)", () => {
  it("保护 <table>、忽略 <pre> 内 <details>、不将 <details/> 视作自闭合并识别 3 行跨行定义", () => {
    const tableMd = "<table>\n<tr><td>1</td></tr>\n\n<tr><td>2</td></tr>\n</table>\n\n后文";
    const tableBlocks = splitStreamingBlocks(tableMd);
    expect(tableBlocks).toHaveLength(2);
    expect(tableBlocks[0]).toContain("</table>");

    const preMd = "<pre>\n<details>\ninside\n</pre>\n\n独立段落";
    const preBlocks = splitStreamingBlocks(preMd);
    expect(preBlocks).toHaveLength(2);

    expect(scanDetailsDepth("<details/>", 0)).toBe(1);
    expect(scanDetailsDepth("\\`<details>\\`", 0)).toBe(1);

    const multilineDef = "[a\nb\nc]: https://example.com\n\n正文";
    expect(hasCrossBlockDefinitions(multilineDef)).toBe(true);
  });

  it("未闭合围栏流式追加与大量未闭合 [ 均为线性时间复杂度", () => {
    const cache = createStreamingBlockCache();
    let buf = "```ts\n";
    const t0 = performance.now();
    for (let i = 0; i < 300; i += 1) {
      buf += `const x${i} = ${i};\n`;
      updateStreamingBlocks(cache, buf);
    }
    const elapsedFence = performance.now() - t0;
    expect(elapsedFence).toBeLessThan(1000);
    expect(cache.blocks).toHaveLength(1);

    const brackets = "[".repeat(8000) + " \\(a+b\\)";
    const t1 = performance.now();
    const out = normalizeMathDelimiters(brackets);
    const elapsedMath = performance.now() - t1;
    expect(elapsedMath).toBeLessThan(500);
    expect(out).toContain("$$a+b$$");
  });
});
