import { describe, expect, it } from "vitest";
import { commandOf, kindOf, toolSummary } from "../src/components/toolMeta";

describe("toolMeta 工具分类与摘要", () => {
  it("将历史 other 与 ACP/MCP 工具名准确归类为中文语义标签，绝不裸露 other", () => {
    expect(kindOf("other", "Run mcp_browser_browser_navigate").label).toBe("浏览器");
    expect(kindOf("mcp_browser_browser_run_code_unsafe").label).toBe("浏览器");
    expect(kindOf("other", "Run mcp_mesh_team_mesh_team_spawn_child").label).toBe("协作");
    expect(kindOf("mesh_team_read_child").label).toBe("协作");
    expect(kindOf("other", "Run mcp_mesh_bg_mesh_bg_run").label).toBe("后台");
    expect(kindOf("other", "Run update_steps").label).toBe("计划");
    expect(kindOf("other", "Run ask_question").label).toBe("提问");
    expect(kindOf("other", "Run mcp_gongfeng_list_mrs").label).toBe("MCP");
    expect(kindOf("other", "查看当前页面").label).toBe("工具");
    expect(kindOf("other").label).toBe("工具");
    expect(kindOf("unknown").label).toBe("工具");
  });

  it("清理 MCP 重复前缀并保留有意义的命令标题", () => {
    expect(commandOf("Run mcp_browser_browser_navigate")).toBe("browser_navigate");
    expect(commandOf("Run mcp_browser_browser_run_code_unsafe")).toBe("browser_run_code_unsafe");
    expect(commandOf("Run mcp_mesh_team_mesh_team_spawn_child")).toBe("mesh_team_spawn_child");
    expect(commandOf("Run mcp_mesh_bg_mesh_bg_run")).toBe("mesh_bg_run");
    expect(commandOf("Run mcp_gongfeng_list_mrs")).toBe("gongfeng:list_mrs");
    expect(commandOf("Run update_steps")).toBe("update_steps");
    expect(commandOf("cargo test --lib")).toBe("cargo test --lib");
  });

  it("折叠摘要结合 input 聚合中文分类，不再出现 other", () => {
    const summary = toolSummary([
      { name: "other", input: "Run mcp_browser_browser_navigate", ok: true },
      { name: "other", input: "Run mcp_browser_browser_take_screenshot", ok: true },
      { name: "other", input: "Run mcp_mesh_team_mesh_team_spawn_child", ok: true },
      { name: "other", input: "Run update_steps", ok: false },
    ]);
    expect(summary.breakdown).toBe("浏览器 ×2 · 协作 ×1 · 计划 ×1");
    expect(summary.failedCount).toBe(1);
    expect(summary.runningCount).toBe(0);
    expect(summary.breakdown).not.toContain("other");
    expect(summary.title).not.toContain("other");
  });
});
