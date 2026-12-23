// 阅读上文防跳动回归：覆盖尾部新消息、跨 24 条虚拟化阈值、下方回合折叠夹底、缩高防双扣与轻甩防反手钉底。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Entry } from "../src/state/types";
import { alignToViewportAnchor, captureViewportAnchor } from "../src/views/chat/chatWindow";
import { useChatScroll } from "../src/views/chat/useChatScroll";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user" as const,
    key: `e-${i}`,
    ts: 1_700_000_000_000 + i * 1_000,
    text: `第 ${i} 条消息`,
    images: [],
  }));
}

function Harness(props: { entries: Entry[]; lastSeq: number }) {
  const ctrl = useChatScroll({
    entries: props.entries,
    firstSeq: props.entries.length > 0 ? 1 : null,
    lastSeq: props.lastSeq,
    loaded: true,
    hasMore: false,
    loadingMore: false,
    visible: true,
    onLoadEarlier: () => undefined,
  });
  const visible = props.entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="scroll"
      data-start={ctrl.range.start}
      data-end={ctrl.range.end}
      data-top-px={ctrl.range.topPx}
      ref={ctrl.scroll}
      onScroll={ctrl.onScroll}
    >
      <div ref={ctrl.flow}>
        {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
        {visible.map((entry) => (
          <div key={entry.key} data-entry-key={entry.key}>
            {entry.kind === "user" ? entry.text : entry.key}
          </div>
        ))}
        {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
      </div>
      <div ref={ctrl.dock} />
    </div>
  );
}

function createGeometry(clientHeight = 600) {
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
  const heightOf = (node: Element) => {
    const key = node.getAttribute("data-entry-key");
    if (key) return heights.get(key) ?? 160;
    return node instanceof HTMLElement ? parseFloat(node.style.getPropertyValue("--v-h")) || 0 : 0;
  };
  vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
    return this.getAttribute("data-testid") === "scroll" ? clientHeight : heightOf(this);
  });
  vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
    const flow = this.firstElementChild;
    return flow ? Array.from(flow.children).reduce((n, el) => n + heightOf(el), 0) : 0;
  });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    const box = this.closest<HTMLElement>('[data-testid="scroll"]');
    if (!box || this === box) return new DOMRect(0, 0, 400, clientHeight);
    let top = -box.scrollTop;
    for (let prev = this.previousElementSibling; prev; prev = prev.previousElementSibling) {
      top += heightOf(prev);
    }
    return new DOMRect(0, top, 400, heightOf(this));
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
  const setHeight = (key: string, h: number, notify = true) => {
    heights.set(key, h);
    if (notify) {
      act(() => {
        for (const fn of [...observers]) fn();
      });
    }
  };
  const topVisible = (box: HTMLElement) => {
    const hit = Array.from(box.querySelectorAll<HTMLElement>("[data-entry-key]")).find(
      (el) => el.getBoundingClientRect().bottom > 1,
    );
    return hit ? { key: hit.dataset.entryKey, top: hit.getBoundingClientRect().top } : null;
  };
  return { flush, scrollTo, setHeight, topVisible };
}

describe("阅读上文时下方跑任务与新消息防跳动", () => {
  it("长会话上翻看上文停在滞回区内，下方任务流式增高、折叠与追加新消息时画面零跳动", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 60; i += 1) geo.setHeight(`e-${i}`, 320, false);
    const entries = makeEntries(60);
    const view = render(<Harness entries={entries} lastSeq={60} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 从底部向上滚动一段（仍在原窗口滞回区间内，不触发切窗），停下来阅读上面的某条消息。
    const baseTop = box.scrollTop;
    geo.scrollTo(box, baseTop - 520);
    const anchorBefore = geo.topVisible(box);
    const startBefore = Number(box.dataset.start);
    const scrollBefore = box.scrollTop;
    expect(anchorBefore?.key).toBeTruthy();

    // 模拟下方正在运行的条目先增高 700px、再自动折叠骤减 1100px，同时不断追加新消息。
    geo.setHeight("e-58", 1020, true);
    expect(box.scrollTop).toBe(scrollBefore);
    expect(geo.topVisible(box)).toEqual(anchorBefore);

    geo.setHeight("e-58", 120, true);
    expect(box.scrollTop).toBe(scrollBefore);
    expect(geo.topVisible(box)).toEqual(anchorBefore);

    const grown = makeEntries(65);
    for (let i = 60; i < 65; i += 1) geo.setHeight(`e-${i}`, 360, false);
    view.rerender(<Harness entries={grown} lastSeq={65} />);
    geo.flush();

    expect(Number(box.dataset.start)).toBe(startBefore);
    expect(box.scrollTop).toBe(scrollBefore);
    expect(geo.topVisible(box)).toEqual(anchorBefore);
  });

  it("会话从 24 条跨过 25 条首次进入虚拟化时，正在看中部消息绝不被旧 win.top=0 甩飞", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 25; i += 1) geo.setHeight(`e-${i}`, 420, false);
    const view = render(<Harness entries={makeEntries(24)} lastSeq={24} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 24 条内未虚拟化：上滚到第 13 条（scrollTop ≈ 5460）阅读。
    geo.scrollTo(box, 13 * 420 + 30);
    const before = geo.topVisible(box);
    expect(before?.key).toBe("e-13");

    // 下面任务来了第 25 条新消息，触发首次进入虚拟化窗口。
    view.rerender(<Harness entries={makeEntries(25)} lastSeq={25} />);
    geo.flush();

    const after = geo.topVisible(box);
    expect(after?.key).toBe("e-13");
    expect(Math.abs((after?.top ?? 0) - (before?.top ?? 0))).toBeLessThan(2);
  });

  it("看上文时下方回合完成折叠导致浏览器被动夹底，绝不误恢复贴底并在下一条新消息时拽走", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 9; i += 1) geo.setHeight(`e-${i}`, 260, false);
    geo.setHeight("e-9", 1800, false);
    const entries = makeEntries(10);
    const view = render(<Harness entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 从最底（3540）向上滑看 e-8（2080，距底 1460px，远高于贴底阈值）。
    geo.scrollTo(box, 8 * 260);
    expect(geo.topVisible(box)?.key).toBe("e-8");

    // 下方 e-9 完成回合自动折叠，高度从 1800 骤减到 200（新 maxTop = 1940 < 2080）；浏览器被动将 scrollTop 夹到 1940。
    geo.setHeight("e-9", 200, true);
    const clampedTop = Math.max(0, box.scrollHeight - box.clientHeight);
    expect(clampedTop).toBe(1940);
    box.scrollTop = clampedTop;
    fireEvent.scroll(box);
    geo.flush();

    // 紧接着下面开始新一轮任务并持续输出新消息，绝不能误锁贴底把用户拽到新底部 2840！
    geo.setHeight("e-10", 900, false);
    view.rerender(<Harness entries={makeEntries(11)} lastSeq={11} />);
    geo.flush();
    expect(box.scrollTop).toBe(clampedTop);
  });

  it("总高收缩先被浏览器夹底时 alignToViewportAnchor 不双倍扣减；跳进顶部垫片不捕获视口外伪锚点", () => {
    const scrollEl = document.createElement("div");
    const flowEl = document.createElement("div");
    const node = document.createElement("div");
    node.dataset.entryKey = "e-20";
    flowEl.append(node);
    scrollEl.append(flowEl);
    Object.defineProperty(scrollEl, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, get: () => 8000 });
    vi.spyOn(scrollEl, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 600));

    // 模拟原本在 12000，DOM 收缩到 8000 后浏览器先夹到 maxTop=7400，且锚点新文档坐标为 5000。
    scrollEl.scrollTop = 7400;
    vi.spyOn(node, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 5000 - scrollEl.scrollTop, 400, 300),
    );
    const anchor = { key: "e-20", docTop: 12000 };
    expect(alignToViewportAnchor(scrollEl, flowEl, anchor, 12000)).toBe(true);
    // 必须精准落到 5000（让锚点回顶边 0px），绝不是双倍扣减的 400。
    expect(scrollEl.scrollTop).toBe(5000);

    // 若已挂载节点远在当前视口下方（如拖动滚动条跳进顶部垫片空白区），captureViewportAnchor 返回 null。
    scrollEl.scrollTop = 100;
    expect(captureViewportAnchor(scrollEl, flowEl)).toBeNull();
  });

  it("移动端轻甩上移未达 12px 阈值但 scrollTop 已上移时，松手绝不反手钉底", () => {
    const entries = makeEntries(8);
    let scrollH = 1600;
    const view = render(<Harness entries={entries} lastSeq={8} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    Object.defineProperty(box, "clientHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(box, "scrollHeight", { configurable: true, get: () => scrollH });
    box.scrollTop = 1100;
    fireEvent.scroll(box);

    fireEvent.touchStart(box, { touches: [{ clientY: 300 }] });
    // 触摸期间下面流式增高，且手指微动 8px（< 12px 阈值）已把 scrollTop 上拉 8px。
    scrollH = 1780;
    act(() => view.rerender(<Harness entries={entries} lastSeq={9} />));
    fireEvent.touchMove(box, { touches: [{ clientY: 308 }] });
    box.scrollTop = 1092;
    fireEvent.touchEnd(window);
    expect(box.scrollTop).toBe(1092);
  });
});
