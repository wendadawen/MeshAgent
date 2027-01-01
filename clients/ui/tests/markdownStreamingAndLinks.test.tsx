// Markdown 流式增量分块、跨分片公式/表格与正文反引号文件路径可点击直达预览回归测试。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { looksLikeWorkspaceFileRef, Markdown } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  scanDetailsDepth,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
import { normalizeOrderedLists } from "../src/components/markdownLists";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { handleMarkdownLink } from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import { testSession } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("Markdown 流式分块与跨行公式", () => {
  it("分片恰好以单个换行结尾时，绝不把未闭合的 \\[...\\] 公式劈裂定稿并正确渲染 KaTeX", async () => {
    const prefix = `${"前文说明内容，用来越过 320 字符的流式分块阈值。".repeat(20)}\n\n`;
    const deltas = [
      prefix,
      "## 6. 批处理后为什么平均延迟更低？\n\n我们可以用一个简单的公式判断：\n",
      "\n\\[\n平均",
      "单请求耗时=\n\\frac",
      "{调度开销+批量计算耗时}{单批完成请求数}\n",
      "\\]\n\n只要单批吞吐的相对增幅超过单批耗时的相对增幅，平均延迟就会下降。",
    ];

    let acc = "";
    const view = render(<Markdown text="" streaming />);
    for (const d of deltas) {
      acc += d;
      view.rerender(<Markdown text={acc} streaming />);
    }
    view.rerender(<Markdown text={acc} streaming={false} />);

    await waitFor(() => expect(view.container.querySelector(".katex-display")).not.toBeNull());
    expect(view.container.querySelector(".katex-html .mfrac")).not.toBeNull();
    const paragraphs = [...view.container.querySelectorAll("p")].map((p) => p.textContent ?? "");
    expect(paragraphs.some((text) => text.includes("\\frac") || text.trim() === "]")).toBe(false);
  });

  it("跨行 \\[...\\] 内部含空行或 \\\\[6pt] 换行间距时保持整块，且行内反引号 `\\[` 不误开公式块", () => {
    const src = [
      "行内示例 `\\[` 不应触发跨行公式。",
      "",
      "\\[",
      "a = 1 \\\\[6pt]",
      "",
      "b = \\frac{1}{2}",
      "\\]",
      "",
      "> $$",
      "> c = 3",
      ">",
      "> d = 4",
      "> $$",
      "",
      "正文收尾",
    ].join("\n");

    const expected = splitStreamingBlocks(src).map((b) => normalizeMathDelimiters(b));
    expect(expected).toHaveLength(4);
    expect(expected[1]).toContain("$$");
    expect(expected[1]).toContain("b = \\frac{1}{2}");
    expect(expected[2]).toContain("> $$");
    expect(expected[2]).toContain("> d = 4");

    const cache = createStreamingBlockCache();
    const lines = src.split("\n");
    let acc = "";
    for (let i = 0; i < lines.length; i += 1) {
      acc += lines[i] + (i < lines.length - 1 ? "\n" : "");
      updateStreamingBlocks(cache, acc);
    }
    expect(cache.blocks).toEqual(expected);
  });

  it("流式逐行吐出 Markdown 表格时，每行末尾单换行不会把表格劈成普通段落", () => {
    const lead = `${"表格前的引导段落，用于超过流式分块阈值。".repeat(20)}\n\n`;
    const rows = [
      lead,
      "| 方案 | 耗时 |\n",
      "| --- | --- |\n",
      "| 方案 A | 8.915 ms |\n",
      "| 方案 B | 9.318 ms |\n",
      "\n表格后说明",
    ];
    let acc = "";
    const view = render(<Markdown text="" streaming />);
    for (const chunk of rows) {
      acc += chunk;
      view.rerender(<Markdown text={acc} streaming />);
    }
    view.rerender(<Markdown text={acc} streaming={false} />);

    expect(view.container.querySelector("table")).not.toBeNull();
    expect(view.container.querySelectorAll("tbody tr")).toHaveLength(2);
  });

  it("逐字打字机平滑吐字（命中任意字符与单换行边界）时，表格与跨行公式分块结果与整篇完全一致", () => {
    const doc = [
      "## 三、多级缓存存储分层",
      "",
      "| 层级 | 定位 | 关键机制与工程边界 |",
      "| :--- | :--- | :--- |",
      "| **L1 内存** | 热层 | 异步预取（`40.5 → 12.3 ms`），在途并发先限 `2～4`。 |",
      "| **L2 本地磁盘** | 温层 | 按块落盘并校验摘要，命中时直接零拷贝读取。 |",
      "| **L3 对象存储** | 冷层 | 批量归档上传，写入完成并标记就绪后才对外可读。 |",
      "",
      "\\[",
      "y = \\frac{a + b}{c}",
      "\\]",
      "",
      "- **分层收益**：兼顾低延迟与低存储成本。",
    ].join("\n");

    const expected = splitStreamingBlocks(doc).map((b) => normalizeMathDelimiters(b));
    const cache = createStreamingBlockCache();
    for (let len = 1; len <= doc.length; len += 1) {
      updateStreamingBlocks(cache, doc.slice(0, len));
    }
    expect(cache.blocks).toEqual(expected);
  });

  it("流式尾部快路径同帧新开代码围栏时，仍对围栏前文执行 normalizeMarkdownBlock", () => {
    const cache = createStreamingBlockCache();
    updateStreamingBlocks(cache, "公式 \\(x + y");
    const next = updateStreamingBlocks(
      cache,
      "公式 \\(x + y\\)\n```ts\nconst raw = '\\\\(keep\\\\)';\n",
    );
    expect(next).toHaveLength(1);
    expect(next[0]).toContain("$$x + y$$");
    expect(next[0]).toContain("const raw = '\\\\(keep\\\\)';");

    const cacheList = createStreamingBlockCache();
    updateStreamingBlocks(cacheList, "**第二段**\n6. 项六");
    const nextList = updateStreamingBlocks(
      cacheList,
      "**第二段**\n6. 项六\n7. 项七\n```md\n**标题**\n8. 不动\n",
    );
    expect(nextList[0]).toContain("**第二段**\n\n6. 项六\n7. 项七");
    expect(nextList[0]).toContain("```md\n**标题**\n8. 不动");
  });

  it("跨 chunk 逐字拆分闭合围栏时回退完整扫描，不永久粘连在未闭合快路径", () => {
    const cache = createStreamingBlockCache();
    let acc = "```ts\nconst a = 1;\n";
    updateStreamingBlocks(cache, acc);
    for (const ch of ["`", "`", "`", "\n", "\n", "后续正文 \\(x\\)"]) {
      acc += ch;
      updateStreamingBlocks(cache, acc);
    }
    expect(cache.lastTailFence).toBeNull();
    expect(cache.blocks).toHaveLength(2);
    expect(cache.blocks[1]).toBe("后续正文 $$x$$");
  });
});

describe("正文反引号文件路径识别与直达跳转", () => {
  it("准确识别合法工作区路径与行号范围，同时排除纯后缀、对象属性、方法、域名与非法字符", () => {
    expect(looksLikeWorkspaceFileRef("clients/ui/src/views/workspace/FilesTab.tsx")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:210")).toBe(true);
    expect(looksLikeWorkspaceFileRef("crates/server/src/workspace/files.rs:10-25")).toBe(true);
    expect(looksLikeWorkspaceFileRef("src/main.rs:10-20")).toBe(true);
    expect(looksLikeWorkspaceFileRef("a/b.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Cargo.toml")).toBe(true);
    expect(looksLikeWorkspaceFileRef("package.json")).toBe(true);
    expect(looksLikeWorkspaceFileRef("README.md")).toBe(true);
    expect(looksLikeWorkspaceFileRef("README.md#L12-L20")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Makefile")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Makefile:42")).toBe(true);
    expect(looksLikeWorkspaceFileRef("Dockerfile:15")).toBe(true);
    expect(looksLikeWorkspaceFileRef("LICENSE")).toBe(true);
    expect(looksLikeWorkspaceFileRef("vite.config.ts")).toBe(true);
    expect(looksLikeWorkspaceFileRef("FilesTab.module.css")).toBe(true);
    expect(looksLikeWorkspaceFileRef("C:/proj/app.ts:12")).toBe(true);

    for (const extOnly of [
      ".rs",
      ".ts",
      ".js",
      ".py",
      ".go",
      ".json",
      ".env",
      ".lock",
      "src/.rs",
      "src/.env",
    ]) {
      expect(looksLikeWorkspaceFileRef(extOnly)).toBe(false);
    }
    for (const nonFile of [
      "console.log",
      "process.env",
      "import.meta.env",
      "res.json",
      "history.go",
      "mutex.lock",
      "rect.h",
      "docs.rs",
      "tokio.rs",
      "bun.sh",
      "event.ts",
      "node.js",
      "v0.7.3",
      "cargo test -p mesh-server",
      "https://example.com/a.ts",
      "../secret.env",
      "foo(a.ts)",
      "arr[0].ts",
      "{a.ts}",
      "a.ts;",
      "a.ts,b.ts",
      "x=a.ts",
      "user@host.rs",
      "std::fs::read",
      "foo:bar.ts",
      "a.ts:bar",
      "a.ts:10:20:30",
    ]) {
      expect(looksLikeWorkspaceFileRef(nonFile)).toBe(false);
    }
  });

  it("Markdown 将行内路径反引号与带行范围的链接均正确渲染，不误触对象属性、围栏代码块与既有链接", () => {
    const onOpenLink = vi.fn();
    const md = [
      "请看 `crates/server/src/workspace/files.rs:10-25`、`process.env`、`docs.rs` 和 `console.log`，",
      "以及 [`Cargo.toml`](Cargo.toml:10-25)、[README](README.md:L12-L20)、[构建](Makefile:42)。",
      "",
      "```",
      "crates/server/src/lib.rs",
      "```",
    ].join("\n");

    const { container } = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    const pathBtn = screen.getByRole("button", {
      name: "crates/server/src/workspace/files.rs:10-25",
    });
    fireEvent.click(pathBtn);
    expect(onOpenLink).toHaveBeenCalledWith("crates/server/src/workspace/files.rs:10-25");

    expect(screen.queryByRole("button", { name: "process.env" })).toBeNull();
    expect(screen.queryByRole("button", { name: "docs.rs" })).toBeNull();
    expect(screen.queryByRole("button", { name: "console.log" })).toBeNull();
    expect(screen.queryByRole("button", { name: "crates/server/src/lib.rs" })).toBeNull();

    const cargoLink = container.querySelector('a[href="Cargo.toml:10-25"]');
    const readmeLink = container.querySelector('a[href="README.md:L12-L20"]');
    const makeLink = container.querySelector('a[href="Makefile:42"]');
    expect(cargoLink).toBeTruthy();
    expect(cargoLink?.querySelector("button")).toBeNull();
    expect(readmeLink).toBeTruthy();
    expect(makeLink).toBeTruthy();

    fireEvent.click(readmeLink!);
    expect(onOpenLink).toHaveBeenCalledWith("README.md:L12-L20");
    fireEvent.click(cargoLink!);
    expect(onOpenLink).toHaveBeenCalledWith("Cargo.toml:10-25");
    fireEvent.click(makeLink!);
    expect(onOpenLink).toHaveBeenCalledWith("Makefile:42");
  });

  it("handleMarkdownLink 解析冒号行范围 files.rs:10-25 并发出带起止行号的文件打开请求", () => {
    useMesh.setState({
      sessions: [
        testSession({
          id: "s-1",
          title: "测试",
          model: "gpt-5.4",
          permission: "auto",
          created_at: 1000,
          updated_at: 1000,
        }),
      ],
      fileOpenRequest: null,
      panels: {},
    });

    handleMarkdownLink("s-1", "crates/server/src/workspace/files.rs:10-25");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s-1",
      path: "crates/server/src/workspace/files.rs",
      line: 10,
      endLine: 25,
    });
  });

  it("保护路径与魔术名中的双下划线（如 __init__.py）不被误解析为加粗，同时保留正常 __加粗__ 语义", () => {
    const onOpenLink = vi.fn();
    const md = [
      "且 [hy_v4_next_v2/__init__.py](file:///repo/hy_v4_next_v2/__init__.py) 与 [__init__.py](file:///repo/__init__.py) 以及 pkg/__pycache__/a.py、self.__init__() 只做导出。",
      "",
      "This is __important__. 以及 [__重要文档__](https://example.com) 仍保持加粗。",
    ].join("\n");

    const { container } = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    const links = Array.from(container.querySelectorAll("a"));
    expect(links[0]?.textContent).toBe("hy_v4_next_v2/__init__.py");
    expect(links[0]?.querySelector("strong")).toBeNull();
    expect(links[1]?.textContent).toBe("__init__.py");
    expect(links[1]?.querySelector("strong")).toBeNull();
    expect(container.textContent).toContain("pkg/__pycache__/a.py");
    expect(container.textContent).toContain("self.__init__()");

    const strongs = Array.from(container.querySelectorAll("strong")).map((el) => el.textContent);
    expect(strongs).toEqual(["important", "重要文档"]);
    expect(links[2]?.querySelector("strong")?.textContent).toBe("重要文档");
  });
});

describe("流式分块、HTML 保护、公式状态机与大输入", () => {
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

  it("未闭合围栏、大量未闭合 [、50KB 反斜杠与 40KB 空白公式均为确定性输出", () => {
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

  it("normalizeOrderedLists 对交替分隔符逐级缩进长输入保持有界确定性输出", () => {
    const lines = ["Lead:"];
    for (let i = 0; i < 400; i += 1) {
      lines.push(`${" ".repeat(i)}2${i % 2 === 0 ? "." : ")"} item`);
    }
    const out = normalizeOrderedLists(lines.join("\n"));
    expect(out).toContain("Lead:\n\n2. item");
    expect(out).toContain("item");
  });

  it("markdownBlocks 与 Markdown 流式保护松散列表/缩进续段，且无 Mermaid 时结束流式收敛单树定稿", () => {
    const looseDoc = [
      `${"前导说明文字用于越过流式 320 字符分块阈值。".repeat(20)}`,
      "",
      "1. 第一步说明",
      "",
      "   两空格后的缩进续段",
      "",
      "    四空格续段也不得在流式期误劈成顶层代码块",
      "",
      "2. 第二步说明",
      "",
      "结尾普通段落。",
    ].join("\n");

    // 松散列表/缩进续段已由 splitStreamingBlocks 保持单块，不触发跨块引用定义误判；仅真实引用/脚注定义返回 true。
    expect(hasCrossBlockDefinitions(looseDoc)).toBe(false);
    expect(hasCrossBlockDefinitions("参见 [ref]\n\n[ref]: https://example.com")).toBe(true);
    expect(
      hasCrossBlockDefinitions("普通首段\n\n```ts\n  const x = 1;\n\n  const y = 2;\n```"),
    ).toBe(false);

    const fullSplit = splitStreamingBlocks(looseDoc);
    expect(fullSplit).toHaveLength(3);
    expect(fullSplit[1]).toContain("1. 第一步说明");
    expect(fullSplit[1]).toContain("四空格续段");
    expect(fullSplit[1]).toContain("2. 第二步说明");

    const cache = createStreamingBlockCache();
    for (let len = 1; len <= looseDoc.length; len += 1) {
      updateStreamingBlocks(cache, looseDoc.slice(0, len));
    }
    expect(cache.blocks).toEqual(fullSplit.map((b) => normalizeMathDelimiters(b)));

    // 流式期间与流式结束后均保持单个 <ol> 且原地保留 sticky 块不整棵卸载重挂，定稿 DOM 结构与直接挂载一致
    const streamed = render(<Markdown text={looseDoc} streaming />);
    const olBeforeFinish = streamed.container.querySelector("ol");
    expect(streamed.container.querySelectorAll("ol")).toHaveLength(1);
    expect(streamed.container.querySelectorAll("ol > li")).toHaveLength(2);

    streamed.rerender(<Markdown text={looseDoc} streaming={false} />);
    expect(streamed.container.querySelector("ol")).toBe(olBeforeFinish);
    const normalizeHtml = (html: string) => html.replace(/>\s+</g, "><");
    const streamedHtml = normalizeHtml(streamed.container.innerHTML);
    streamed.unmount();
    const fresh = render(<Markdown text={looseDoc} />);
    expect(normalizeHtml(fresh.container.innerHTML)).toBe(streamedHtml);
  });

  it("remarkSafeMath 跳过闭合 $$ 区间、校验偶反斜杠排除 \\\\[6pt]，并过滤行内数字引用与裸中文 \\[...\\]", async () => {
    const md = [
      "$$",
      "a = 1 \\\\[6pt]",
      "b = 2",
      "$$",
      "",
      "散文中的换行记号 \\\\[6pt] 与转义括号 \\\\(不是公式\\\\) 绝不跨段吞噬后文 arr\\] 或 end\\)。",
      "",
      "参见文献 \\[1\\]、\\[2, 3\\] 及参数 \\[仅限测试环境说明\\]，满足行内公式 \\[E = mc^2\\] 与偶反斜杠 \\\\\\[x + y = 1\\]。",
    ].join("\n");

    const { container } = render(<Markdown text={md} />);
    await waitFor(() => expect(container.querySelectorAll(".katex-display")).toHaveLength(3));
    expect(container.querySelector(".katex-error")).toBeNull();
    const text = container.textContent ?? "";
    expect(text).toContain("散文中的换行记号");
    expect(text).toContain("参见文献 [1]、[2, 3] 及参数 [仅限测试环境说明]");
  });
});
