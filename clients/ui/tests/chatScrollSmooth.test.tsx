// 长会话滑动丝滑与首屏定位回归测试：防次帧虚拟化弹回顶部、贴底切窗连续、锚点回补防跳动与手机上滑松手不拽回。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Entry } from "../src/state/types";
import {
  alignToViewportAnchor,
  captureViewportAnchor,
  computeChatWindow,
  recordEntryHeight,
} from "../src/views/chat/chatWindow";
import { useChatScroll } from "../src/views/chat/useChatScroll";

afterEach(cleanup);

function makeLongEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user" as const,
    key: `e-${i}`,
    ts: 1_700_000_000_000 + i * 1_000,
    text: `第 ${i} 条消息`,
    images: [],
  }));
}

function Harness(props: {
  entries: Entry[];
  lastSeq: number;
  clientHeight?: number;
  replyStartIndex?: number;
  onLoadEarlier?: () => void;
}) {
  const { entries, lastSeq, clientHeight = 600, replyStartIndex, onLoadEarlier } = props;
  const ctrl = useChatScroll({
    entries,
    firstSeq: entries.length > 0 ? 1 : null,
    lastSeq,
    loaded: true,
    hasMore: false,
    loadingMore: false,
    visible: true,
    onLoadEarlier: onLoadEarlier ?? (() => undefined),
  });
  const visible = entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="scroll"
      data-start={ctrl.range.start}
      data-end={ctrl.range.end}
      data-top-px={ctrl.range.topPx}
      data-vh-expected={clientHeight}
      ref={ctrl.scroll}
      onScroll={ctrl.onScroll}
    >
      <div ref={ctrl.flow}>
        {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
        {visible.map((entry, idx) => {
          const absIndex = ctrl.range.start + idx;
          return (
            <div
              key={entry.key}
              data-entry-key={entry.key}
              data-reply-start={replyStartIndex === absIndex ? "true" : undefined}
            >
              {entry.kind === "user" ? entry.text : entry.key}
            </div>
          );
        })}
        {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
      </div>
      <div ref={ctrl.dock} />
    </div>
  );
}

describe("长会话首屏定位与零跳动滑动", () => {
  it("点进 120 条长会话且末轮超一屏时，次帧启用虚拟化绝不弹回会话顶部", () => {
    const entries = makeLongEntries(120);
    let boxEl: HTMLDivElement | null = null;
    const isScrollEl = (el: HTMLElement) => el.dataset?.testid === "scroll";
    const origClient = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
    const origScroll = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
    Object.defineProperty(HTMLElement.prototype, "clientHeight", {
      configurable: true,
      get() {
        return isScrollEl(this) ? 600 : 0;
      },
    });
    Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
      configurable: true,
      get() {
        return isScrollEl(this) ? 20_000 : 0;
      },
    });
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        if (isScrollEl(this)) return new DOMRect(0, 0, 400, 600);
        if (this.dataset.replyStart) {
          const curTop =
            boxEl?.scrollTop ?? this.closest<HTMLElement>('[data-testid="scroll"]')?.scrollTop ?? 0;
          return new DOMRect(0, 18_500 - curTop, 400, 1_500);
        }
        return new DOMRect(0, 0, 400, 160);
      });
    try {
      const view = render(<Harness entries={entries} lastSeq={120} replyStartIndex={119} />);
      boxEl = view.getByTestId("scroll") as HTMLDivElement;
      expect(Number(boxEl.dataset.end)).toBe(119);
      expect(Number(boxEl.dataset.start)).toBeGreaterThan(80);
      expect(boxEl.scrollTop).toBe(18_500);

      // 再次因流式新消息重渲，即使 stick=false（距底 900px）也必须稳停在 18_500 而不退回顶部 0
      view.rerender(<Harness entries={entries} lastSeq={121} replyStartIndex={119} />);
      expect(Number(boxEl.dataset.end)).toBe(119);
      expect(boxEl.scrollTop).toBe(18_500);
    } finally {
      rectSpy.mockRestore();
      if (origClient) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClient);
      else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
      if (origScroll) Object.defineProperty(HTMLElement.prototype, "scrollHeight", origScroll);
      else delete (HTMLElement.prototype as { scrollHeight?: number }).scrollHeight;
    }
  });

  it("贴底切窗（anchorTail=true）与底部自由切窗（anchorTail=false）完全连续无断层", () => {
    const entries = makeLongEntries(120);
    const heights = new Map<string, number>();
    for (let i = 0; i < 120; i += 1) heights.set(`e-${i}`, i % 3 === 0 ? 480 : 220);
    const total = Array.from(heights.values()).reduce((sum, h) => sum + h, 0);
    const viewHeight = 700;
    const tailWin = computeChatWindow(entries, heights, 0, viewHeight, true, null);
    const freeWin = computeChatWindow(
      entries,
      heights,
      total - viewHeight,
      viewHeight,
      false,
      null,
    );
    expect(freeWin).toEqual(tailWin);
  });

  it("视口锚点锁在上方条目增高时精确回补 scrollTop，并按 LRU 淘汰高度缓存", () => {
    const scrollEl = document.createElement("div");
    const flowEl = document.createElement("div");
    const n1 = document.createElement("div");
    n1.dataset.entryKey = "e-10";
    const n2 = document.createElement("div");
    n2.dataset.entryKey = "e-11";
    flowEl.append(n1, n2);
    scrollEl.append(flowEl);
    scrollEl.scrollTop = 2000;

    let shift = 0;
    vi.spyOn(scrollEl, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 50, 400, 600));
    vi.spyOn(n1, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, -100 + shift, 400, 120),
    );
    vi.spyOn(n2, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 70 + shift, 400, 300),
    );

    const anchor = captureViewportAnchor(scrollEl, flowEl);
    expect(anchor).toEqual({ key: "e-11", topOffset: 20 });

    // 上方条目实测高出估算值 480px，锚点节点下移 480px -> 一步回补 scrollTop 480px
    shift = 480;
    expect(alignToViewportAnchor(scrollEl, flowEl, anchor)).toBe(true);
    expect(scrollEl.scrollTop).toBe(2480);

    // LRU 淘汰只移除最久未访问键，不清空整张缓存
    const heights = new Map<string, number>();
    for (let i = 0; i < 2005; i += 1) recordEntryHeight(heights, `k-${i}`, 100);
    expect(heights.size).toBe(2000);
    expect(heights.has("k-0")).toBe(false);
    expect(heights.has("k-2004")).toBe(true);
  });

  it("手机手指下滑（向上翻历史）期间流式增高，松手后保留惯性不拽回底部", () => {
    const entries = makeLongEntries(10);
    let scrollH = 1500;
    const view = render(<Harness entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    Object.defineProperty(box, "clientHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(box, "scrollHeight", { configurable: true, get: () => scrollH });
    box.scrollTop = 1000;
    fireEvent.scroll(box);

    fireEvent.touchStart(box, { touches: [{ clientY: 300 }] });
    // 期间有流式新消息到达
    scrollH = 1650;
    act(() => view.rerender(<Harness entries={entries} lastSeq={11} />));
    // 用户手指向下拖动（向上滑看历史）
    fireEvent.touchMove(box, { touches: [{ clientY: 330 }] });
    box.scrollTop = 920;
    fireEvent.scroll(box);
    fireEvent.touchEnd(window);
    expect(box.scrollTop).toBe(920);
  });
});
