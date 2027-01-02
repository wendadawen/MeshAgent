// 阅读与定位防跳动回归：覆盖尾部新消息、跨虚拟化阈值、折叠夹底、跨帧回合收尾、微幅跟底、发信回底、折叠展开与搜索居中。

import { createRef, useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { ingest, useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { Entry } from "../src/state/types";
import { locateEntry, pickRange } from "../src/views/chat/chatWindow";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { Flow } from "../src/views/chat/Flow";
import { resetMeshState, testTurnFinished } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("时间线收尾、翻页提示与挂载窗口", () => {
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

  it("顶部没有手动翻页按钮，翻页失败才出现重试，断连时禁用", () => {
    const loadEarlier = vi.fn();
    const base = {
      session: makeSession({ id: "s-flow", title: "测试", provider: "codex", model: "gpt-5" }),
      entries: [{ kind: "user" as const, key: "u1", ts: 1, text: "问题", images: [] }],
      loaded: true,
      hasMore: true,
      loadingMore: false,
      onLoadEarlier: loadEarlier,
      range: { start: 0, end: 0, topPx: 0, bottomPx: 0 },
      topSpacerRef: createRef<HTMLDivElement>(),
      bottomSpacerRef: createRef<HTMLDivElement>(),
    };
    const view = render(<Flow {...base} />);
    expect(screen.queryByText(/加载更早消息/)).toBeNull();
    view.rerender(<Flow {...base} loadEarlierFailed />);
    const retry = () =>
      screen.getByRole("button", { name: "加载更早消息失败，点击重试" }) as HTMLButtonElement;
    fireEvent.click(retry());
    expect(loadEarlier).toHaveBeenCalledTimes(1);
    view.rerender(<Flow {...base} loadEarlierFailed connected={false} />);
    expect(retry().disabled).toBe(true);
    view.rerender(<Flow {...base} hasMore={false} />);
    expect(screen.getByText("已是最初消息")).toBeTruthy();
  });

  it("长会话只挂载可视区附近的条目；回合补全后序号变小仍找得回正在读的消息", () => {
    const entries: Entry[] = Array.from({ length: 100 }, (_, i) => ({
      kind: "user",
      key: `u${i * 10 + 5}`,
      ts: i,
      text: "",
      images: [],
    }));
    const heights = new Map(entries.map((e) => [e.key, 100]));
    expect(pickRange(entries, heights, 2000, 2600)).toEqual({ start: 20, end: 25 });
    expect(pickRange(entries, heights, -500, 300)).toEqual({ start: 0, end: 2 });
    expect(pickRange(entries, heights, 99_000, 99_600)).toEqual({ start: 99, end: 99 });

    expect(locateEntry(entries, "u45")).toBe(4);
    // 分页截断的回合原本以 48 号事件起头，补全后并入 45 号开始的条目。
    expect(locateEntry(entries, "t48")).toBe(4);
    // 比已加载的都早：停在最早一条；无法按序号归属的才算找不到。
    expect(locateEntry(entries, "t2")).toBe(0);
    expect(locateEntry(entries, "pending-1")).toBe(-1);
  });

  it("跳进还没挂载的旧消息后切走，回来仍停在那一段", () => {
    const entries: Entry[] = Array.from({ length: 100 }, (_, i) => ({
      kind: "user",
      key: `u${i}`,
      ts: i,
      text: `消息 ${i}`,
      images: [],
    }));
    let scrollTop = 0;
    // 每条高 100，占位块按滚动钩子写入的高度参与排版。
    const HEIGHT = 100;
    const spacer = (el: Element) =>
      Number.parseFloat((el as HTMLElement).style.getPropertyValue("--v-h") || "0");
    const heightOf = (el: Element) => ((el as HTMLElement).dataset.entryKey ? HEIGHT : spacer(el));
    const proto = HTMLElement.prototype;
    const total = (box: Element) =>
      Array.from(box.firstElementChild?.children ?? []).reduce((sum, c) => sum + heightOf(c), 0);
    const saved = (["scrollHeight", "clientHeight", "scrollTop"] as const).map(
      (k) => [k, Object.getOwnPropertyDescriptor(proto, k)] as const,
    );
    Object.defineProperties(proto, {
      scrollHeight: {
        configurable: true,
        get(this: HTMLElement) {
          return total(this);
        },
      },
      clientHeight: { configurable: true, get: () => 600 },
      scrollTop: { configurable: true, get: () => scrollTop, set: (v: number) => (scrollTop = v) },
    });
    vi.spyOn(proto, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.dataset.box) return new DOMRect(0, 0, 600, 600);
      let y = -scrollTop;
      for (let el = this.previousElementSibling; el; el = el.previousElementSibling) {
        y += heightOf(el);
      }
      return new DOMRect(0, y, 600, heightOf(this));
    });

    function Chat() {
      const c = useChatScroll({
        entries,
        firstSeq: 0,
        lastSeq: 99,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        loadEarlierFailed: false,
        connected: true,
        memoryKey: "hub:long",
        activeMatchKey: null,
        activeMatchPartId: null,
        activeMatchQuery: "",
        searchNavTick: 0,
        notificationTarget: null,
        onLoadEarlier: () => {},
        onNotificationTargetApplied: () => {},
      });
      return (
        <div data-box="1" ref={c.scroll} onScroll={c.onScroll}>
          <div ref={c.flow}>
            <div ref={c.topSpacerRef} />
            {entries.slice(c.range.start, c.range.end + 1).map((e) => (
              <div key={e.key} data-entry-key={e.key} />
            ))}
            <div ref={c.bottomSpacerRef} />
          </div>
        </div>
      );
    }
    function Switcher() {
      const [open, setOpen] = useState(true);
      return (
        <>
          <button type="button" onClick={() => setOpen((v) => !v)}>
            切换
          </button>
          {open ? <Chat /> : null}
        </>
      );
    }
    try {
      const view = render(<Switcher />);
      const box = () => view.container.querySelector<HTMLElement>("[data-box]")!;
      // 一下滚到顶部附近：那一刻这里只有占位块。
      scrollTop = 300;
      fireEvent.scroll(box());
      expect(view.container.querySelector('[data-entry-key="u3"]')).not.toBeNull();
      fireEvent.click(screen.getByText("切换"));
      scrollTop = 0;
      fireEvent.click(screen.getByText("切换"));
      expect(scrollTop).toBe(300);
    } finally {
      saved.forEach(([k, d]) =>
        d ? Object.defineProperty(proto, k, d) : Reflect.deleteProperty(proto, k),
      );
    }
  });
});
