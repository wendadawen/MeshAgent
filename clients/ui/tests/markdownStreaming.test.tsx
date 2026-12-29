// Markdown 流式增量分块与跨分片公式/表格回归测试：防止单换行结尾分片劈裂 `\[...\]` 公式、表格与多行块。

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Markdown } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";

afterEach(() => {
  cleanup();
});

describe("Markdown 流式分块与跨行公式", () => {
  it("分片恰好以单个换行结尾时，绝不把未闭合的 \\[...\\] 公式劈裂定稿并正确渲染 KaTeX", () => {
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
    // 结束流式后沿用已定稿块，也必须保持完整 KaTeX 块级公式渲染。
    view.rerender(<Markdown text={acc} streaming={false} />);

    expect(view.container.querySelector(".katex-display")).not.toBeNull();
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

    // 逐行（每次以单个 `\n` 结尾）流式喂入，结果必须与整篇分块完全一致。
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
