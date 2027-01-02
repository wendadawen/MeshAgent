// 搜索重跳、@文件补全与侧栏虚拟列表行高回归。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { FileContent, Session } from "../src/state/types";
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
import { stubInvoke } from "./fixtures/invoke";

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
    stubInvoke().mockResolvedValue({
      type: "workspace_search",
      truncated: false,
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
    const listEl = pop.container.querySelector('[role="listbox"]') as HTMLElement;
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

  it("SessionRow 固定盒高真源与超 40 条搜索及归档虚拟列表行高 1:1 匹配", () => {
    expect(sessionRowHeight(false, false)).toBe(DESKTOP_ROW_HEIGHT);
    expect(sessionRowHeight(true, false)).toBe(MOBILE_ROW_HEIGHT);
    expect(sessionRowHeight(false, true)).toBe(DESKTOP_SUB_ROW_HEIGHT);
    expect(sessionRowHeight(true, true)).toBe(MOBILE_SUB_ROW_HEIGHT);
    expect([
      DESKTOP_ROW_HEIGHT,
      MOBILE_ROW_HEIGHT,
      DESKTOP_SUB_ROW_HEIGHT,
      MOBILE_SUB_ROW_HEIGHT,
    ]).toEqual([32, 48, 48, 56]);

    stubInvoke().mockResolvedValue({ type: "search_sessions", hits: [] });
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
