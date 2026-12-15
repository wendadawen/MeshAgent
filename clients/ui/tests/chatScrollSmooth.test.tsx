// 长会话滑动丝滑与首屏定位回归测试：防次帧虚拟化弹回顶部、贴底切窗连续、锚点回补防跳动与手机上滑松手不拽回。

import { useLayoutEffect } from "react";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Entry } from "../src/state/types";
import {
  alignToViewportAnchor,
  captureViewportAnchor,
  computeChatWindow,
  recordEntryHeight,
  type ScrollNotificationTarget,
} from "../src/views/chat/chatWindow";
import { useChatScroll } from "../src/views/chat/useChatScroll";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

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
  firstSeq?: number;
  activeMatchKey?: string;
  notificationTarget?: ScrollNotificationTarget;
  onApplied?: (id: number) => void;
  onLayout?: (count: number) => void;
}) {
  const { entries, lastSeq, clientHeight = 600, replyStartIndex, onLoadEarlier } = props;
  const ctrl = useChatScroll({
    entries,
    firstSeq: entries.length > 0 ? (props.firstSeq ?? 1) : null,
    activeMatchKey: props.activeMatchKey,
    notificationTarget: props.notificationTarget,
    onNotificationTargetApplied: props.onApplied,
    lastSeq,
    loaded: true,
    hasMore: Boolean(onLoadEarlier),
    loadingMore: false,
    visible: true,
    onLoadEarlier: onLoadEarlier ?? (() => undefined),
  });
  useLayoutEffect(() => {
    props.onLayout?.(ctrl.flow.current?.querySelectorAll("[data-entry-key]").length ?? 0);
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
              data-turn-id={entry.kind === "turn" ? entry.turnId : undefined}
              data-reply-start={replyStartIndex === absIndex ? "true" : undefined}
            >
              {entry.kind === "user" ? entry.text : entry.key}
            </div>
          );
        })}
        {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
      </div>
      <div ref={ctrl.dock}>{ctrl.away ? <button onClick={ctrl.jump}>回到底部</button> : null}</div>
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

// 以真实挂载条目和 CSS 垫片计算纵坐标；手动驱动帧与尺寸通知，不依赖计时器。
function scrollGeometry() {
  const heights = new Map<string, number>();
  const observers = new Set<() => void>();
  const frames = new Map<number, FrameRequestCallback>();
  let id = 0;
  vi.stubGlobal("requestAnimationFrame", (fn: FrameRequestCallback) => {
    frames.set(++id, fn);
    return id;
  });
  vi.stubGlobal("cancelAnimationFrame", (n: number) => frames.delete(n));
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(private readonly notify: () => void) {
        observers.add(notify);
      }
      observe() {}
      unobserve() {}
      disconnect() {
        observers.delete(this.notify);
      }
    },
  );
  const height = (node: Element) => {
    const key = node.getAttribute("data-entry-key");
    if (key) return heights.get(key) ?? 160;
    return node instanceof HTMLElement ? parseFloat(node.style.getPropertyValue("--v-h")) || 0 : 0;
  };
  vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
    return this.getAttribute("data-testid") === "scroll" ? 600 : height(this);
  });
  vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
    const flow = this.firstElementChild;
    return flow ? Array.from(flow.children).reduce((n, el) => n + height(el), 0) : 0;
  });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    const box = this.closest<HTMLElement>('[data-testid="scroll"]');
    if (!box || this === box) return new DOMRect(0, 0, 400, 600);
    let top = -box.scrollTop;
    for (let prev = this.previousElementSibling; prev; prev = prev.previousElementSibling)
      top += height(prev);
    return new DOMRect(0, top, 400, height(this));
  });
  const flush = () =>
    act(() => {
      const pending = [...frames.values()];
      frames.clear();
      for (const fn of pending) fn(0);
    });
  const scrollTo = (box: HTMLElement, top: number) => {
    box.scrollTop = top;
    fireEvent.scroll(box);
    flush();
  };
  const visible = (box: HTMLElement) =>
    Array.from(box.querySelectorAll<HTMLElement>("[data-entry-key]"))
      .filter((el) => {
        const rect = el.getBoundingClientRect();
        return rect.bottom > 0 && rect.top < box.clientHeight;
      })
      .map((el) => el.dataset.entryKey);
  const resize = (key: string, h: number) => {
    heights.set(key, h);
    act(() => {
      for (const notify of [...observers]) notify();
    });
  };
  return { scrollTo, visible, resize, flush };
}

describe("虚拟窗口与真实挂载条目闭环", () => {
  it("缓存长会话首次提交就有界，不先挂载全部历史", () => {
    const geo = scrollGeometry();
    const counts: number[] = [];
    const view = render(
      <Harness
        entries={makeLongEntries(400)}
        lastSeq={400}
        onLayout={(count) => counts.push(count)}
      />,
    );
    expect(counts[0]).toBeGreaterThan(0);
    expect(Math.max(...counts)).toBeLessThan(40);
    expect(geo.visible(view.getByTestId("scroll"))).toContain("e-399");
  });

  it.each([1, 75])("前插 %i 条只回补一次，原可见条目及偏移不变", (count) => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    const load = vi.fn();
    const view = render(
      <Harness entries={entries} firstSeq={81} lastSeq={200} onLoadEarlier={load} />,
    );
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 100);
    expect(load).toHaveBeenCalledOnce();
    const before = geo.visible(box);
    const older = makeLongEntries(count).map((e) => ({ ...e, key: `older-${e.key}` }));
    view.rerender(
      <Harness
        entries={[...older, ...entries]}
        firstSeq={81 - count}
        lastSeq={200}
        onLoadEarlier={load}
      />,
    );
    geo.flush();
    expect(box.scrollTop).toBe(100 + count * 160);
    expect(geo.visible(box)).toEqual(before);
    expect(box.querySelector('[data-entry-key="e-0"]')?.getBoundingClientRect().top).toBe(-100);
    expect(load).toHaveBeenCalledOnce();
  });

  it("零高度前插已经对齐，不得再按条数估高补偿", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    const view = render(
      <Harness entries={entries} firstSeq={10} lastSeq={150} onLoadEarlier={vi.fn()} />,
    );
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 100);
    geo.resize("hidden", 0);
    const hidden: Entry = { kind: "user", key: "hidden", ts: 0, text: "", images: [] };
    view.rerender(<Harness entries={[hidden, ...entries]} firstSeq={9} lastSeq={150} />);
    geo.flush();
    expect(box.scrollTop).toBe(100);
    expect(geo.visible(box)[0]).toBe("e-0");
  });

  it("平滑回到底部时沿途切窗，停止后无需新事件也挂载尾条", () => {
    const geo = scrollGeometry();
    const view = render(<Harness entries={makeLongEntries(120)} lastSeq={120} />);
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 1700);
    let target = 0;
    box.scrollTo = (arg?: ScrollToOptions | number) => {
      if (typeof arg === "object") target = arg.top ?? 0;
    };
    fireEvent.click(view.getByText("回到底部"));
    expect(target).toBe(18600);
    for (const top of [4000, 9800, 13500, target]) {
      geo.scrollTo(box, top);
      expect(geo.visible(box).length).toBeGreaterThan(0);
    }
    fireEvent(box, new Event("scrollend"));
    geo.flush();
    expect(geo.visible(box)).toContain("e-119");
    expect(view.queryByText("回到底部")).toBeNull();
  });

  it("视口上方增高后，程序化滚动与后续流式重绘仍使用同一坐标", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    const view = render(<Harness entries={entries} lastSeq={120} />);
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 4800);
    const before = geo.visible(box);
    expect(before[0]).toBe("e-30");
    geo.resize("e-25", 4160);
    expect(box.scrollTop).toBe(8800);
    fireEvent.scroll(box);
    geo.flush();
    view.rerender(<Harness entries={[...entries]} lastSeq={121} />);
    expect(geo.visible(box)).toEqual(before);
  });

  it("同会话通知优先于旧搜索焦点，消费后不退回旧命中", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    entries[100] = {
      kind: "turn",
      key: "e-100",
      turnId: "target",
      ts: 10,
      parts: [],
      state: "done",
      error: null,
      finishedAt: 20,
      durationMs: 10,
      waitMs: 0,
      provider: null,
      model: null,
      usage: null,
      retry: null,
      compactFrom: null,
      genMs: 0,
      genEstTokens: 0,
      lastStreamAt: null,
      streamSamples: [],
    };
    const props = { entries, lastSeq: 120, activeMatchKey: "e-2" };
    const view = render(<Harness {...props} />);
    const box = view.getByTestId("scroll");
    expect(geo.visible(box)).toContain("e-2");
    const applied = vi.fn();
    view.rerender(
      <Harness
        {...props}
        notificationTarget={{ id: 7, kind: "done", turnId: "target" }}
        onApplied={applied}
      />,
    );
    expect(applied).toHaveBeenCalledWith(7);
    view.rerender(<Harness {...props} />);
    expect(geo.visible(box)[0]).toBe("e-100");
    expect(applied).toHaveBeenCalledOnce();
  });
});
