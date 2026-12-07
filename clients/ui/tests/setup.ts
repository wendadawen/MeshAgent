// Vitest 全局测试守卫：任何未预期的 React 运行时报错（如重复 key、非法 DOM 嵌套）一律判失败。

import { afterEach, beforeEach, vi } from "vitest";

const unexpectedErrors: string[] = [];
let spy: ReturnType<typeof vi.spyOn> | null = null;

beforeEach(() => {
  unexpectedErrors.length = 0;
  spy = vi.spyOn(console, "error").mockImplementation((...args: unknown[]) => {
    const text = args.map((item) => (typeof item === "string" ? item : String(item))).join(" ");
    unexpectedErrors.push(text);
  });
});

afterEach(() => {
  spy?.mockRestore();
  spy = null;
  if (unexpectedErrors.length > 0) {
    const first = unexpectedErrors[0] ?? "未知 console.error";
    unexpectedErrors.length = 0;
    throw new Error(`测试期间出现未预期的 console.error / React 警告：\n${first}`);
  }
});
