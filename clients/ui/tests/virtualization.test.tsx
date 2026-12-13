// 长对话与大文件源码虚拟滚动单测：验证仅挂载视口窗口、滚动更新及搜索/行号跳转不丢目标。

import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { Entry } from "../src/state/types";
import { computeChatWindow } from "../src/views/chat/useChatScroll";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";

afterEach(cleanup);

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user",
    key: `u-${i}`,
    seq: i + 1,
    ts: 1_700_000_000_000 + i * 1000,
    text: `message ${i}`,
    images: [],
  }));
}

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

describe("useChatScroll virtualization", () => {
  it("200 轮长对话初始仅挂载尾部窗口，上滑按实测高度计算窗口，搜索/通知强制包含目标", () => {
    const entries = makeEntries(200);
    const heights = new Map<string, number>();
    for (let i = 0; i < 200; i += 1) heights.set(`u-${i}`, 120);

    // 1. 初始打开直接挂载末尾窗口（bottomPx === 0，避免首次打开白屏或找不到最新回复）
    const initWin = computeChatWindow(entries, heights, 0, 600, true, null);
    expect(initWin.end).toBe(199);
    expect(initWin.start).toBeGreaterThan(150);
    expect(initWin.bottomPx).toBe(0);
    expect(initWin.topPx).toBe(initWin.start * 120);

    // 2. 上滑到中部（scrollTop = 10_000）时仅挂载可视区前后缓冲
    const midWin = computeChatWindow(entries, heights, 10_000, 600, false, null);
    expect(midWin.start).toBeGreaterThan(50);
    expect(midWin.end).toBeLessThan(120);
    expect(midWin.topPx).toBe(midWin.start * 120);
    expect(midWin.bottomPx).toBe((199 - midWin.end) * 120);

    // 3. 搜索/通知定位到第 15 条时强制窗口覆盖该条目
    const focusWin = computeChatWindow(entries, heights, 20_000, 600, false, 15);
    expect(focusWin.start).toBeLessThanOrEqual(15);
    expect(focusWin.end).toBeGreaterThanOrEqual(15);
  });

  it("40 条以内短对话关闭虚拟化以保持零额外开销", () => {
    const entries = makeEntries(30);
    const win = computeChatWindow(entries, new Map(), 500, 600, false, null);
    expect(win).toEqual({ start: 0, end: 29, topPx: 0, bottomPx: 0 });
  });
});
