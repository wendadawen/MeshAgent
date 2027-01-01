// Markdown 流式增量分块、跨分片公式/表格与正文反引号文件路径可点击直达预览回归测试。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { looksLikeWorkspaceFileRef, Markdown } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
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
