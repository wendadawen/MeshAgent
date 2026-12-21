// 语法高亮语义增强、整文件跨行状态拆分、缩进参考线与 Markdown 代码块复用回归测试。

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { Markdown } from "../src/components/Markdown";
import { computeLineIndents, detectIndentStep } from "../src/components/syntaxEnhance";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { testFile as makeFile } from "./fixtures/domain";

afterEach(() => {
  cleanup();
});

describe("VS Code 级语义语法高亮、跨行状态与缩进参考线", () => {
  it("Python 源码高亮 self、函数调用、PascalCase 类型、常量、具名参数与嵌套彩虹括号", () => {
    const py = [
      '"""',
      "self.ignored_in_docstring = FakeClass()",
      '"""',
      "class ModelRunner:",
      "    def update_max_model_len(self, max_model_len: int) -> None:",
      "        self.lora_state = LoraState(max_num_reqs=self.max_num_reqs)",
      "        self.kv_connector: KVConnector = NO_OP_KV_CONNECTOR",
      "        set_offloader(create_offloader(self.vllm_config.offload_config))",
      "",
      "    def get_supported_tasks(self) -> tuple[SupportedTask, ...]:",
      "        tasks: list[SupportedTask] = []",
      '        if self.model_config.runner_type == "generate":',
      "            tasks.extend(self.model_state.get_supported_generation_tasks())",
    ].join("\n");

    const view = render(
      <FilePreviewPane
        sessionId="s-py"
        file={makeFile("vllm/v1/worker/gpu/model_runner.py", py)}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    // 跨行 docstring 第 2 行保持字符串高亮，绝不误染其中的 self 或 FakeClass。
    const line2 = view.container.querySelector('[data-code-line="2"]');
    expect(line2?.querySelector(".hljs-string")).not.toBeNull();
    expect(line2?.querySelector(".syn-self")).toBeNull();
    expect(line2?.querySelector(".syn-type")).toBeNull();

    // self、形参与具名参数、类型标注、常量与函数调用均精准染色。
    const texts = (selector: string) =>
      Array.from(view.container.querySelectorAll(selector)).map((el) => el.textContent);

    expect(texts(".syn-self")).toContain("self");
    expect(texts(".syn-param")).toContain("max_model_len");
    expect(texts(".syn-param")).toContain("max_num_reqs");
    expect(texts(".syn-type")).toEqual(
      expect.arrayContaining(["LoraState", "KVConnector", "SupportedTask"]),
    );
    expect(texts(".syn-const")).toContain("NO_OP_KV_CONNECTOR");
    expect(texts(".syn-call")).toEqual(
      expect.arrayContaining([
        "set_offloader",
        "create_offloader",
        "extend",
        "get_supported_generation_tasks",
      ]),
    );

    // 嵌套括号按深度染成不同彩虹色阶。
    const nestedCallLine = view.container.querySelector('[data-code-line="8"]');
    expect(nestedCallLine?.querySelector(".syn-brk-0")?.textContent).toBe("(");
    expect(nestedCallLine?.querySelector(".syn-brk-1")?.textContent).toBe("(");

    // 块内空行自动承接相邻缩进层数，避免竖向缩进参考线断裂。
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
