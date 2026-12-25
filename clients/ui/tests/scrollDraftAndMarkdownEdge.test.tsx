// 对抗性代码审查修复回归测试：覆盖滚动边界、草稿并发回填、虚拟列表坐标基准、Markdown/Mermaid 与缓存计数。

import { createRef } from "react";
import { act, cleanup, fireEvent, render, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffLines } from "../src/components/DiffLines";
import { Markdown } from "../src/components/Markdown";
import { scanDetailsDepth } from "../src/components/markdownBlocks";
import { useCopyFeedback } from "../src/components/asyncHooks";
import { flushPersistedDrafts, persistHubDraft } from "../src/state/draftPersistence";
import { usePrefs } from "../src/state/prefs";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import {
  applyTimelineBatch,
  forgetTimelines,
  pruneTimelines,
  resumeTimeline,
  trackPage,
} from "../src/state/timelineCache";
import { useMesh } from "../src/state/store";
import { insertToComposer } from "../src/state/ui";
import type { Entry } from "../src/state/types";
import { needsWindowShift } from "../src/views/chat/chatScrollObserver";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { useComposerDraft } from "../src/views/composer/useComposerDraft";
import { SidebarVirtualList } from "../src/views/sidebar/SidebarVirtualList";

afterEach(() => {
  cleanup();
  forgetTimelines();
  useMesh.setState({ hubId: null, drafts: {}, activeId: null });
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user" as const,
    key: `e-${i}`,
    ts: 1_700_000_000_000 + i * 1_000,
    text: `消息 ${i}`,
    images: [],
  }));
}

describe("chat scroll adversarial fixes", () => {
  it("首尾边界超大条目超出 pruneLimit 时不触发无效切窗重算", () => {
    const entries = makeEntries(40);
    const heights = new Map<string, number>();
    heights.set("e-0", 3500);
    heights.set("e-39", 3500);
    const offsets: number[] = [];
    let y = 0;
    for (const e of entries) {
      offsets.push(y);
      y += heights.get(e.key) ?? 160;
    }

    // 处于 start=0 的超大条目内部滚动（bottom 缓冲未超pruneLimit）时不应因 topBuf 超限触发裁剪切窗。
    expect(
      needsWindowShift(
        { start: 0, end: 10, topPx: 0, bottomPx: 4000 },
        entries,
        heights,
        2800,
        600,
        false,
        offsets,
      ),
    ).toBe(false);

    // 处于 end=39 的超大条目内部向上滚动（top 缓冲未超 pruneLimit）时也不应因 botBuf 超限触发裁剪切窗。
    const tailStart = 32;
    const tailScroll = offsets[tailStart]! + 400;
    expect(
      needsWindowShift(
        { start: tailStart, end: 39, topPx: offsets[tailStart]!, bottomPx: 0 },
        entries,
        heights,
        tailScroll,
        600,
        false,
        offsets,
      ),
    ).toBe(false);
  });

  it("隐藏期间收到新消息并在粘底态切回 visible 时立即追平到底部", () => {
    const entries = makeEntries(5);
    let scrollTop = 0;
    let scrollHeight = 400;
    const clientHeight = 200;

    function Probe(props: { visible: boolean; lastSeq: number; list: Entry[] }) {
      const ctrl = useChatScroll({
        entries: props.list,
        firstSeq: 1,
        lastSeq: props.lastSeq,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        visible: props.visible,
        onLoadEarlier: () => undefined,
      });
      return (
        <div data-testid="scroll" ref={ctrl.scroll} onScroll={ctrl.onScroll}>
          <div ref={ctrl.flow}>
            {props.list.map((e) => (
              <div key={e.key} data-entry-key={e.key} />
            ))}
          </div>
        </div>
      );
    }

    const { getByTestId, rerender } = render(<Probe visible lastSeq={5} list={entries} />);
    const scroller = getByTestId("scroll");
    Object.defineProperty(scroller, "clientHeight", { get: () => clientHeight });
    Object.defineProperty(scroller, "scrollHeight", { get: () => scrollHeight });
    Object.defineProperty(scroller, "scrollTop", {
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });

    // 首次挂载打开并贴底（400 - 200 = 200）。
    rerender(<Probe visible lastSeq={5} list={entries} />);
    // 切到隐藏视图期间来了新消息，scrollHeight 变高但不能贴底。
    rerender(<Probe visible={false} lastSeq={5} list={entries} />);
    scrollHeight = 900;
    rerender(<Probe visible={false} lastSeq={6} list={makeEntries(6)} />);
    expect(scrollTop).toBe(0);

    // 切回可见后因 s.stick 仍为 true，应立刻贴到新底部 700。
    rerender(<Probe visible lastSeq={6} list={makeEntries(6)} />);
    expect(scrollTop).toBe(700);
  });

  it("窗口 blur 后复位挂起的 touch hold，恢复自动贴底跟随", () => {
    const entries = makeEntries(3);
    let scrollTop = 0;
    let scrollHeight = 500;

    function Probe(props: { lastSeq: number; list: Entry[] }) {
      const ctrl = useChatScroll({
        entries: props.list,
        firstSeq: 1,
        lastSeq: props.lastSeq,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        visible: true,
        onLoadEarlier: () => undefined,
      });
      return (
        <div data-testid="scroll" ref={ctrl.scroll} onScroll={ctrl.onScroll}>
          <div ref={ctrl.flow}>
            {props.list.map((e) => (
              <div key={e.key} data-entry-key={e.key} />
            ))}
          </div>
        </div>
      );
    }

    const { getByTestId, rerender } = render(<Probe lastSeq={3} list={entries} />);
    const scroller = getByTestId("scroll");
    Object.defineProperty(scroller, "clientHeight", { get: () => 200 });
    Object.defineProperty(scroller, "scrollHeight", { get: () => scrollHeight });
    Object.defineProperty(scroller, "scrollTop", {
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });

    fireEvent.touchStart(scroller, { touches: [{ clientY: 100 }] });
    // 模拟系统切后台吞掉 touchend，仅触发 window blur。
    act(() => {
      window.dispatchEvent(new Event("blur"));
    });
    scrollHeight = 800;
    rerender(<Probe lastSeq={4} list={makeEntries(4)} />);
    expect(scrollTop).toBe(600);
  });

  it("搜索目标先于 entries 到达时，加载完成后仍会触发定位", () => {
    const scrollIntoView = vi.fn();
    let scrollTop = 0;

    function Probe(props: { entries: Entry[]; activeMatchKey: string | null }) {
      const ctrl = useChatScroll({
        entries: props.entries,
        firstSeq: props.entries.length > 0 ? 1 : null,
        lastSeq: props.entries.length,
        loaded: props.entries.length > 0,
        hasMore: false,
        loadingMore: false,
        activeMatchKey: props.activeMatchKey,
        onLoadEarlier: () => undefined,
      });
      return (
        <div data-testid="scroll" ref={ctrl.scroll} onScroll={ctrl.onScroll}>
          <div ref={ctrl.flow}>
            {props.entries.map((e) => (
              <div
                key={e.key}
                data-entry-key={e.key}
                ref={(node) => {
                  if (node) node.scrollIntoView = scrollIntoView;
                }}
              />
            ))}
          </div>
        </div>
      );
    }

    const { getByTestId, rerender } = render(<Probe entries={[]} activeMatchKey="e-2" />);
    const scroller = getByTestId("scroll");
    Object.defineProperty(scroller, "clientHeight", { get: () => 200 });
    Object.defineProperty(scroller, "scrollHeight", { get: () => 600 });
    Object.defineProperty(scroller, "scrollTop", {
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });

    // 目标尚不存在时不应误消费 lastMatchKey。
    expect(scrollIntoView).not.toHaveBeenCalled();

    rerender(<Probe entries={makeEntries(4)} activeMatchKey="e-2" />);
    expect(scrollIntoView).toHaveBeenCalledTimes(1);
  });
});

describe("composer draft concurrent rollback and shrink fixes", () => {
  it("200ms 防抖内并发收到发送失败前置回填时保留全部未落库输入", () => {
    vi.useFakeTimers();
    useMesh.setState({ hubId: "h1", drafts: {} });
    const textarea = document.createElement("textarea");
    document.body.appendChild(textarea);
    const inputRef = { current: textarea };

    try {
      const { result, rerender } = renderHook(
        ({ sid, draft }) => useComposerDraft({ sid, hubId: "h1", storeDraft: draft, inputRef }),
        { initialProps: { sid: "s1", draft: useMesh.getState().drafts.s1 } },
      );

      // 首字符立即落库 ("S")，随后 200ms 内继续输入 ("Second") 停留在本地 dirty 状态。
      act(() => {
        result.current.commitLocalText("S");
      });
      rerender({ sid: "s1", draft: useMesh.getState().drafts.s1 });
      act(() => {
        result.current.commitLocalText("Second");
      });
      expect(useMesh.getState().drafts.s1?.text).toBe("S");

      // 异步发送失败触发 prependHubDraft，把 "First\nS" 写回 store。
      const rollbackDraft = { text: "First\nS", images: [] };
      useMesh.setState({ drafts: { s1: rollbackDraft } });
      rerender({ sid: "s1", draft: rollbackDraft });

      expect(textarea.value).toBe("First\nSecond");
      expect(useMesh.getState().drafts.s1?.text).toBe("First\nSecond");
    } finally {
      textarea.remove();
      vi.useRealTimers();
    }
  });

  it("短多行草稿切到长单行草稿时强制触发收缩重算", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.stubGlobal("cancelAnimationFrame", vi.fn());

    useMesh.setState({
      hubId: "h1",
      drafts: {
        s1: { text: "a\n\n\n\nb", images: [] },
        s2: { text: "hello world single line", images: [] },
      },
    });
    const textarea = document.createElement("textarea");
    let measuredH = 120;
    Object.defineProperty(textarea, "clientHeight", { get: () => 24 });
    Object.defineProperty(textarea, "scrollHeight", { get: () => measuredH });
    document.body.appendChild(textarea);
    const inputRef = { current: textarea };

    try {
      const { rerender } = renderHook(
        ({ sid }) =>
          useComposerDraft({
            sid,
            hubId: "h1",
            storeDraft: useMesh.getState().drafts[sid],
            inputRef,
          }),
        { initialProps: { sid: "s1" } },
      );

      while (rafQueue.length) rafQueue.shift()!(0);
      expect(textarea.style.getPropertyValue("--ta-h")).toBe("120px");

      // 切换至字数更长但仅单行的草稿 s2，必须先清零测量并收缩到 24px。
      measuredH = 24;
      rerender({ sid: "s2" });
      while (rafQueue.length) rafQueue.shift()!(0);
      expect(textarea.style.getPropertyValue("--ta-h")).toBe("24px");
    } finally {
      textarea.remove();
    }
  });

  it("flushText 在 Hub 已切换后仍把末段草稿写回 expectedHub 分桶，且挂载/切换恢复前校验 hubId", () => {
    window.localStorage.clear();
    const hubA = {
      hubId: "h1",
      name: "H1",
      lanUrls: [],
      relayUrl: null,
      networkMode: "auto" as const,
    };
    const hubB = {
      hubId: "h2",
      name: "H2",
      lanUrls: [],
      relayUrl: null,
      networkMode: "auto" as const,
    };
    useMesh.setState({
      hubs: [hubA, hubB],
      hubId: "h1",
      drafts: {},
      hubDrafts: {},
    });
    const textarea = document.createElement("textarea");
    document.body.appendChild(textarea);
    const inputRef = { current: textarea };

    try {
      // 1. flushText 在 hubId 已切走后改调 syncDraftTextForHub，不吞末段也不污染新 Hub。
      const { result, unmount } = renderHook(() =>
        useComposerDraft({ sid: "s1", hubId: "h1", storeDraft: undefined, inputRef }),
      );
      act(() => {
        result.current.commitLocalText("H");
        result.current.commitLocalText("Hub1 末段");
      });
      useMesh.setState({ hubId: "h2", drafts: { s1: { text: "Hub2 独立", images: [] } } });
      act(() => {
        result.current.flushText("s1", "Hub1 末段", "h1");
      });
      flushPersistedDrafts();
      expect(useMesh.getState().drafts.s1?.text).toBe("Hub2 独立");
      expect(useMesh.getState().hubDrafts.h1?.drafts.s1?.text).toBe("Hub1 末段");
      unmount();

      // 2. 挂载与切换作用域时若 store hubId 与传入 hubId 不一致，不得把旧 Hub 持久化草稿写入当前 Hub。
      persistHubDraft("h1", "s-stale", "旧 Hub 持久化草稿");
      useMesh.setState({ hubId: "h2", drafts: {}, hubDrafts: {} });
      const { rerender, unmount: unmountMismatch } = renderHook(
        ({ sid, hubId }) => useComposerDraft({ sid, hubId, storeDraft: undefined, inputRef }),
        { initialProps: { sid: "s-stale", hubId: "h1" } },
      );
      expect(useMesh.getState().drafts["s-stale"]).toBeUndefined();
      rerender({ sid: "s-stale-2", hubId: "h1" });
      expect(useMesh.getState().drafts["s-stale-2"]).toBeUndefined();
      unmountMismatch();
    } finally {
      textarea.remove();
      window.localStorage.clear();
      useMesh.setState({ hubs: [], hubId: null, drafts: {}, hubDrafts: {} });
    }
  });

  it("桌面端 insertToComposer 在工作区最大化时同步退出最大化", () => {
    const prevWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { value: 1280, configurable: true });
    usePrefs.setState({ panelMaximized: true });
    try {
      insertToComposer("s1", "@src/a.ts:1");
      expect(usePrefs.getState().panelMaximized).toBe(false);
    } finally {
      Object.defineProperty(window, "innerWidth", { value: prevWidth, configurable: true });
    }
  });
});

describe("markdown, mermaid, virtual lists and timeline cache fixes", () => {
  it("scanDetailsDepth 正确识别带尾随空白的 </details > 闭合标签", () => {
    expect(scanDetailsDepth("<details><summary>展开</summary>", 0)).toBe(1);
    expect(scanDetailsDepth("</details  >", 1)).toBe(0);
    expect(scanDetailsDepth("</details\t>", 1)).toBe(0);
    expect(scanDetailsDepth("</details-fake>", 1)).toBe(1);
  });

  it("useCopyFeedback 遇到拒绝的 onCopy Promise 不产生未捕获异常", async () => {
    const onCopy = vi.fn().mockRejectedValue(new Error("clipboard denied"));
    const { result } = renderHook(() => useCopyFeedback(onCopy));
    await act(async () => {
      result.current.copy("hello");
      await Promise.resolve();
    });
    expect(onCopy).toHaveBeenCalledWith("hello");
    expect(result.current.copied).toBe(false);
  });

  it("DiffLines 与 SidebarVirtualList 在嵌套定位容器中按视口坐标差正确计算窗口", () => {
    const rafCbs: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      rafCbs.push(cb);
      return rafCbs.length;
    });

    const diff = Array.from({ length: 400 }, (_, i) => `+line ${i}`).join("\n");
    const { container } = render(
      <div data-testid="scroller" style={{ overflowY: "auto" }}>
        <div data-testid="wrapper">
          <DiffLines diff={diff} />
        </div>
      </div>,
    );
    const scroller = container.querySelector("[data-testid='scroller']") as HTMLElement;
    const pre = container.querySelector("pre") as HTMLElement;
    Object.defineProperty(scroller, "clientHeight", { get: () => 170 });
    Object.defineProperty(scroller, "scrollTop", { get: () => 5000 });
    // 模拟 offsetParent 错位：pre.offsetTop 仍为 0，但相对 scroller 已滚过 1700px（第 100 行）。
    Object.defineProperty(pre, "offsetTop", { get: () => 0 });
    scroller.getBoundingClientRect = () =>
      ({ top: 100, bottom: 270, left: 0, right: 400, width: 400, height: 170 }) as DOMRect;
    pre.getBoundingClientRect = () =>
      ({ top: -1600, bottom: 5200, left: 0, right: 400, width: 400, height: 6800 }) as DOMRect;

    fireEvent.scroll(scroller);
    act(() => {
      while (rafCbs.length) rafCbs.shift()!(0);
    });
    expect(pre.textContent).toContain("+line 100");
    expect(pre.textContent).not.toContain("+line 0\n");

    const items = Array.from({ length: 120 }, (_, i) => `item-${i}`);
    const scrollRef = createRef<HTMLDivElement>();
    const side = render(
      <div ref={scrollRef}>
        <SidebarVirtualList
          items={items}
          rowHeight={40}
          scrollRef={scrollRef}
          renderItem={(it) => (
            <div key={it} data-row={it}>
              {it}
            </div>
          )}
        />
      </div>,
    );
    const sideScroller = scrollRef.current!;
    const anchor = sideScroller.firstElementChild as HTMLElement;
    Object.defineProperty(sideScroller, "clientHeight", { get: () => 200 });
    Object.defineProperty(sideScroller, "scrollTop", { get: () => 2000 });
    Object.defineProperty(anchor, "offsetTop", { get: () => 0 });
    sideScroller.getBoundingClientRect = () =>
      ({ top: 0, bottom: 200, left: 0, right: 200, width: 200, height: 200 }) as DOMRect;
    anchor.getBoundingClientRect = () =>
      ({ top: -2000, bottom: 2800, left: 0, right: 200, width: 200, height: 4800 }) as DOMRect;

    fireEvent.scroll(sideScroller);
    act(() => {
      while (rafCbs.length) rafCbs.shift()!(0);
    });
    expect(side.container.querySelector("[data-row='item-50']")).not.toBeNull();
    expect(side.container.querySelector("[data-row='item-0']")).toBeNull();
  });

  it("pruneTimelines 清理幽灵计数条目且 resumeTimeline 不重复累加无变更计数", () => {
    const base = { ...EMPTY_TIMELINE, loaded: true, lastSeq: 10 };
    trackPage(
      "ghost",
      [
        {
          seq: 1,
          ts: 1,
          session_id: "ghost",
          event: { type: "text_delta", text: "x".repeat(100) },
        },
      ],
      true,
    );
    const timelines = { live: base };
    expect(pruneTimelines(timelines, "live")).toBe(timelines);

    const dupBatch = [
      {
        seq: 5,
        ts: 1,
        session_id: "live",
        event: { type: "text_delta" as const, text: "old" },
      },
    ];
    expect(applyTimelineBatch("live", base, dupBatch, false)).toBe(base);
    expect(resumeTimeline("live", base)).toBe(base);
  });

  it("DiffLines 支持多文件虚拟化且空转非空时同步写入 --diff-row-h，Markdown 无跨块定义流式结稿原地定稿", () => {
    const fileA = [
      "diff --git a/a.ts b/a.ts",
      "--- a/a.ts",
      "+++ b/a.ts",
      "@@ -1,1 +1,150 @@",
      ...Array.from({ length: 150 }, (_, i) => `+a-${i}`),
    ].join("\n");
    const fileB = [
      "diff --git a/b.ts b/b.ts",
      "--- a/b.ts",
      "+++ b/b.ts",
      "@@ -1,1 +1,150 @@",
      ...Array.from({ length: 150 }, (_, i) => `+b-${i}`),
    ].join("\n");
    const { container, rerender } = render(<DiffLines diff="" />);
    expect(container.querySelector("pre")).toBeNull();
    rerender(<DiffLines diff={`${fileA}\n${fileB}`} />);
    const pre = container.querySelector("pre") as HTMLElement;
    expect(pre.style.getPropertyValue("--diff-row-h")).toBe("17px");
    // 300+ 行多文件 diff 必须走虚拟窗口，渲染行数远低于全量
    expect(pre.querySelectorAll("[data-diff-kind]").length).toBeLessThan(240);

    const longMd = `${"第一段正文".repeat(80)}\n\n${"第二段正文".repeat(20)}`;
    const mdView = render(<Markdown text={longMd} streaming />);
    const firstP = mdView.container.querySelector("p");
    mdView.rerender(<Markdown text={longMd} />);
    expect(mdView.container.querySelector("p")).toBe(firstP);
  });
});
