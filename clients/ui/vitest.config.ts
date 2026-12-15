import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

// 前端运行时渲染与状态测试配置（jsdom 环境，纳入 make test 门禁）。
// 使用 vmThreads 在每个 worker 内复用 jsdom 实例同时保持单文件隔离，消除 64 次重复启动 DOM 环境的开销。
export default defineConfig({
  plugins: [react()],
  test: {
    pool: "vmThreads",
    environment: "jsdom",
    setupFiles: ["./tests/setup.ts"],
    include: ["tests/**/*.test.ts", "tests/**/*.test.tsx"],
  },
});
