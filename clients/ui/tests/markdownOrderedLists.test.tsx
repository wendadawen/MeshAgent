import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { normalizeOrderedLists } from "../src/components/markdownLists";

afterEach(cleanup);

const MULTI_SECTION_SAMPLE = [
  "### 一、现在的整体验证与检查流程",
  "",
  "**第一段：功能验证，确保电路算得对**",
  "1. 软件模拟器与编译器自检：几秒；",
  "2. 单模块 RTL 仿真：1 到 2 分钟；",
  "3. 全片顶层 RTL 仿真：2 到 3 分钟；",
  "4. 编译电脑端 C++ 驱动：几秒；",
  "5. `hw_emu` 整卡硬件仿真：**30 到 60 分钟**。",
  "",
  "**第二段：单模块物理预检，提前拦大雷**",
  "6. 平台底座资源探针：1 到 2 分钟；",
  "7. 单模块综合与网表仿真：**15 到 25 分钟**；",
  "8. 单模块 OOC 实现：**15 到 25 分钟**；",
  "- 另有一个 3 到 4 分钟的跨层小电路预演，只有改跨层脚本时才跑。",
  "",
  "**第三段：整片物理实现与体检，最耗时的核心段**",
  "9. 整片综合：**40 到 50 分钟**；",
  "10. 整片布局加布局前后检查：**2.5 到 3 小时**；",
  "11. 整片布线加布线后体检：**3.5 到 5 小时**。",
  "",
  "**第四段：打包与真板上板**",
  "12. 固件打包生成 `.xclbin`：**25 到 35 分钟**；",
  "13. U280 真板验收：**5 到 10 分钟**。",
].join("\n");

describe("Markdown 非 1. 开头续编有序列表渲染修复", () => {
  it("多段紧贴小标题的续编列表（1..5 / 6..8 / 9..11 / 12..13）全部正确渲染为独立有序列表并保留起始编号", () => {
    const { container } = render(<Markdown text={MULTI_SECTION_SAMPLE} />);
    const ols = Array.from(container.querySelectorAll("ol"));
    expect(ols).toHaveLength(4);
    expect(ols.map((ol) => ol.getAttribute("start"))).toEqual([null, "6", "9", "12"]);
    expect(ols.map((ol) => ol.querySelectorAll(":scope > li").length)).toEqual([5, 3, 3, 2]);
    expect(container.querySelectorAll("ul > li")).toHaveLength(1);
    // 确认小标题段落本身没有把后面的 6. / 9. / 12. 吞成一行
    const paragraphs = Array.from(container.querySelectorAll("p")).map((p) => p.textContent);
    expect(paragraphs).toContain("第二段：单模块物理预检，提前拦大雷");
    expect(paragraphs).toContain("第三段：整片物理实现与体检，最耗时的核心段");
    expect(paragraphs).toContain("第四段：打包与真板上板");
  });

  it("流式增量渲染模式下同样正确拆出非 1. 开头有序列表，无段落粘连", () => {
    const { container } = render(<Markdown text={MULTI_SECTION_SAMPLE} streaming />);
    const ols = Array.from(container.querySelectorAll("ol"));
    expect(ols).toHaveLength(4);
    expect(ols.map((ol) => ol.getAttribute("start"))).toEqual([null, "6", "9", "12"]);
    expect(ols.map((ol) => ol.querySelectorAll(":scope > li").length)).toEqual([5, 3, 3, 2]);
  });

  it("普通正文后紧跟连续递增编号或冒号/加粗引导后的单项编号均正确起列表", () => {
    const src = [
      "普通说明行",
      "2. 第二步操作",
      "   续行补充",
      "3. 第三步操作",
      "",
      "下一步：",
      "4. 单项收尾",
      "",
      "**括号编号**",
      "5) 括号项一",
      "6) 括号项二",
    ].join("\n");
    const { container } = render(<Markdown text={src} />);
    const ols = Array.from(container.querySelectorAll("ol"));
    expect(ols).toHaveLength(3);
    expect(ols.map((ol) => ol.getAttribute("start"))).toEqual(["2", "4", "5"]);
    expect(ols.map((ol) => ol.querySelectorAll(":scope > li").length)).toEqual([2, 1, 2]);
  });

  it("引用块内续编列表补齐带 `>` 前缀的空行，不拆裂单个 blockquote", () => {
    const src = ["> **第二段**", "> 6. 引用内第一项", "> 7. 引用内第二项"].join("\n");
    const { container } = render(<Markdown text={src} />);
    const quotes = container.querySelectorAll("blockquote");
    expect(quotes).toHaveLength(1);
    const ol = quotes[0]?.querySelector("ol");
    expect(ol?.getAttribute("start")).toBe("6");
    expect(ol?.querySelectorAll("li")).toHaveLength(2);
  });

  it("含原始 HTML 的块经过 rehypeSanitize 后仍完整保留 ol 的 start 起始编号", () => {
    const src = [
      "<details><summary>详情</summary>",
      "",
      "**续编**",
      "6. 项六",
      "7. 项七",
      "</details>",
    ].join("\n");
    const { container } = render(<Markdown text={src} />);
    const ol = container.querySelector("ol");
    expect(ol?.getAttribute("start")).toBe("6");
    expect(ol?.querySelectorAll("li")).toHaveLength(2);
  });

  it("绝不误伤正文换行的年份数字、已有有序列表项、围栏代码块、缩进码或 HTML pre 块", () => {
    const yearProse = "In the classic novel published in\n1984. George Orwell wrote about it.";
    expect(normalizeOrderedLists(yearProse)).toBe(yearProse);
    const { container: yearBox } = render(<Markdown text={yearProse} />);
    expect(yearBox.querySelectorAll("ol")).toHaveLength(0);

    const tightList = "5. 项五\n6. 项六\n7. 项七";
    expect(normalizeOrderedLists(tightList)).toBe(tightList);

    const fenced = "```markdown\n**第二段**\n6. 不要动\n7. 也不要动\n```";
    expect(normalizeOrderedLists(fenced)).toBe(fenced);

    const htmlPre = "<pre>\n**第二段**\n6. 保持原样\n7. 保持原样\n</pre>";
    expect(normalizeOrderedLists(htmlPre)).toBe(htmlPre);

    const mathBlock = "$$\n**第二段**\n6. a + b\n7. c + d\n$$";
    expect(normalizeOrderedLists(mathBlock)).toBe(mathBlock);
  });

  it("列表内 4 空格缩进围栏代码块绝不插空行、紧密多行有序列表不变松散且跳过行内代码里的 <pre>/<!--", () => {
    const indentedFenceInList = [
      "10. 第一步：",
      "    ```markdown",
      "    **第二段**",
      "    6. 围栏内不要动",
      "    7. 围栏内也不要动",
      "    ```",
    ].join("\n");
    expect(normalizeOrderedLists(indentedFenceInList)).toBe(indentedFenceInList);

    const tightMultiLine = [
      "1. 第一步：",
      "   补充说明：",
      "2. 第二步",
      "   - 子项 A",
      "3. 第三步",
      "   **内部加粗**",
      "4. 第四步",
    ].join("\n");
    expect(normalizeOrderedLists(tightMultiLine)).toBe(tightMultiLine);

    const inlineHtmlCode = [
      "使用 `<pre>` 和 `<!--` 仅作行内示例。",
      "",
      "**续编列表**",
      "6. 仍应正常修复",
      "7. 不会误关后续修复",
    ].join("\n");
    const fixed = normalizeOrderedLists(inlineHtmlCode);
    expect(fixed).toContain("**续编列表**\n\n6. 仍应正常修复");
  });
});
