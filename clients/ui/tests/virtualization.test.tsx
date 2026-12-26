// 长对话与大文件源码虚拟滚动 + 核心滚动引擎专项回归：覆盖展开自动入屏、迟滞胶囊、手势保护、元事件过滤、失效记忆回落、双锚点前插与通知/搜索对齐。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Entry } from "../src/state/types";
import { anchorChatCollapse, releaseChatStick } from "../src/views/chat/chatScrollInput";
import { computeChatWindow, type ScrollNotificationTarget } from "../src/views/chat/chatWindow";
import {
  clearScrollMemory,
  computeRestoredScrollTop,
  rememberScrollPosition,
} from "../src/views/chat/scrollMemory";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { testTurn } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  clearScrollMemory();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user",
    key: `u-${i}`,
    ts: 1_700_000_000_000 + i * 1000,
    text: `message ${i}`,
    images: [],
  }));
}

function setupScrollGeo(clientHeight = 600) {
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
    if (this.getAttribute("data-testid") === "scroll") return clientHeight;
    const custom = this.getAttribute("data-mock-ch");
    if (custom) return Number(custom);
    return heightOf(this);
  });
  vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
    const custom = this.getAttribute("data-mock-sh");
    if (custom) return Number(custom);
    const flow = this.firstElementChild;
    return flow ? Array.from(flow.children).reduce((n, el) => n + heightOf(el), 0) : 0;
  });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    const box = this.closest<HTMLElement>('[data-testid="scroll"]');
    if (!box || this === box) return new DOMRect(0, 0, 400, clientHeight);
    const entryEl = this.closest<HTMLElement>("[data-entry-key]");
    if (!entryEl) return new DOMRect(0, 0, 400, 0);
    let top = -box.scrollTop;
    for (let prev = entryEl.previousElementSibling; prev; prev = prev.previousElementSibling) {
      top += heightOf(prev);
    }
    const extraOffset = Number(this.getAttribute("data-mock-offset") ?? 0);
    const customH = this.getAttribute("data-mock-h");
    return new DOMRect(0, top + extraOffset, 400, customH ? Number(customH) : heightOf(entryEl));
  });
  const flush = () =>
    act(() => {
      const pending = [...frames.values()];
      frames.clear();
      for (const fn of pending) fn(0);
    });
  const setHeight = (key: string, h: number, notify = true) => {
    heights.set(key, h);
    if (notify) {
      act(() => {
        for (const fn of [...observers]) fn();
      });
    }
  };
  return { flush, setHeight };
}

function ScrollProbe(props: {
  entries: Entry[];
  firstSeq?: number | null;
  lastSeq: number;
  hasMore?: boolean;
  memoryKey?: string;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget | null;
  onLoadEarlier?: () => void;
  renderEntry?: (entry: Entry) => React.ReactNode;
}) {
  const ctrl = useChatScroll({
    entries: props.entries,
    firstSeq: props.firstSeq !== undefined ? props.firstSeq : props.entries.length > 0 ? 1 : null,
    lastSeq: props.lastSeq,
    loaded: true,
    hasMore: props.hasMore ?? false,
    loadingMore: false,
    visible: true,
    memoryKey: props.memoryKey,
    activeMatchKey: props.activeMatchKey ?? null,
    notificationTarget: props.notificationTarget ?? null,
    onLoadEarlier: props.onLoadEarlier ?? (() => undefined),
  });
  const slice = props.entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="scroll"
      data-away={ctrl.away ? "1" : "0"}
      data-fresh={ctrl.fresh ? "1" : "0"}
      ref={ctrl.scroll}
      onScroll={ctrl.onScroll}
    >
      <div ref={ctrl.flow}>
        {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
        {slice.map((entry) => (
          <div
            key={entry.key}
            data-entry-key={entry.key}
            data-turn-id={entry.kind === "turn" ? entry.turnId : undefined}
          >
            {props.renderEntry ? props.renderEntry(entry) : entry.key}
          </div>
        ))}
        {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
      </div>
      <div ref={ctrl.dock} />
    </div>
  );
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

    const initWin = computeChatWindow(entries, heights, 0, 600, true, null);
    expect(initWin.end).toBe(199);
    expect(initWin.start).toBeGreaterThan(150);
    expect(initWin.bottomPx).toBe(0);
    expect(initWin.topPx).toBe(initWin.start * 120);

    const midWin = computeChatWindow(entries, heights, 10_000, 600, false, null);
    expect(midWin.start).toBeGreaterThan(50);
    expect(midWin.end).toBeLessThan(120);
    expect(midWin.topPx).toBe(midWin.start * 120);
    expect(midWin.bottomPx).toBe((199 - midWin.end) * 120);

    const focusWin = computeChatWindow(entries, heights, 20_000, 600, false, 15);
    expect(focusWin.start).toBeLessThanOrEqual(15);
    expect(focusWin.end).toBeGreaterThanOrEqual(15);
  });

  it("24 条以内短对话关闭虚拟化以保持零额外开销", () => {
    const entries = makeEntries(24);
    const win = computeChatWindow(entries, new Map(), 500, 600, false, null);
    expect(win).toEqual({ start: 0, end: 23, topPx: 0, bottomPx: 0 });
  });
});

describe("核心滚动引擎新特性回归", () => {
  it("底部小幅展开自动入屏并续接贴底；收起超长块将越出上沿的触发头柔和拉回安全顶线", () => {
    const geo = setupScrollGeo(600);
    const entries = makeEntries(10);
    for (const e of entries) geo.setHeight(e.key, 160, false);
    const view = render(<ScrollProbe entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(box.scrollTop).toBe(1000);

    // 底部小幅展开（160 -> 300）：自动入屏滚到新底部 1140，且因 dist=0 <= 36 保持贴底续接。
    const tail = box.querySelector<HTMLElement>('[data-entry-key="u-9"]')!;
    act(() => releaseChatStick(tail, tail));
    geo.setHeight("u-9", 300, true);
    geo.flush();
    expect(box.scrollTop).toBe(1140);

    // 继续流式增高仍自动跟底。
    geo.setHeight("u-9", 360, true);
    expect(box.scrollTop).toBe(1200);

    // 向下滚入超长块内部使 u-4 头部落到视口上沿之外，收起时 anchorChatCollapse 将其拉回 safeTop=24。
    box.scrollTop = 900;
    fireEvent.scroll(box);
    const target = box.querySelector<HTMLElement>('[data-entry-key="u-4"]')!;
    expect(target.getBoundingClientRect().top).toBeLessThan(0);
    act(() => anchorChatCollapse(target, target));
    geo.flush();
    expect(target.getBoundingClientRect().top).toBe(24);
  });

  it("嵌套可滚容器内展开折叠项时先推进内滚容器露出内容，且不把触发头顶出内滚安全顶线", () => {
    const geo = setupScrollGeo(600);
    const entries = makeEntries(4);
    for (const e of entries) geo.setHeight(e.key, 140, false);
    const view = render(<ScrollProbe entries={entries} lastSeq={4} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    const inner = document.createElement("div");
    inner.style.overflowY = "auto";
    inner.setAttribute("data-mock-sh", "500");
    inner.setAttribute("data-mock-ch", "200");
    inner.scrollTop = 0;
    inner.getBoundingClientRect = () => new DOMRect(0, 100, 380, 200);

    const item = document.createElement("div");
    const trigger = document.createElement("button");
    item.appendChild(trigger);
    inner.appendChild(item);
    box.querySelector('[data-entry-key="u-1"]')!.appendChild(inner);

    item.getBoundingClientRect = () => new DOMRect(0, 240, 380, 160);
    trigger.getBoundingClientRect = () => new DOMRect(0, 240, 380, 30);

    act(() => releaseChatStick(trigger, item));
    geo.flush();
    // safeBottom = 300 - 12 = 288，item.bottom = 400 -> 期望推进 112px，未超 trigTop(240)-safeTop(108)=132。
    expect(inner.scrollTop).toBe(112);
  });

  it("回底胶囊遵守视口比例迟滞显隐（showAt=270, hideAt=149），中间滞回带不抖动", () => {
    const geo = setupScrollGeo(600);
    const entries = makeEntries(12);
    for (const e of entries) geo.setHeight(e.key, 160, false);
    const view = render(<ScrollProbe entries={entries} lastSeq={12} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    const maxTop = 12 * 160 - 600;
    expect(box.scrollTop).toBe(maxTop);
    expect(box.dataset.away).toBe("0");

    // 上滑 200px（<= 270）：不显示回底胶囊。
    box.scrollTop = maxTop - 200;
    fireEvent.scroll(box);
    expect(box.dataset.away).toBe("0");

    // 上滑 300px（> 270）：显示回底胶囊。
    box.scrollTop = maxTop - 300;
    fireEvent.scroll(box);
    expect(box.dataset.away).toBe("1");

    // 下滑回到距底 180px（149 < 180 <= 270 滞回带内）：保持显示不闪烁。
    box.scrollTop = maxTop - 180;
    fireEvent.scroll(box);
    expect(box.dataset.away).toBe("1");

    // 继续下滑至距底 140px（<= 149）：强制隐藏胶囊。
    box.scrollTop = maxTop - 140;
    fireEvent.scroll(box);
    expect(box.dataset.away).toBe("0");
  });

  it("横滑宽表、微抖滚轮与嵌套可滚容器向上滚均不误断外层贴底跟随", () => {
    const geo = setupScrollGeo(600);
    const entries = makeEntries(10);
    for (const e of entries) geo.setHeight(e.key, 160, false);
    const view = render(<ScrollProbe entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(box.scrollTop).toBe(1000);

    // 1. 横向滚轮与微幅垂直抖动（|deltaY| <= 4）不释放贴底。
    fireEvent.wheel(box, { deltaX: -80, deltaY: -12 });
    fireEvent.wheel(box, { deltaX: 0, deltaY: -3 });
    // 2. 横向触摸滑动不释放贴底。
    fireEvent.touchStart(box, { touches: [{ clientX: 100, clientY: 200 }] });
    fireEvent.touchMove(box, { touches: [{ clientX: 180, clientY: 218 }] });
    fireEvent.touchEnd(window);
    // 3. 嵌套可滚子容器内向上滚轮/触控不释放外层贴底。
    const nested = document.createElement("div");
    nested.style.overflowY = "auto";
    nested.setAttribute("data-mock-sh", "400");
    nested.setAttribute("data-mock-ch", "120");
    nested.scrollTop = 80;
    box.appendChild(nested);
    fireEvent.wheel(nested, { deltaY: -40 });
    fireEvent.touchStart(nested, { touches: [{ clientX: 50, clientY: 100 }] });
    fireEvent.touchMove(nested, { touches: [{ clientX: 50, clientY: 150 }] });
    fireEvent.touchEnd(window);

    // 验证仍然处于贴底态：下方流式增高立刻跟底。
    geo.setHeight("u-9", 260, true);
    expect(box.scrollTop).toBe(1100);
  });

  it("context_updated 等元事件仅推进 lastSeq 不误亮新消息；尾部真实增文且超 hideAt 才亮", () => {
    const geo = setupScrollGeo(600);
    const baseTurn = testTurn({
      key: "t-1",
      turnId: "t1",
      parts: [{ kind: "text", id: "p1", text: "初始输出" }],
      state: "live",
    });
    const entries: Entry[] = [...makeEntries(9), baseTurn];
    for (const e of entries) geo.setHeight(e.key, 160, false);
    const view = render(<ScrollProbe entries={entries} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 上滑远离底部（dist = 500 > hideAt）。
    box.scrollTop = 500;
    fireEvent.scroll(box);
    expect(box.dataset.fresh).toBe("0");

    // 仅 lastSeq 递增（模拟 context_updated），尾部内容签名不变：绝不误亮 fresh。
    view.rerender(<ScrollProbe entries={[...entries]} lastSeq={11} />);
    expect(box.dataset.fresh).toBe("0");

    // 距底仅 100px（<= hideAt=149）时尾部新增正文：也不误亮 fresh。
    box.scrollTop = 900;
    fireEvent.scroll(box);
    const grown1: Entry[] = [
      ...entries.slice(0, 9),
      { ...baseTurn, parts: [{ kind: "text", id: "p1", text: "初始输出+第一段" }] },
    ];
    view.rerender(<ScrollProbe entries={grown1} lastSeq={12} />);
    expect(box.dataset.fresh).toBe("0");

    // 距底 500px（> hideAt）时尾部新增正文：准确点亮 fresh。
    box.scrollTop = 500;
    fireEvent.scroll(box);
    const grown2: Entry[] = [
      ...entries.slice(0, 9),
      { ...baseTurn, parts: [{ kind: "text", id: "p1", text: "初始输出+第一段+第二段" }] },
    ];
    view.rerender(<ScrollProbe entries={grown2} lastSeq={13} />);
    expect(box.dataset.fresh).toBe("1");
  });

  it("失效 scrollMemory（anchorKey 不存在）返回 null 并回落默认贴底，不用过期像素错位", () => {
    const geo = setupScrollGeo(600);
    const entries = makeEntries(10);
    for (const e of entries) geo.setHeight(e.key, 160, false);
    rememberScrollPosition("hub:stale", { top: 240, anchorKey: "removed-key", anchorOffset: 10 });

    const view = render(<ScrollProbe entries={entries} lastSeq={10} memoryKey="hub:stale" />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(
      computeRestoredScrollTop(box, box.firstElementChild as HTMLDivElement, {
        top: 240,
        anchorKey: "removed-key",
        anchorOffset: 10,
      }),
    ).toBeNull();
    // 失效锚点回落至底部 1000，绝不落到过期的 240。
    expect(box.scrollTop).toBe(1000);
  });

  it("mergeSplitTurn 首条 !hasStart 合并改 key 时，双候选锚点锁定稳定次条前插零瞬移", () => {
    const geo = setupScrollGeo(600);
    const splitHead = testTurn({
      key: "split-head",
      turnId: "t-split",
      hasStart: false,
      parts: [],
    });
    const rest = makeEntries(28);
    const initial: Entry[] = [splitHead, ...rest];
    for (const e of initial) geo.setHeight(e.key, 160, false);
    const loadEarlier = vi.fn();

    const view = render(
      <ScrollProbe
        entries={initial}
        firstSeq={50}
        lastSeq={80}
        hasMore
        onLoadEarlier={loadEarlier}
      />,
    );
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 滚动到顶部附近使 split-head 与 u-0 可见，触发加载更早历史。
    box.scrollTop = 60;
    fireEvent.scroll(box);
    geo.flush();
    // 再次微幅上滑（此时窗口已挂载顶部）触发 loadEarlier 捕获双候选锚点 [u-0, u-1]。
    box.scrollTop = 40;
    fireEvent.scroll(box);
    geo.flush();
    expect(loadEarlier).toHaveBeenCalled();
    const u0BeforeTop = box.querySelector('[data-entry-key="u-0"]')?.getBoundingClientRect().top;
    expect(u0BeforeTop).toBe(120);

    // 模拟 mergeSplitTurn：split-head 被吞并改名为 merged-turn（增高到 560px）且前面多出 older-u（160px）。
    const olderUser: Entry = { kind: "user", key: "older-u", ts: 1, text: "older", images: [] };
    const mergedTurn = testTurn({
      key: "merged-turn",
      turnId: "t-split",
      hasStart: true,
      parts: [],
    });
    geo.setHeight("older-u", 160, false);
    geo.setHeight("merged-turn", 560, false);
    view.rerender(
      <ScrollProbe
        entries={[olderUser, mergedTurn, ...rest]}
        firstSeq={30}
        lastSeq={80}
        hasMore
        onLoadEarlier={loadEarlier}
      />,
    );
    geo.flush();

    // u-0 在视口中的像素位置必须精确保持在 120px（零跳动），不受 split-head 改名与增高影响。
    expect(box.querySelector('[data-entry-key="u-0"]')?.getBoundingClientRect().top).toBe(120);
  });

  it("通知定位 approval 中下区、failed 错误区落下半区；搜索定位子部件且超长回合顶对齐 24px", () => {
    const geo = setupScrollGeo(600);
    const entries: Entry[] = [
      ...makeEntries(6),
      testTurn({
        key: "t-app",
        turnId: "t-app",
        parts: [
          {
            kind: "approval",
            id: "req-9",
            ts: 1,
            tool: "bash",
            command: "ls",
            reason: null,
            decision: null,
            by: "human",
            resolvedAt: null,
            cancelled: false,
          },
        ],
      }),
      testTurn({ key: "t-fail", turnId: "t-fail", state: "error", parts: [] }),
      testTurn({ key: "t-long", turnId: "t-long", parts: [] }),
      ...makeEntries(3).map((e, i) => ({ ...e, key: `tail-${i}` })),
    ];
    for (const e of entries) geo.setHeight(e.key, e.key === "t-long" ? 1200 : 160, false);

    const renderEntry = (entry: Entry) => {
      if (entry.key === "t-app") {
        return <div data-needs-input="true" data-request-id="req-9" data-mock-h="120" />;
      }
      if (entry.key === "t-fail") {
        return <div data-turn-error="true" data-mock-h="100" />;
      }
      if (entry.key === "t-long") {
        return <div data-search-part-hit="true" data-mock-offset="200" data-mock-h="700" />;
      }
      return entry.key;
    };

    // 1. approval 通知保留上方 ~35% 上下文可见（top = 210）。
    const v1 = render(
      <ScrollProbe
        entries={entries}
        lastSeq={12}
        notificationTarget={{ id: 1, kind: "approval", requestId: "req-9" }}
        renderEntry={renderEntry}
      />,
    );
    const appRect = v1.container
      .querySelector('[data-request-id="req-9"]')!
      .getBoundingClientRect();
    expect(appRect.top).toBe(210);
    v1.unmount();

    // 2. failed 通知让错误区完整落入视口下半区（bottom = 600 - 32 = 568）。
    const v2 = render(
      <ScrollProbe
        entries={entries}
        lastSeq={12}
        notificationTarget={{ id: 2, kind: "failed", turnId: "t-fail" }}
        renderEntry={renderEntry}
      />,
    );
    const errRect = v2.container.querySelector("[data-turn-error]")!.getBoundingClientRect();
    expect(errRect.bottom).toBe(568);
    expect(errRect.top).toBeGreaterThanOrEqual(300);
    v2.unmount();

    // 3. 搜索命中超长部件（700px > 600 * 0.75）：定位 [data-search-part-hit] 并顶对齐至 24px。
    const v3 = render(
      <ScrollProbe
        entries={entries}
        lastSeq={12}
        activeMatchKey="t-long"
        renderEntry={renderEntry}
      />,
    );
    const hitRect = v3.container.querySelector("[data-search-part-hit]")!.getBoundingClientRect();
    expect(hitRect.top).toBe(24);
  });
});
