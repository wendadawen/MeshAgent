// 大文件源码虚拟滚动。

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("VirtualCodeLines", () => {
  it("万行源码仅渲染可见窗口及缓冲行，不会一次性挂载全部 DOM", () => {
    const winTop = computeLineWindow(10_000, 0, 400, 20);
    expect(winTop.start).toBe(0);
    expect(winTop.end).toBe(60);
    expect(winTop.topPx).toBe(0);
    expect(winTop.bottomPx).toBe((10_000 - 1 - 60) * 20);

    const winMid = computeLineWindow(10_000, 80_000, 400, 20);
    expect(winMid.start).toBe(3960);
    expect(winMid.end).toBe(4060);
    expect(winMid.topPx).toBe(3960 * 20);
    expect(winMid.bottomPx).toBe((10_000 - 1 - 4060) * 20);
  });

  it("小文件或无布局视口下完整渲染全部行，兼容 jsdom", () => {
    const lines = Array.from({ length: 50 }, (_, i) => `const x${i} = ${i};`);
    const { container } = render(
      <VirtualCodeLines
        filePath="demo.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    expect(container.querySelectorAll("[data-code-line]").length).toBe(50);
  });
});
