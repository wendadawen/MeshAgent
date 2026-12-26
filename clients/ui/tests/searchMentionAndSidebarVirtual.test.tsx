// 搜索重跳、@文件补全与侧栏虚拟列表行高回归。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { Entry, FileContent, Session } from "../src/state/types";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { Composer } from "../src/views/composer/Composer";
import { FileMentionPopover, handleMentionKeyDown } from "../src/views/composer/FileMentionPopover";
import { SessionList } from "../src/views/sidebar/SessionList";
import {
  DESKTOP_ROW_HEIGHT,
  DESKTOP_SUB_ROW_HEIGHT,
  MOBILE_ROW_HEIGHT,
  MOBILE_SUB_ROW_HEIGHT,
  sessionRowHeight,
} from "../src/views/sidebar/SessionRow";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user" as const,
    key: `e-${i}`,
    ts: 1_700_000_000_000 + i * 1_000,
    text: i === 5 ? "unique-hit-needle" : `普通消息 ${i}`,
    images: [],
  }));
}

function ScrollHarness(props: {
  entries: Entry[];
  lastSeq: number;
  activeMatchKey: string | null;
  searchNavTick: number;
}) {
  const ctrl = useChatScroll({
    entries: props.entries,
    firstSeq: 1,
    lastSeq: props.lastSeq,
    loaded: true,
    hasMore: false,
    loadingMore: false,
    visible: true,
    activeMatchKey: props.activeMatchKey,
    searchNavTick: props.searchNavTick,
    onLoadEarlier: () => undefined,
  });
  const slice = props.entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="chat-scroll"
      tabIndex={0}
      data-start={ctrl.range.start}
      data-end={ctrl.range.end}
      ref={ctrl.scroll}
      onScroll={ctrl.onScroll}
    >
      <div ref={ctrl.flow}>
        {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
        {slice.map((entry) => (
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

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps());
  resetMeshState({
    hubId: "hub-b6-mid",
    connection: testConnectedState("hub-b6-mid", "Hub B6 Mid", { latestSeq: 0, latencyMs: 1 }),
    providers: PROVIDERS,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("对话与文件源码单命中重跳、贴底首搜防拉底与键盘滚页解锁", () => {
  it("贴底首搜不先拉底，单条命中滚走后按回车/下一条重跳，且键盘翻页键立即释放锁定窗口", () => {
    const frames = new Map<number, FrameRequestCallback>();
    let seq = 0;
    vi.stubGlobal("requestAnimationFrame", (fn: FrameRequestCallback) => {
      frames.set(++seq, fn);
      return seq;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
    vi.stubGlobal(
      "ResizeObserver",
      class {
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );

    const heightOf = (node: Element) => {
      if (node.getAttribute("data-entry-key")) return 200;
      return node instanceof HTMLElement
        ? parseFloat(node.style.getPropertyValue("--v-h")) || 0
        : 0;
    };
    vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
      return this.getAttribute("data-testid") === "chat-scroll" ? 600 : heightOf(this);
    });
    vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
      const flow = this.firstElementChild;
      return flow ? Array.from(flow.children).reduce((n, el) => n + heightOf(el), 0) : 0;
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      const box = this.closest<HTMLElement>('[data-testid="chat-scroll"]');
      if (!box || this === box) return new DOMRect(0, 0, 400, 600);
      let top = -box.scrollTop;
      for (let prev = this.previousElementSibling; prev; prev = prev.previousElementSibling) {
        top += heightOf(prev);
      }
      return new DOMRect(0, top, 400, heightOf(this));
    });
    const flush = () =>
      act(() => {
        const list = [...frames.values()];
        frames.clear();
        for (const fn of list) fn(0);
      });

    const entries = makeEntries(60);
    const scrollWrites: number[] = [];
    const view = render(
      <ScrollHarness entries={entries} lastSeq={60} activeMatchKey={null} searchNavTick={0} />,
    );
    const box = view.getByTestId("chat-scroll") as HTMLDivElement;
    flush();

    let internalTop = box.scrollTop;
    Object.defineProperty(box, "scrollTop", {
      configurable: true,
      get: () => internalTop,
      set: (v: number) => {
        internalTop = v;
        scrollWrites.push(v);
      },
    });

    scrollWrites.length = 0;
    view.rerender(
      <ScrollHarness entries={entries} lastSeq={60} activeMatchKey="e-5" searchNavTick={0} />,
    );
    flush();

    const centeredTop = box.scrollTop;
    expect(centeredTop).toBe(5 * 200 - (600 - 200) / 2);
    expect(scrollWrites.every((v) => v <= 1200)).toBe(true);

    // 键盘按下 PageDown / Space 立即释放 focus 锁，使滚到末尾后虚拟窗口能够正常切到尾部而不露白。
    fireEvent.keyDown(box, { key: "PageDown" });
    box.scrollTop = 9_600;
    fireEvent.scroll(box);
    flush();
    expect(Number(box.dataset.start)).toBeGreaterThan(20);

    // 单条命中（1 / 1）滚走后，递增 searchNavTick 立即重新挂载并居中跳回 e-5
    view.rerender(
      <ScrollHarness entries={entries} lastSeq={60} activeMatchKey="e-5" searchNavTick={1} />,
    );
    flush();
    expect(Number(box.dataset.start)).toBe(0);
    expect(box.scrollTop).toBe(centeredTop);
  });

  it("FilePreviewPane 单条源码搜索命中滚走后按 Enter / 下一处可重复精准跳回", () => {
    vi.spyOn(Element.prototype, "clientHeight", "get").mockReturnValue(400);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      const lineAttr = this.getAttribute("data-code-line");
      if (lineAttr) {
        const wrap = this.parentElement;
        const scrollTop = wrap ? wrap.scrollTop : 0;
        return new DOMRect(0, (Number(lineAttr) - 1) * 20 - scrollTop, 400, 20);
      }
      return new DOMRect(0, 0, 400, 400);
    });

    const lines = Array.from({ length: 300 }, (_, i) =>
      i === 149 ? "const TARGET_SINGLE_HIT = true;" : `const line_${i} = ${i};`,
    );
    const file: FileContent = {
      path: "src/large.ts",
      content: lines.join("\n"),
      size: 6000,
      truncated: false,
      binary: false,
      mime_type: null,
      data_base64: null,
    };

    const { container } = render(
      <FilePreviewPane
        sessionId="s1"
        file={file}
        onBack={() => undefined}
        onRefresh={() => undefined}
      />,
    );
    fireEvent.click(screen.getByTitle("文件内搜索"));
    const searchInput = screen.getByLabelText("在文件内查找");
    fireEvent.change(searchInput, { target: { value: "TARGET_SINGLE_HIT" } });
    expect(screen.getByText("1 / 1")).toBeTruthy();

    const codeWrap = container.querySelector("[data-indent-step]") as HTMLDivElement;
    expect(codeWrap.scrollTop).toBeGreaterThan(2000);

    codeWrap.scrollTop = 0;
    fireEvent.scroll(codeWrap);
    fireEvent.keyDown(searchInput, { key: "Enter" });
    expect(codeWrap.scrollTop).toBeGreaterThan(2000);
  });
});

describe("输入舱 @ 文件补全与侧栏虚拟列表固定行高契约", () => {
  it("Composer 光标移离 @词 自动收起弹层、支持返回键关闭、放行 Shift+Enter，且高亮项自动滚入视口", async () => {
    vi.useFakeTimers();
    vi.spyOn(connection, "invoke").mockResolvedValue({
      type: "workspace_search",
      matches: [
        { path: "src/a.ts", line: null, preview: null },
        { path: "src/b.ts", line: null, preview: null },
      ],
    });

    const session = testSession({ id: "s-at", cwd: "/repo" });
    useMesh.setState({ sessions: [session], activeId: session.id });

    render(<Composer session={session} />);
    const textarea = screen.getByRole("textbox") as HTMLTextAreaElement;
    textarea.focus();
    fireEvent.change(textarea, { target: { value: "请看 @src", selectionStart: 7 } });

    await act(async () => {
      vi.advanceTimersByTime(150);
      await Promise.resolve();
    });
    expect(screen.getByRole("listbox", { name: "提及工作区文件" })).toBeTruthy();

    // 1) Shift+Enter 不被弹层拦截为插入文件（放行换行）
    const preventSpy = vi.fn();
    expect(
      handleMentionKeyDown(
        {
          key: "Enter",
          shiftKey: true,
          metaKey: false,
          ctrlKey: false,
          altKey: false,
          preventDefault: preventSpy,
        },
        [{ path: "src/a.ts", line: null, preview: null }],
        0,
        () => undefined,
        () => undefined,
      ),
    ).toBe(false);
    expect(preventSpy).not.toHaveBeenCalled();

    // 2) 方向键将光标移离 @src（selection 7 -> 1 触发 React onSelect）：弹层立即收起不再劫持回车
    textarea.setSelectionRange(1, 1);
    fireEvent.select(textarea);
    expect(screen.queryByRole("listbox", { name: "提及工作区文件" })).toBeNull();

    // 3) 光标再次移回 @src 末尾（selection 1 -> 7）自动恢复弹层，且系统返回键按 overlay 优先级收起弹层
    textarea.setSelectionRange(7, 7);
    fireEvent.select(textarea);
    await act(async () => {
      vi.advanceTimersByTime(150);
      await Promise.resolve();
    });
    expect(screen.getByRole("listbox", { name: "提及工作区文件" })).toBeTruthy();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(screen.queryByRole("listbox", { name: "提及工作区文件" })).toBeNull();

    // 4) FileMentionPopover activeIndex 切换时仅在列表容器内夹紧 scrollTop，不调用 scrollIntoView 避免连带滚动祖先
    const scrollIntoViewSpy = vi.fn();
    HTMLElement.prototype.scrollIntoView = scrollIntoViewSpy;
    const pop = render(
      <FileMentionPopover
        query="src"
        matches={[
          { path: "src/1.ts", line: null, preview: null },
          { path: "src/2.ts", line: null, preview: null },
        ]}
        loading={false}
        activeIndex={0}
        onHoverIndex={() => undefined}
        onSelect={() => undefined}
      />,
    );
    const listEl = pop.container.querySelector('[role="listbox"] > div:last-child') as HTMLElement;
    const item1 = listEl.children[1] as HTMLElement;
    vi.spyOn(listEl, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 100, 260, 80));
    vi.spyOn(item1, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 190, 260, 32));
    listEl.scrollTop = 0;
    scrollIntoViewSpy.mockClear();
    pop.rerender(
      <FileMentionPopover
        query="src"
        matches={[
          { path: "src/1.ts", line: null, preview: null },
          { path: "src/2.ts", line: null, preview: null },
        ]}
        loading={false}
        activeIndex={1}
        onHoverIndex={() => undefined}
        onSelect={() => undefined}
      />,
    );
    expect(scrollIntoViewSpy).not.toHaveBeenCalled();
    expect(listEl.scrollTop).toBe(42);
  });

  it("SessionRow 固定盒高真源与 CSS 零外边距严格对齐，超 40 条搜索与归档虚拟列表行高 1:1 匹配", () => {
    expect(sessionRowHeight(false, false)).toBe(DESKTOP_ROW_HEIGHT);
    expect(sessionRowHeight(true, false)).toBe(MOBILE_ROW_HEIGHT);
    expect(sessionRowHeight(false, true)).toBe(DESKTOP_SUB_ROW_HEIGHT);
    expect(sessionRowHeight(true, true)).toBe(MOBILE_SUB_ROW_HEIGHT);
    expect([
      DESKTOP_ROW_HEIGHT,
      MOBILE_ROW_HEIGHT,
      DESKTOP_SUB_ROW_HEIGHT,
      MOBILE_SUB_ROW_HEIGHT,
    ]).toEqual([36, 48, 52, 56]);

    const cssText = readFileSync(
      resolve(process.cwd(), "src/views/sidebar/SessionRow.module.css"),
      "utf8",
    );
    expect(cssText).not.toContain("height: auto");
    expect(cssText).not.toContain("margin: 1px 0");
    expect(cssText).toContain("height: 36px;");
    expect(cssText).toContain("height: 52px;");
    expect(cssText).toContain("height: 56px;");

    vi.spyOn(connection, "invoke").mockResolvedValue({ type: "search_sessions", hits: [] });
    const sessions: Session[] = Array.from({ length: 50 }, (_, i) =>
      testSession({
        id: `s-${i}`,
        title: `批量检索会话 ${i}`,
        archived: i === 45,
      }),
    );
    useMesh.setState({ sessions, activeId: "s-0" });

    const searchView = render(<SessionList query="批量检索" narrow={false} />);
    const renderedSearchRows = searchView.container.querySelectorAll("[data-session-id]");
    expect(renderedSearchRows.length).toBe(40);
    for (const rowEl of renderedSearchRows) {
      expect(rowEl.className).toContain("rowSub");
    }
    const searchSpacers = searchView.container.querySelectorAll('div[aria-hidden="true"]');
    const searchBottomSpacer = searchSpacers[searchSpacers.length - 1] as HTMLElement;
    expect(parseInt(searchBottomSpacer.style.height, 10)).toBe(10 * DESKTOP_SUB_ROW_HEIGHT);
    searchView.unmount();

    const archivedSessions: Session[] = Array.from({ length: 45 }, (_, i) =>
      testSession({
        id: `arch-${i}`,
        title: `归档项 ${i}`,
        archived: true,
      }),
    );
    useMesh.setState({ sessions: archivedSessions, activeId: null });

    const sideView = render(<Sidebar narrow active onCollapse={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: /已归档/ }));
    const archRows = sideView.container.querySelectorAll("[data-session-id]");
    expect(archRows.length).toBe(40);
    for (const rowEl of archRows) {
      expect(rowEl.className).not.toContain("rowSub");
    }
    const archSpacers = sideView.container.querySelectorAll(
      '[class*="archBody"] div[aria-hidden="true"]',
    );
    const archBottom = archSpacers[archSpacers.length - 1] as HTMLElement;
    expect(parseInt(archBottom.style.height, 10)).toBe(5 * MOBILE_ROW_HEIGHT);
  });
});
