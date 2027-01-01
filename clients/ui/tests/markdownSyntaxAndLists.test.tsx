// 语法高亮语言识别、语义增强与缩进参考线、非 1. 开头续编有序列表回归测试。

import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { normalizeOrderedLists } from "../src/components/markdownLists";
import { detectCodeLanguage, ensureSyntaxLanguage, syntaxLowlight } from "../src/components/syntax";
import { computeLineIndents, detectIndentStep } from "../src/components/syntaxEnhance";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { testFile as makeFile } from "./fixtures/domain";

afterEach(cleanup);

describe("语法高亮语言识别与方言支持", () => {
  it("覆盖 XPU/CUDA/HIP/C++ 头文件、构建脚本、配置、Shebang 与未知核函数兜底", () => {
    expect(detectCodeLanguage("csrc/vector_add.xpu")).toBe("cpp");
    expect(detectCodeLanguage("csrc/flash_attn.cu")).toBe("cpp");
    expect(detectCodeLanguage("csrc/flash_attn.cuh")).toBe("cpp");
    expect(detectCodeLanguage("csrc/rocm_moe.hip")).toBe("cpp");
    expect(detectCodeLanguage("kernels/gemm.metal")).toBe("cpp");
    expect(detectCodeLanguage("include/cluster.h")).toBe("cpp");
    expect(detectCodeLanguage("CMakeLists.txt")).toBe("cmake");
    expect(detectCodeLanguage("docker/Dockerfile.xpu")).toBe("dockerfile");
    expect(detectCodeLanguage("Containerfile")).toBe("dockerfile");
    expect(detectCodeLanguage("api/service.proto")).toBe("protobuf");
    expect(detectCodeLanguage("shaders/blur.wgsl")).toBe("glsl");
    expect(detectCodeLanguage("ir/fusion.mlir")).toBe("llvm");
    expect(detectCodeLanguage("kernels/gemm.ptx")).toBe("x86asm");
    expect(detectCodeLanguage("Cargo.lock")).toBe("ini");
    expect(detectCodeLanguage(".env.local")).toBe("bash");
    expect(detectCodeLanguage("BUILD")).toBe("python");
    expect(detectCodeLanguage("BUILD.bazel")).toBe("python");
    expect(detectCodeLanguage("scripts/run", "#!/usr/bin/env python3\nprint(1)\n")).toBe("python");
    expect(detectCodeLanguage("scripts/build", "#!/bin/bash\necho ok\n")).toBe("bash");
    expect(detectCodeLanguage("kernels/custom.dcu", '#include "dcu/runtime.h"\n')).toBe("cpp");

    expect(detectCodeLanguage("notes.txt", "#include <stdio.h>\n")).toBeNull();
    expect(detectCodeLanguage("train.log", "namespace fake {}\n")).toBeNull();
  });

  it("所有扩展语言与别名按需加载后在 lowlight 中均可正常高亮不抛错", async () => {
    for (const [lang, sample] of [
      ["xpu", "template <typename T> static __device__ void f() {}"],
      ["cuda", "__global__ void add(float* a) {}"],
      ["dockerfile", "FROM ubuntu:24.04\nRUN apt-get update"],
      ["cmake", "cmake_minimum_required(VERSION 3.24)"],
      ["protobuf", 'syntax = "proto3"; message Ping { string id = 1; }'],
      ["wgsl", "vec4 pos = vec4(1.0);"],
      ["mlir", "define i32 @main() { ret i32 0 }"],
      ["ptx", "mov eax, 1"],
      ["toml", '[package]\nname = "mesh"'],
    ] as const) {
      expect(await ensureSyntaxLanguage(lang)).toBe(true);
      const tree = syntaxLowlight.highlight(lang, sample);
      expect(tree.children.length).toBeGreaterThan(0);
    }
  });

  it("Markdown 围栏代码块支持 xpu / dockerfile / cmake 等别名高亮，且 .xpu 路径可点击", () => {
    const md = [
      "查看 `csrc/xpu/vector_add.xpu:12`：",
      "",
      "```xpu",
      '#include "device/kernel.h"',
      "namespace demo_kernel {}",
      "```",
      "",
      "```dockerfile",
      "FROM python:3.12",
      "```",
    ].join("\n");
    const onOpenLink = vi.fn();
    const view = render(<Markdown text={md} onOpenLink={onOpenLink} />);
    expect(view.container.querySelector(".hljs-keyword")).not.toBeNull();
    expect(view.container.querySelector(".hljs-string")).not.toBeNull();
    const fileLink = view.getByRole("button", { name: /csrc\/xpu\/vector_add\.xpu:12/ });
    fireEvent.click(fileLink);
    expect(onOpenLink).toHaveBeenCalledWith("csrc/xpu/vector_add.xpu:12");
  });
});

describe("VS Code 级语义语法高亮、跨行状态与缩进参考线", () => {
  it("Python 源码高亮 self、函数调用、PascalCase 类型、常量、具名参数与嵌套彩虹括号", () => {
    const py = [
      '"""',
      "self.ignored_in_docstring = FakeClass()",
      '"""',
      "class TaskRunner:",
      "    def update_max_batch_size(self, max_batch_size: int) -> None:",
      "        self.cache_state = CacheState(max_num_reqs=self.max_num_reqs)",
      "        self.store_connector: StoreConnector = NO_OP_STORE_CONNECTOR",
      "        set_offloader(create_offloader(self.runner_config.offload_config))",
      "",
      "    def get_supported_tasks(self) -> tuple[SupportedTask, ...]:",
      "        tasks: list[SupportedTask] = []",
      '        if self.runner_config.runner_type == "batch":',
      "            tasks.extend(self.runner_state.get_supported_batch_tasks())",
    ].join("\n");

    const view = render(
      <FilePreviewPane
        sessionId="s-py"
        file={makeFile("src/engine/runner.py", py)}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    const line2 = view.container.querySelector('[data-code-line="2"]');
    expect(line2?.querySelector(".hljs-string")).not.toBeNull();
    expect(line2?.querySelector(".syn-self")).toBeNull();
    expect(line2?.querySelector(".syn-type")).toBeNull();

    const texts = (selector: string) =>
      Array.from(view.container.querySelectorAll(selector)).map((el) => el.textContent);

    expect(texts(".syn-self")).toContain("self");
    expect(texts(".syn-param")).toContain("max_batch_size");
    expect(texts(".syn-param")).toContain("max_num_reqs");
    expect(texts(".syn-type")).toEqual(
      expect.arrayContaining(["CacheState", "StoreConnector", "SupportedTask"]),
    );
    expect(texts(".syn-const")).toContain("NO_OP_STORE_CONNECTOR");
    expect(texts(".syn-call")).toEqual(
      expect.arrayContaining([
        "set_offloader",
        "create_offloader",
        "extend",
        "get_supported_batch_tasks",
      ]),
    );

    const nestedCallLine = view.container.querySelector('[data-code-line="8"]');
    expect(nestedCallLine?.querySelector(".syn-brk-0")?.textContent).toBe("(");
    expect(nestedCallLine?.querySelector(".syn-brk-1")?.textContent).toBe("(");

    const wrap = view.container.querySelector('[data-indent-step="4"]');
    expect(wrap).not.toBeNull();
    const blankLineText = view.container.querySelector('[data-code-line="9"] [data-indent]');
    expect(blankLineText?.getAttribute("data-indent")).toBe("1");
  });

  it("Markdown 代码块同样复用语义增强与彩虹括号", () => {
    const md = [
      "```python",
      "def run(self, limit: int) -> list[TaskItem]:",
      "    return build_items(self.items, max_count=limit)",
      "```",
    ].join("\n");
    const view = render(<Markdown text={md} />);
    expect(view.container.querySelector(".syn-self")?.textContent).toBe("self");
    expect(view.container.querySelector(".syn-call")?.textContent).toBe("build_items");
    expect(view.container.querySelector(".syn-type")?.textContent).toBe("TaskItem");
    expect(view.container.querySelector(".syn-param")?.textContent).toBe("limit");
    expect(view.container.querySelector(".syn-brk-0")).not.toBeNull();
  });

  it("按代码实际缩进识别 2/4 空格并正确承接块内空行", () => {
    const tsLines = ["function a() {", "  if (ok) {", "    run();", "", "    done();", "  }", "}"];
    expect(detectIndentStep(tsLines, "typescript")).toBe(2);
    expect(Array.from(computeLineIndents(tsLines, 2))).toEqual([0, 1, 2, 2, 2, 1, 0]);
  });
});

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
