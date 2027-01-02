// 流式长列表与长表格分组渲染：结果必须与整块解析一致，写完的组不再重复解析。
import type { ReactNode } from "react";
import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { splitGrowing } from "../src/components/markdownGrowing";
import { createStreamingBlockCache, updateStreamingBlocks } from "../src/components/markdownBlocks";

afterEach(cleanup);

// 去掉标签之间的空白，只比较用户看得见的结构与文字。
const clean = (container: Element) =>
  Array.from(container.querySelectorAll(":scope > div > div"), (md) =>
    Array.from(md.children, (c) => c.outerHTML).join(""),
  )
    .join("")
    .replace(/>\s+</g, "><")
    .replace(/\s+(?=<\/)/g, "");
const Box = (props: { children: ReactNode }) => <div>{props.children}</div>;
const intro = `${"引导段落超过流式分块阈值。".repeat(30)}\n\n`;
const items = (n: number, row: (i: number) => string) =>
  Array.from({ length: n }, (_, i) => row(i));

/** 每个流式阶段都与同样分块、但从未分组的解析结果比较。 */
function expectSame(doc: string, steps: number) {
  const cache = createStreamingBlockCache();
  updateStreamingBlocks(cache, intro);
  const grouped = render(<Markdown text={intro} streaming />, { wrapper: Box });
  for (let k = 1; k <= steps; k += 1) {
    const text = intro + doc.slice(0, Math.ceil((doc.length * k) / steps));
    grouped.rerender(<Markdown text={text} streaming={k < steps} />);
    const whole = render(
      updateStreamingBlocks(cache, text).map((block, i) => <Markdown key={i} text={block} />),
      { wrapper: Box },
    );
    expect(clean(grouped.container), `截至 ${JSON.stringify(text.slice(-40))}`).toBe(
      clean(whole.container),
    );
    whole.unmount();
  }
  grouped.unmount();
}

describe("流式长列表与长表格", () => {
  it.each([
    ["紧凑列表", items(40, (i) => `- 第 ${i} 项：**重点** 与 \`code${i}\``).join("\n")],
    ["松散列表", items(36, (i) => `- 第 ${i} 项`).join("\n\n")],
    ["有序列表从 7 开始", items(40, (i) => `${i + 7}. 步骤 ${i}`).join("\n")],
    ["嵌套与续行", items(36, (i) => `- 外层 ${i}\n  续行\n  - 内层 a\n  - 内层 b`).join("\n")],
    [
      "紧凑项里只有一项松散",
      items(36, (i) => (i === 20 ? "- 段一\n\n  段二" : `- 项 ${i}`)).join("\n"),
    ],
    ["任务列表", items(36, (i) => `- [${i % 2 ? "x" : " "}] 任务 ${i}`).join("\n")],
    ["标题后紧接列表", `结论如下：\n${items(36, (i) => `- 项 ${i}`).join("\n")}`],
    [
      "列表中途换标记",
      `${items(20, (i) => `- 甲 ${i}`).join("\n")}\n${items(20, (i) => `* 乙 ${i}`).join("\n")}`,
    ],
    [
      "对齐的表格",
      `| 序号 | 名称 |\n| ---: | :--- |\n${items(40, (i) => `| ${i} | \`m${i}\` \\| ${i} |`).join("\n")}`,
    ],
    [
      "标题后紧接表格",
      `对照表：\n| a | b |\n| --- | --- |\n${items(36, (i) => `| ${i} | x |`).join("\n")}`,
    ],
    [
      "表格后接文字",
      `| a | b |\n| --- | --- |\n${items(36, (i) => `| ${i} | x |`).join("\n")}\n\n收尾文字`,
    ],
  ])("%s：分组结果与整块解析一致", (_name, doc) => {
    expectSame(doc, 30);
  });

  it("随机拼接的列表与表格片段也一致", () => {
    let seed = 7;
    const rand = (n: number) => (seed = (seed * 48271) % 2147483647) % n;
    const pieces = [
      "- 项",
      "* 星",
      "1. 一",
      "2. 二",
      "  续行",
      "    四格",
      "",
      "",
      "| a | b |",
      "| --- | --- |",
      "| 1 | 2 |",
      "---",
      "正文",
      "  - 子项",
      "- ",
      "> 引用",
      "1) 括号",
      "- [ ] 待办",
      "+ 加号",
    ];
    for (let n = 0; n < 250; n += 1) {
      const body = Array.from({ length: 4 + rand(40) }, () =>
        rand(3) ? pieces[rand(3) ? 0 : rand(pieces.length)]! : pieces[rand(pieces.length)]!,
      ).join("\n");
      expectSame(body, 2);
    }
  });

  it("内容继续增长时，写完的组保持不变", () => {
    const rows = items(60, (i) => `- 第 ${i} 项`);
    const before = splitGrowing(rows.slice(0, 50).join("\n"));
    const after = splitGrowing(rows.join("\n"));
    expect(after!.groups.length).toBeGreaterThan(3);
    expect(after!.groups.slice(0, 3)).toEqual(before!.groups.slice(0, 3));
  });
});
