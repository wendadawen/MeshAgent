import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

// 前端运行时渲染与状态测试配置（jsdom 环境，纳入 make test 门禁）。
export default defineConfig({
  plugins: [react()],
  test: {
    environment: "jsdom",
    setupFiles: ["./tests/setup.ts"],
    include: ["tests/**/*.test.ts", "tests/**/*.test.tsx"],
  },
});
