// 阅读与定位防跳动回归：覆盖尾部新消息、跨虚拟化阈值、折叠夹底、跨帧回合收尾、微幅跟底、发信回底、折叠展开与搜索居中。

import { createRef } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { ingest, useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { Entry } from "../src/state/types";
import { Flow } from "../src/views/chat/Flow";
import { releaseChatStick } from "../src/views/chat/chatScrollInput";
import {
  alignToViewportAnchor,
  captureViewportAnchor,
  resolveAnchor,
} from "../src/views/chat/chatWindow";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { resetMeshState, testTurnFinished } from "./fixtures/domain";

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

function Harness(props: {
  entries: Entry[];
  lastSeq: number;
  firstSeq?: number | null;
  hasMore?: boolean;
  loadingMore?: boolean;
  connected?: boolean;
  loadEarlierFailed?: boolean;
  onLoadEarlier?: () => void;
  activeMatchKey?: string | null;
}) {
  const ctrl = useChatScroll({
    entries: props.entries,
    firstSeq: props.firstSeq !== undefined ? props.firstSeq : props.entries.length > 0 ? 1 : null,
    lastSeq: props.lastSeq,
    loaded: true,
    hasMore: props.hasMore ?? false,
    loadingMore: props.loadingMore ?? false,
    connected: props.connected ?? true,
    loadEarlierFailed: props.loadEarlierFailed ?? false,
    visible: true,
    activeMatchKey: props.activeMatchKey ?? null,
    onLoadEarlier: props.onLoadEarlier ?? (() => undefined),
  });
  const visible = props.entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="scroll"
      data-start={ctrl.range.start}
      data-end={ctrl.range.end}
      data-top-px={ctrl.range.topPx}
      data-away={ctrl.away ? "1" : "0"}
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
      <button type="button" data-testid="send" onClick={ctrl.followOnSend}>
        send
      </button>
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

  it("实时流里 session_updated(idle) 与 turn_finished 跨帧到达时，绝不误把时间线标成未加载重拉丢历史", () => {
    const running = makeSession({
      id: "s1",
      title: "跨帧收尾",
      provider: "agy",
      model: "gemini-2.5-pro",
      status: "running",
    });
    const idle = makeSession({
      id: "s1",
      title: "跨帧收尾",
      provider: "agy",
      model: "gemini-2.5-pro",
      status: "idle",
    });
    const tl = {
      ...foldEvents([
        {
          session_id: "s1",
          seq: 1,
          ts: 1000,
          event: { type: "user_message", text: "很早的历史消息", images: [] },
        },
        {
          session_id: "s1",
          seq: 2,
          ts: 1001,
          event: { type: "turn_started", turn_id: "t1", kind: "chat" },
        },
        {
          session_id: "s1",
          seq: 3,
          ts: 1002,
          event: { type: "text_delta", text: "正在输出" },
        },
      ]),
      loaded: true,
    };
    resetMeshState({
      hubId: "h1",
      activeId: "s1",
      sessions: [running],
      timelines: { s1: tl },
    });

    // 帧 1：后端先广播 session_updated(idle)，此时 turn_finished 尚未到达。
    ingest([
      { session_id: "s1", seq: 4, ts: 1003, event: { type: "session_updated", session: idle } },
    ]);
    const mid = useMesh.getState().timelines.s1;
    expect(mid?.loaded).toBe(true);
    expect(mid?.entries).toHaveLength(2);

    // 帧 2：紧接着广播 turn_finished，自然收口且保留所有已加载上文。
    ingest([{ session_id: "s1", seq: 5, ts: 1004, event: testTurnFinished("t1", true) }]);
    const done = useMesh.getState().timelines.s1;
    expect(done?.loaded).toBe(true);
    expect(done?.open).toBeNull();
    expect(done?.entries).toHaveLength(2);
  });

  it("贴底态单行流式增高（≤36px）立刻追平，不再被脱底容差吞掉截断最后一行", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 8; i += 1) geo.setHeight(`e-${i}`, 160, false);
    const view = render(<Harness entries={makeEntries(8)} lastSeq={8} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(box.scrollTop).toBe(8 * 160 - 600);

    // 模拟单行吐字仅增高 20px（小于 36px 容差），必须立即跟底到新底边。
    geo.setHeight("e-7", 180, true);
    geo.flush();
    expect(box.scrollTop).toBe(7 * 160 + 180 - 600);
  });

  it("长虚拟列表上翻看历史时主动发消息，立即切窗挂载尾部并直达最新底部", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 61; i += 1) geo.setHeight(`e-${i}`, 320, false);
    const view = render(<Harness entries={makeEntries(60)} lastSeq={60} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 上翻到 e-15 阅读历史（距底远超 400px，尾部条目已卸载）。
    geo.scrollTo(box, 15 * 320);
    expect(Number(box.dataset.end)).toBeLessThan(59);

    // 主动发送新消息：切回尾部窗口并贴底，绝不把新消息留在屏外。
    fireEvent.click(view.getByTestId("send"));
    view.rerender(<Harness entries={makeEntries(61)} lastSeq={61} />);
    geo.flush();
    geo.flush();

    expect(Number(box.dataset.end)).toBe(60);
    expect(box.scrollTop).toBe(box.scrollHeight - box.clientHeight);
    expect(box.dataset.away).toBe("0");
  });

  it("底部展开超高折叠卡片时露出内容且触发头顶在安全顶线，释放贴底后流式不再拽飞；中部展开有空间时零位移", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 10; i += 1) geo.setHeight(`e-${i}`, 160, false);
    const view = render(<Harness entries={makeEntries(10)} lastSeq={10} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(box.scrollTop).toBe(1000);

    // 底部最后一条展开至 900px（超高）：推进 416px 让触发头停在安全顶线 24px 并露出展开区，随后释放贴底。
    const tailNode = box.querySelector<HTMLElement>('[data-entry-key="e-9"]');
    expect(tailNode).toBeTruthy();
    act(() => releaseChatStick(tailNode));
    geo.setHeight("e-9", 900, true);
    geo.flush();
    expect(box.scrollTop).toBe(1416);
    expect(tailNode!.getBoundingClientRect().top).toBe(24);

    // 展开已释放贴底，下面继续来新消息时视口仍停留在展开的卡片处，不被拽飞。
    geo.setHeight("e-10", 400, false);
    view.rerender(<Harness entries={makeEntries(11)} lastSeq={11} />);
    geo.flush();
    expect(box.scrollTop).toBe(1416);

    // 历史中部空间充足（展开后底边 <= safeBottom）：1px 都不动。
    geo.scrollTo(box, 0);
    const midNode = box.querySelector<HTMLElement>('[data-entry-key="e-1"]');
    act(() => releaseChatStick(midNode));
    geo.setHeight("e-1", 260, true);
    geo.flush();
    expect(box.scrollTop).toBe(0);
  });

  it("普通打开会话默认落底返回 null；显式通知按类型精准定位审批、失败错误区与完成回复", () => {
    const area = document.createElement("div");
    const pending = document.createElement("div");
    pending.setAttribute("data-needs-input", "true");
    pending.setAttribute("data-request-id", "req-1");
    const reply = document.createElement("div");
    reply.setAttribute("data-reply-start", "true");
    const failedTurn = document.createElement("div");
    failedTurn.setAttribute("data-turn-id", "t-err");
    const errBox = document.createElement("div");
    errBox.setAttribute("data-turn-error", "true");
    failedTurn.append(errBox);
    area.append(pending, reply, failedTurn);

    expect(resolveAnchor(area, null)).toBeNull();
    expect(resolveAnchor(area, { id: 1, kind: "approval", requestId: "req-1" })).toBe(pending);
    expect(resolveAnchor(area, { id: 2, kind: "failed", turnId: "t-err" })).toBe(errBox);
    expect(resolveAnchor(area, { id: 3, kind: "done" })).toBe(reply);
  });

  it("虚拟列表中搜索定位等待目标条目挂载后一次性居中，不被估算坐标甩偏或吞掉命中", () => {
    const geo = createGeometry(600);
    for (let i = 0; i < 60; i += 1) geo.setHeight(`e-${i}`, 320, false);
    const entries = makeEntries(60);
    const view = render(<Harness entries={entries} lastSeq={60} activeMatchKey={null} />);
    const box = view.getByTestId("scroll") as HTMLDivElement;

    // 切到远在上方的搜索命中 e-10：目标进入窗口并居中落位。
    view.rerender(<Harness entries={entries} lastSeq={60} activeMatchKey="e-10" />);
    geo.flush();

    const target = box.querySelector<HTMLElement>('[data-entry-key="e-10"]');
    expect(target).toBeTruthy();
    const rect = target!.getBoundingClientRect();
    expect(Math.abs(rect.top + rect.height / 2 - 300)).toBeLessThan(2);
  });

  it("回合折叠收缩至不足一屏时自动续拉（防重入），断网重连后恢复自动续拉", () => {
    const geo = createGeometry(600);
    geo.setHeight("e-0", 120, false);
    geo.setHeight("e-1", 1200, false);
    const loadEarlier = vi.fn();
    const base = {
      entries: makeEntries(2),
      firstSeq: 50,
      lastSeq: 60,
      hasMore: true,
      onLoadEarlier: loadEarlier,
    };
    const view = render(<Harness {...base} />);
    expect(loadEarlier).not.toHaveBeenCalled();

    geo.setHeight("e-1", 180, true);
    geo.flush();
    expect(loadEarlier).toHaveBeenCalledTimes(1);
    geo.setHeight("e-1", 170, true);
    geo.flush();
    expect(loadEarlier).toHaveBeenCalledTimes(1);

    // 断网重连后清零防重入键，自动恢复续拉更早历史。
    view.rerender(<Harness {...base} connected={false} />);
    view.rerender(<Harness {...base} connected />);
    expect(loadEarlier).toHaveBeenCalledTimes(2);
  });

  it("scrollTop 为 0 时向上滚轮与移动端下拉超 24px 直接加载更早历史；1-36px 溢出微滚无死区", () => {
    const geo = createGeometry(600);
    geo.setHeight("e-0", 200, false);
    geo.setHeight("e-1", 420, false);
    const loadEarlier = vi.fn();
    const base = {
      entries: makeEntries(2),
      firstSeq: 50,
      lastSeq: 60,
      hasMore: true,
      onLoadEarlier: loadEarlier,
    };
    const view = render(<Harness {...base} loadingMore />);
    const box = view.getByTestId("scroll") as HTMLDivElement;
    expect(box.scrollTop).toBe(20);
    view.rerender(<Harness {...base} loadingMore={false} />);
    loadEarlier.mockClear();

    geo.scrollTo(box, 5);
    expect(loadEarlier).toHaveBeenCalledTimes(1);

    geo.scrollTo(box, 0);
    loadEarlier.mockClear();
    fireEvent.wheel(box, { deltaY: -40 });
    expect(loadEarlier).toHaveBeenCalledTimes(1);

    loadEarlier.mockClear();
    fireEvent.touchStart(box, { touches: [{ clientY: 100 }] });
    fireEvent.touchMove(box, { touches: [{ clientY: 118 }] });
    expect(loadEarlier).not.toHaveBeenCalled();
    fireEvent.touchMove(box, { touches: [{ clientY: 130 }] });
    fireEvent.touchMove(box, { touches: [{ clientY: 150 }] });
    expect(loadEarlier).toHaveBeenCalledTimes(1);
    fireEvent.touchEnd(window);
  });

  it("Flow 顶部在 hasMore 空闲态提供「加载更早消息」兜底按钮，断连态禁用防误点", () => {
    const loadEarlier = vi.fn();
    const base = {
      session: makeSession({ id: "s-flow", title: "测试", provider: "codex", model: "gpt-5" }),
      entries: makeEntries(2),
      loaded: true,
      hasMore: true,
      loadingMore: false,
      onLoadEarlier: loadEarlier,
      range: { start: 0, end: 1, topPx: 0, bottomPx: 0 },
      topSpacerRef: createRef<HTMLDivElement>(),
      bottomSpacerRef: createRef<HTMLDivElement>(),
    };
    const btn = (name: string | RegExp) =>
      screen.getByRole("button", { name }) as HTMLButtonElement;
    const view = render(<Flow {...base} />);
    expect(btn("加载更早消息").disabled).toBe(false);
    fireEvent.click(btn("加载更早消息"));
    expect(loadEarlier).toHaveBeenCalledTimes(1);
    view.rerender(<Flow {...base} connected={false} />);
    expect(btn("加载更早消息").disabled).toBe(true);
    view.rerender(<Flow {...base} connected={false} loadEarlierFailed />);
    expect(btn(/加载更早消息失败/).disabled).toBe(true);
    view.rerender(<Flow {...base} loadingMore />);
    expect(screen.queryByRole("button", { name: "加载更早消息" })).toBeNull();
  });

  it("贴底收缩夹底不误拉历史；嵌套可滚容器、横向滑动与多指触控不误触发顶部翻页", () => {
    let scrollH = 740;
    const loadEarlier = vi.fn();
    const view = render(
      <Harness
        entries={makeEntries(6)}
        firstSeq={20}
        lastSeq={26}
        hasMore
        onLoadEarlier={loadEarlier}
      />,
    );
    const box = view.getByTestId("scroll") as HTMLDivElement;
    Object.defineProperty(box, "clientHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(box, "scrollHeight", { configurable: true, get: () => scrollH });
    box.scrollTop = 240;
    fireEvent.scroll(box);
    loadEarlier.mockClear();
    scrollH = 600;
    box.scrollTop = 100;
    fireEvent.scroll(box);
    expect(loadEarlier).not.toHaveBeenCalled();
    box.scrollTop = 0;
    fireEvent.scroll(box);
    loadEarlier.mockClear();
    fireEvent.wheel(box, { deltaX: -60, deltaY: -20 });
    const pt = (x: number, y: number) => ({ clientX: x, clientY: y });
    const swipe = (el: HTMLElement, s: ReturnType<typeof pt>[], m: ReturnType<typeof pt>[]) => {
      fireEvent.touchStart(el, { touches: s });
      fireEvent.touchMove(el, { touches: m });
      fireEvent.touchEnd(window);
    };
    swipe(box, [pt(100, 100)], [pt(160, 135)]);
    swipe(box, [pt(100, 100), pt(140, 100)], [pt(100, 160), pt(140, 160)]);

    const nested = document.createElement("div");
    nested.style.overflowY = "auto";
    Object.defineProperty(nested, "scrollHeight", { configurable: true, get: () => 300 });
    Object.defineProperty(nested, "clientHeight", { configurable: true, get: () => 120 });
    nested.scrollTop = 50;
    box.appendChild(nested);
    fireEvent.wheel(nested, { deltaY: -40 });
    swipe(nested, [pt(50, 50)], [pt(50, 110)]);
    expect(loadEarlier).not.toHaveBeenCalled();
  });
});
