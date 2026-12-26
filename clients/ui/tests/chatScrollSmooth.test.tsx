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
import { testTurn } from "./fixtures/domain";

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
      <div ref={ctrl.dock}>
        {ctrl.away ? <button onClick={ctrl.jump}>回到底部</button> : null}
        <button onClick={ctrl.followOnSend}>发送并跟随</button>
      </div>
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
      // 普通打开默认直达底部 19_400，次帧虚拟化就绪后绝不弹回顶部 0。
      expect(boxEl.scrollTop).toBe(19_400);

      view.rerender(<Harness entries={entries} lastSeq={121} replyStartIndex={119} />);
      expect(Number(boxEl.dataset.end)).toBe(119);
      expect(boxEl.scrollTop).toBe(19_400);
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

    let layoutShift = 0;
    vi.spyOn(scrollEl, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 50, 400, 600));
    vi.spyOn(n1, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, -100 + layoutShift - (scrollEl.scrollTop - 2000), 400, 120),
    );
    vi.spyOn(n2, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 70 + layoutShift - (scrollEl.scrollTop - 2000), 400, 300),
    );

    const anchor = captureViewportAnchor(scrollEl, flowEl);
    expect(anchor).toEqual({ key: "e-11", docTop: 2020 });

    // 用户惯性继续上滑 350px（无上方布局变化）：文档坐标严格不变，绝不回弹拽回
    scrollEl.scrollTop = 1650;
    expect(alignToViewportAnchor(scrollEl, flowEl, anchor)).toBe(false);
    expect(scrollEl.scrollTop).toBe(1650);

    // 上滑途中上方条目实测再高出 480px：仅回补 480px 纯布局位移，保留用户 350px 滑动
    layoutShift = 480;
    expect(alignToViewportAnchor(scrollEl, flowEl, anchor)).toBe(true);
    expect(scrollEl.scrollTop).toBe(2130);
    // 锚点已自动推进，重复回调不再二次偏移
    expect(alignToViewportAnchor(scrollEl, flowEl, anchor)).toBe(false);
    expect(scrollEl.scrollTop).toBe(2130);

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
    if (count === 1) expect(box.scrollTop).toBe(260);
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

  it("远距跳底直接切尾窗同步贴底不跨空白垫片慢滚，近距已挂载尾条走平滑滚动", () => {
    const geo = scrollGeometry();
    const view = render(<Harness entries={makeLongEntries(120)} lastSeq={120} />);
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 1700);
    const scrollToSpy = vi.fn();
    box.scrollTo = scrollToSpy;
    // 远距且尾条未挂载：点击回底直接切尾窗并同步贴底，不触发跨垫片 smooth 滚。
    fireEvent.click(view.getByText("回到底部"));
    expect(scrollToSpy).not.toHaveBeenCalled();
    expect(geo.visible(box)).toContain("e-119");
    expect(view.queryByText("回到底部")).toBeNull();

    // 尾条已挂载且距底 500px（<= 1.5 * 600）：走原生平滑滚动，scrollend 后落地贴底。
    const maxTop = box.scrollHeight - box.clientHeight;
    geo.scrollTo(box, maxTop - 500);
    fireEvent.click(view.getByText("回到底部"));
    expect(scrollToSpy).toHaveBeenCalledWith({ top: maxTop, behavior: "smooth" });
    box.scrollTop = maxTop;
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
    const firstIdx = Number(before[0]!.slice(2));
    const startTop = box.scrollTop;
    geo.resize(`e-${firstIdx - 5}`, 4160);
    expect(box.scrollTop).toBe(startTop + 4000);
    fireEvent.scroll(box);
    geo.flush();
    view.rerender(<Harness entries={[...entries]} lastSeq={121} />);
    expect(geo.visible(box)).toEqual(before);
  });

  it("同会话通知优先于旧搜索焦点，消费后带 24px 顶安全距落位且不退回旧命中", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    entries[100] = testTurn({
      key: "e-100",
      turnId: "target",
      ts: 10,
      parts: [],
      state: "done",
      finishedAt: 20,
      durationMs: 10,
      provider: null,
      model: null,
    });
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
    expect(geo.visible(box)).toContain("e-100");
    expect(box.querySelector('[data-entry-key="e-100"]')?.getBoundingClientRect().top).toBe(24);
    expect(applied).toHaveBeenCalledOnce();
  });

  it("惯性高速上滑期间触发 ResizeObserver，绝不被旧锚点弹回原位，同时精确回补真实增高", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(120);
    const view = render(<Harness entries={entries} lastSeq={120} />);
    const box = view.getByTestId("scroll");
    geo.scrollTo(box, 6400);
    const firstIdx = Number(geo.visible(box)[0]!.slice(2));

    // 模拟触控板/手机惯性继续上滑 450px，尚未 flush windowRaf 时上方/下方条目发生异步增高
    box.scrollTop = 5950;
    fireEvent.scroll(box);
    // 仅下方条目增高（流式输出）：scrollTop 必须原封不动留在 5950，绝不被旧锚点拽回 6400
    geo.resize(`e-${firstIdx + 5}`, 560);
    expect(box.scrollTop).toBe(5950);

    // 上方条目增高 +300px：仅回补 +300px 到 6250，保留用户的 450px 惯性上滑
    geo.resize(`e-${firstIdx - 5}`, 460);
    expect(box.scrollTop).toBe(6250);
  });

  it("连续上滑穿过大量高于估算的未测长条目时，可见条目屏幕位置零跳动且不反向乒乓切窗", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(80);
    // 预先把历史条目真实高度设为 500px（估算值仅 160px），但尚未挂载测量
    for (let i = 0; i < 65; i += 1) geo.resize(`e-${i}`, 500);
    const view = render(<Harness entries={entries} lastSeq={80} />);
    const box = view.getByTestId("scroll");

    let prevStart = Number(box.dataset.start);
    let currentTop = box.scrollTop;
    for (let step = 0; step < 12; step += 1) {
      // 每次上滑 320px，记录滑动后首条可见节点在切窗前的屏幕位置
      currentTop = Math.max(0, box.scrollTop - 320);
      box.scrollTop = currentTop;
      fireEvent.scroll(box);
      const anchorEl = Array.from(box.querySelectorAll<HTMLElement>("[data-entry-key]")).find(
        (el) => el.getBoundingClientRect().bottom > 1,
      );
      const anchorKey = anchorEl?.dataset.entryKey;
      const beforeTop = anchorEl?.getBoundingClientRect().top ?? 0;

      geo.flush();

      if (anchorKey) {
        const afterEl = box.querySelector<HTMLElement>(`[data-entry-key="${anchorKey}"]`);
        expect(afterEl).not.toBeNull();
        expect(Math.abs((afterEl?.getBoundingClientRect().top ?? 0) - beforeTop)).toBeLessThan(2);
      }
      const nextStart = Number(box.dataset.start);
      // 持续上滑期间窗口起点只允许单调不增，绝不反向乒乓回弹
      expect(nextStart).toBeLessThanOrEqual(prevStart);
      prevStart = nextStart;
    }
  });

  it("距底 60px 缓停时不误触发自动吸底把画面向下拽回", () => {
    const geo = scrollGeometry();
    const entries = makeLongEntries(60);
    const view = render(<Harness entries={entries} lastSeq={60} />);
    const box = view.getByTestId("scroll");
    const maxTop = box.scrollHeight - box.clientHeight;
    // 上滑离开底部后再慢慢下滑停在距底 60px 处
    geo.scrollTo(box, maxTop - 300);
    geo.scrollTo(box, maxTop - 60);
    // 新消息到来增长内容：不得误判吸底把用户拽回底部
    geo.resize("e-59", 420);
    view.rerender(<Harness entries={[...entries]} lastSeq={61} />);
    expect(box.scrollTop).toBe(maxTop - 60);

    // 但用户主动发送新消息后，即使刚才略高于底部未处于贴底态，也必须立即滚回最底并恢复跟随
    fireEvent.click(view.getByText("发送并跟随"));
    geo.flush();
    geo.flush();
    expect(box.scrollTop).toBe(box.scrollHeight - box.clientHeight);
  });

  it("贴底态发生内容高度短暂收缩钳制后，后续流式增高仍持续贴底跟随", () => {
    const entries = makeLongEntries(10);
    let scrollH = 1600;
    const view = render(<Harness entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    Object.defineProperty(box, "clientHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(box, "scrollHeight", { configurable: true, get: () => scrollH });
    box.scrollTop = 1100;
    fireEvent.scroll(box);

    // 模拟思考折叠或乐观气泡转正式消息导致的短暂高度收缩：浏览器将 scrollTop 向下钳制到新底边
    scrollH = 1520;
    box.scrollTop = 1020;
    act(() => view.rerender(<Harness entries={entries} lastSeq={11} />));
    expect(box.scrollTop).toBe(1020);

    // 随后流式回复持续增高：绝不能因上一步钳制残留的旧 lastScrollTop 误判为用户上滑
    scrollH = 1740;
    act(() => view.rerender(<Harness entries={entries} lastSeq={12} />));
    expect(box.scrollTop).toBe(1240);
  });

  it("上方执行步骤自动折叠重组 DOM 后，按语义 data-part-id 锚点同步零跳动回补正文视口位置", () => {
    const scrollEl = document.createElement("div");
    const flowEl = document.createElement("div");
    const entry = document.createElement("div");
    entry.dataset.entryKey = "t-1";
    const article = document.createElement("article");
    const step1 = document.createElement("div");
    step1.dataset.partId = "tl-1";
    const step2 = document.createElement("div");
    step2.dataset.partId = "tl-2";
    const reply = document.createElement("div");
    reply.dataset.partId = "tx-1";
    const para = document.createElement("p");
    reply.append(para);
    article.append(step1, step2, reply);
    entry.append(article);
    flowEl.append(entry);
    scrollEl.append(flowEl);

    let scrollH = 4000;
    let replyDocTop = 1700;
    let paraDocTop = 1760;
    Object.defineProperty(scrollEl, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, get: () => scrollH });
    vi.spyOn(scrollEl, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 600));
    vi.spyOn(entry, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 500 - scrollEl.scrollTop, 400, 2700),
    );
    vi.spyOn(article, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 500 - scrollEl.scrollTop, 400, 2700),
    );
    vi.spyOn(step1, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 500 - scrollEl.scrollTop, 400, 600),
    );
    vi.spyOn(step2, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 1100 - scrollEl.scrollTop, 400, 600),
    );
    vi.spyOn(reply, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, replyDocTop - scrollEl.scrollTop, 400, 1500),
    );
    vi.spyOn(para, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, paraDocTop - scrollEl.scrollTop, 400, 200),
    );

    // 用户正在阅读正文段落（距视口顶部 20px），位于执行步骤下方。
    scrollEl.scrollTop = 1740;
    const anchor = captureViewportAnchor(scrollEl, flowEl);
    expect(anchor?.sub?.partId).toBe("tx-1");

    // 回合完成自动折叠 step1 + step2 为 1 个摘要按钮：DOM 子节点下标由 2 变 1，正文上移 1172px。
    const summaryBtn = document.createElement("div");
    step1.remove();
    step2.remove();
    article.insertBefore(summaryBtn, reply);
    scrollH = 2828;
    replyDocTop = 528;
    paraDocTop = 588;

    expect(alignToViewportAnchor(scrollEl, flowEl, anchor, 1740)).toBe(true);
    // scrollTop 同步回补 -1172px，正文段落像素位置完全锁死（588 - 568 = 20px），零跳动。
    expect(scrollEl.scrollTop).toBe(568);
  });
});
