// 数学公式线性扫描、Diff 搜索上限与分批挂载、Mermaid SVG 节点上限、有序列表与链接安全回归测试。
// Mermaid 超限降级、SVG 非 <a> 外链拦截、有序列表有界前瞻、carousel 脚注 ID 隔离、SafeLink 与控制字符拒收。

import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  collectSplitSearchMatches,
  collectUnifiedSearchMatches,
  MAX_DIFF_SEARCH_MATCHES,
} from "../src/components/diffContext";
import { DiffLines } from "../src/components/DiffLines";
import { InlineSearchBar } from "../src/components/InlineSearchBar";
import { Markdown } from "../src/components/Markdown";
import { normalizeOrderedLists } from "../src/components/markdownLists";
import {
  isSafeImageUrl,
  LOCAL_FILE_URI_RE,
  looksLikeWorkspaceFileRef,
  rehypeProtectLocalLinks,
  resolveSafeHref,
  safeUrlTransform,
} from "../src/components/markdownSecurity";
import { MermaidBlock } from "../src/components/MermaidBlock";
import { MAX_SVG_SANITIZE_NODES, sanitizeSvgTree, SVG_NS } from "../src/components/mermaidSanitize";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
  mermaidMock.render.mockReset();
  vi.restoreAllMocks();
});

describe("核心渲染、公式与 URL 安全回归", () => {
  it("remarkSafeMath scanMarkdownLinkEnd 线性处理 20,000 个 `[` 并保留合法链接跳过", () => {
    const evil = `${"[".repeat(20_000)}](x) \\(y\\)`;
    const out = normalizeMathDelimiters(evil);
    expect(out.endsWith("](x) $$y$$")).toBe(true);

    // 嵌套方括号合法链接内部的 `\(x\)` 仍应被跳过不被改写。
    const nested = "[outer [inner]](https://example.com/\\(x\\)) and \\(z\\)";
    expect(normalizeMathDelimiters(nested)).toBe(
      "[outer [inner]](https://example.com/\\(x\\)) and $$z$$",
    );

    // 10,000+ 未闭合括号经段落级 parenPairs 预配表 O(N) 线性完成，不触发二次方冻结。
    const unclosedParens = `${"[]((".repeat(10_000)}) \\(x\\)`;
    expect(normalizeMathDelimiters(unclosedParens).endsWith(") $$x$$")).toBe(true);

    // LIFO 反向 closeBracket（k=8000 / 16000）不再击穿缓存重扫 parenPairs，保持线性输出。
    for (const k of [8_000, 16_000]) {
      const lifoEvil = `${"[".repeat(k)}${"](".repeat(k)}\\(x\\)`;
      expect(normalizeMathDelimiters(lifoEvil).endsWith("$$x$$")).toBe(true);
    }

    // 多段落均无 `](`/`][` 时区间倒扫不越过段首，避免退扫到索引 0 的 Θ(N²)。
    const multiParaEvil = `](\n\n${"[a]\n\n".repeat(16_000)}\\(x\\)`;
    expect(normalizeMathDelimiters(multiParaEvil).endsWith("$$x$$")).toBe(true);

    // 段落内引用式链接 `][` 不清空 parenPairs，后续同行/跨行 `\(x\)` 正常处理。
    const refThenLink = "[a][ref] [b](https://example.com/\\(skip\\)) \\(ok\\)";
    expect(normalizeMathDelimiters(refThenLink)).toBe(
      "[a][ref] [b](https://example.com/\\(skip\\)) $$ok$$",
    );
  });

  it("Diff 搜索上限 5,000 + UI 截断提示；split 非换行大文件分批挂载", () => {
    const line = {
      kind: "add" as const,
      oldLine: null,
      newLine: 1,
      text: `+${"a".repeat(6_000)}`,
      targetLine: 1,
    };
    const unifiedHits = collectUnifiedSearchMatches([{ rowKey: "r0", line }], "a");
    expect(unifiedHits).toHaveLength(MAX_DIFF_SEARCH_MATCHES);

    const splitHits = collectSplitSearchMatches(
      [
        [
          {
            kind: "pair",
            key: "p0",
            left: null,
            right: line,
            leftIdx: null,
            rightIdx: 0,
            wordDiff: null,
          },
        ],
      ],
      "a",
    );
    expect(splitHits).toHaveLength(MAX_DIFF_SEARCH_MATCHES);

    render(
      <InlineSearchBar
        floating
        preserveSpaces
        query="a"
        total={MAX_DIFF_SEARCH_MATCHES}
        truncated
        activeIndex={0}
        placeholder="查找 Diff…"
        inputAriaLabel="在 Diff 内查找"
        barAriaLabel="Diff 内搜索"
        onChange={vi.fn()}
        onPrev={vi.fn()}
        onNext={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.getByText(`1 / ${MAX_DIFF_SEARCH_MATCHES}+`)).toBeTruthy();
    cleanup();

    const bigDiff = [
      "diff --git a/big.ts b/big.ts",
      "--- a/big.ts",
      "+++ b/big.ts",
      "@@ -1,500 +1,500 @@",
      ...Array.from({ length: 500 }, (_, i) => `+const v${i} = ${i};`),
    ].join("\n");
    const { container } = render(<DiffLines diff={bigDiff} variant="pane" layout="split" />);
    const renderedAdds = container.querySelectorAll('[data-diff-kind="add"]').length;
    expect(renderedAdds).toBeGreaterThan(0);
    expect(renderedAdds).toBeLessThanOrEqual(200);
  });

  it("MermaidBlock 对超出 MAX_SVG_SANITIZE_NODES 的 SVG 降级显示源码而非空 svg 壳", async () => {
    const bombSvg = `<svg xmlns="${SVG_NS}">${"<rect/>".repeat(MAX_SVG_SANITIZE_NODES + 1)}</svg>`;
    mermaidMock.render.mockResolvedValue({ svg: bombSvg });

    const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
    await screen.findByText("语法待完善 · 已显示源码");
    expect(container.querySelector('[class*="canvas"]')).toBeNull();
  });

  it("sanitizeSvgTree 仅允许 <a> 使用外部 https href，其余 SVG 元素仅允许 #fragment", () => {
    const markup = [
      `<svg id="mmd-href" xmlns="${SVG_NS}" xmlns:xlink="http://www.w3.org/1999/xlink">`,
      `<a id="ok-a" href="https://example.com/doc"><text>ok</text></a>`,
      `<filter id="f1" href="https://evil.test/f.svg" xlink:href="https://evil.test/f2.svg"/>`,
      `<pattern id="p1" href="https://evil.test/p.svg"/>`,
      `<linearGradient id="g1" href="#baseGrad" xlink:href="https://evil.test/g.svg"/>`,
      `<textPath id="tp1" href="#path1" xlink:href="https://evil.test/t.svg">t</textPath>`,
      `<mpath id="mp1" href="https://evil.test/m.svg"/>`,
      `<cursor id="c1" href="https://evil.test/c.svg"/>`,
      `</svg>`,
    ].join("");
    const svg = new DOMParser().parseFromString(markup, "image/svg+xml").documentElement;
    expect(sanitizeSvgTree(svg, "mmd-href")).toBe(true);
    expect(svg.querySelector("#ok-a")?.getAttribute("href")).toBe("https://example.com/doc");
    expect(svg.querySelector("#f1")?.getAttribute("href")).toBeNull();
    expect(svg.querySelector("#f1")?.getAttribute("xlink:href")).toBeNull();
    expect(svg.querySelector("#p1")?.getAttribute("href")).toBeNull();
    expect(svg.querySelector("#g1")?.getAttribute("href")).toBe("#baseGrad");
    expect(svg.querySelector("#g1")?.getAttribute("xlink:href")).toBeNull();
    expect(svg.querySelector("#tp1")?.getAttribute("href")).toBe("#path1");
    expect(svg.querySelector("#tp1")?.getAttribute("xlink:href")).toBeNull();
    expect(svg.querySelector("#mp1")?.getAttribute("href")).toBeNull();
    expect(svg.querySelector("#c1")?.getAttribute("href")).toBeNull();
  });

  it("normalizeOrderedLists 对交替分隔符逐级缩进长输入保持有界确定性输出", () => {
    const lines = ["Lead:"];
    for (let i = 0; i < 400; i += 1) {
      lines.push(`${" ".repeat(i)}2${i % 2 === 0 ? "." : ")"} item`);
    }
    const out = normalizeOrderedLists(lines.join("\n"));
    expect(out).toContain("Lead:\n\n2. item");
    expect(out).toContain("item");
  });

  it("carousel 多幻灯片脚注 ID 唯一隔离；SafeLink 无 onOpenLink 时阻断相对路径原生跳转", () => {
    const md = [
      "```carousel",
      "第一页[^1]",
      "",
      "[^1]: 第一页注",
      "<!-- slide -->",
      "第二页[^1]",
      "",
      "[^1]: 第二页注",
      "```",
      "",
      "[相对](./secret.md) [外链](https://example.com) [邮件](mailto:a@b.c) [电话](tel:123) [锚点](#sec)",
    ].join("\n");
    const { container } = render(<Markdown text={md} />);
    const ids = Array.from(container.querySelectorAll("[id]")).map((el) => el.id);
    expect(ids.length).toBeGreaterThanOrEqual(4);
    expect(new Set(ids).size).toBe(ids.length);

    const relLink = screen.getByText("相对") as HTMLAnchorElement;
    expect(relLink.getAttribute("href")).toBeNull();
    const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true });
    relLink.dispatchEvent(clickEv);
    expect(clickEv.defaultPrevented).toBe(true);

    expect(screen.getByText("外链").getAttribute("href")).toBe("https://example.com");
    expect(screen.getByText("邮件").getAttribute("href")).toBe("mailto:a@b.c");
    expect(screen.getByText("锚点").getAttribute("href")).toMatch(/^#.*-sec$/);
    // rehypeSanitize 默认白名单不含 tel:，而 resolveSafeHref 仍允许 tel:。
    expect(resolveSafeHref("tel:123")).toBe("tel:123");
  });

  it("resolveSafeHref / isSafeImageUrl / safeUrlTransform 放行首尾 ASCII 空白并严格拒绝内嵌控制符、BOM、\\v 与 BiDi", () => {
    expect(resolveSafeHref("\n  https://example.com\n")).toBe("https://example.com");
    expect(safeUrlTransform("\n  https://example.com\n", "href")).toBe("https://example.com");
    expect(isSafeImageUrl("\thttps://example.com/a.png\n")).toBe("https://example.com/a.png");

    for (const bad of [
      "https://good.com\n.evil.com",
      "https://good.com\r\n/path",
      "https://good.com\t/path",
      "https://good.com\u0000/x",
      "https://good.com\u007f/x",
      "\uFEFFhttps://example.com",
      "\u0000https://example.com",
      "\vhttps://example.com",
      "\u202Ehttps://example.com",
      "https://example.com/\u00adpath",
      "https://example.com/\u2028path",
      "https://example.com/\u2029path",
      "https://example.com/\u2060path",
    ]) {
      expect(resolveSafeHref(bad), bad).toBeNull();
      expect(isSafeImageUrl(bad), bad).toBeNull();
      expect(safeUrlTransform(bad, "href"), bad).toBe("");
    }
    expect(resolveSafeHref("https://example.com/ok")).toBe("https://example.com/ok");

    // rehypeProtectLocalLinks 对含控制/BiDi/软连字符/行分隔符/WJ 的本地路径与 data:image 不予剥离包装，交由下游 fail-closed 拒收。
    const badLocal = "C:\\dir\u2028\\secret.ts";
    const badDataImg = "data:image/png;base64,iVBOR\u2060w0KGgo=";
    const okLocal = "\n  C:\\dir\\ok.ts  \n";
    const okDataImg = "\t data:image/png;base64,iVBORw0KGgo= \n";
    const tree = {
      type: "root",
      children: [
        { type: "element", tagName: "a", properties: { href: badLocal }, children: [] },
        { type: "element", tagName: "img", properties: { src: badDataImg }, children: [] },
        { type: "element", tagName: "a", properties: { href: okLocal }, children: [] },
        { type: "element", tagName: "img", properties: { src: okDataImg }, children: [] },
      ],
    };
    rehypeProtectLocalLinks()(tree);
    expect(tree.children[0]!.properties?.href).toBe(badLocal);
    expect(safeUrlTransform(String(tree.children[0]!.properties?.href), "href")).toBe("");
    expect(resolveSafeHref(String(tree.children[0]!.properties?.href))).toBeNull();

    expect(tree.children[1]!.properties?.src).toBe(badDataImg);
    expect(safeUrlTransform(String(tree.children[1]!.properties?.src), "src")).toBe("");
    expect(isSafeImageUrl(String(tree.children[1]!.properties?.src))).toBeNull();

    expect(tree.children[2]!.properties?.href).toBe("file://mesh-local/C:\\dir\\ok.ts");
    expect(tree.children[3]!.properties?.src).toBe(
      "file://mesh-data-img/data:image/png;base64,iVBORw0KGgo=",
    );

    // looksLikeWorkspaceFileRef 拦 \u00ad / \u2060；LOCAL_FILE_URI_RE 与入口拒收 file://mesh-data-img/...。
    expect(looksLikeWorkspaceFileRef("src/a\u00adb.ts")).toBe(false);
    expect(looksLikeWorkspaceFileRef("src/a\u2060b.ts")).toBe(false);
    expect(LOCAL_FILE_URI_RE.test("file://mesh-data-img/data:image/png;base64,a")).toBe(false);
    expect(LOCAL_FILE_URI_RE.test("file://mesh-local/C:\\a.ts")).toBe(false);
    expect(resolveSafeHref("file://mesh-data-img/data:image/png;base64,a")).toBeNull();
    expect(safeUrlTransform("file://mesh-data-img/data:image/png;base64,a", "href")).toBe("");
    expect(LOCAL_FILE_URI_RE.test("file:///tmp/demo.txt")).toBe(true);
  });
});
