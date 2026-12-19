// Phase 4-A4 综合单测：视觉退让、PREVIEW=3 放行、500ms shiftGuard、悬停预加载、
// 顶栏待处理分诊跳转、Mod+K 快切、Ctrl+Tab 乒乓、布局持久化与最大化、窄屏 FAB 与 Bottom Sheet。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Dialog } from "../src/components/overlays";
import * as actionsMod from "../src/state/actions";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import {
  computeTriageQueue,
  getPingPongTarget,
  recordMruSession,
  resetMruSessions,
} from "../src/state/triage";
import type { Session } from "../src/state/types";
import { togglePanel } from "../src/state/ui";
import { AppShell } from "../src/views/AppShell";
import { TopBar } from "../src/views/chat/TopBar";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { SessionList } from "../src/views/sidebar/SessionList";
import { SessionRow } from "../src/views/sidebar/SessionRow";
import { SHIFT_GUARD_MS, createSidebarShiftGuard } from "../src/views/sidebar/shiftGuard";
import { SidebarFab } from "../src/views/sidebar/SidebarFab";
import { testConnectedState } from "./fixtures/bridge";

function makeSession(overrides: Partial<Session> & { id: string; title: string }): Session {
  return {
    provider: "codex",
    model: "gpt-5.4",
    effort: null,
    fast: false,
    thinking: false,
    context_tier: null,
    cwd: "/tmp/proj-a",
    permission: "auto",
    status: "idle",
    external_id: null,
    parent_id: null,
    archived: false,
    unread: false,
    pinned_at: null,
    context_used: 0,
    context_limit: 0,
    process_alive: false,
    created_at: 1_000,
    updated_at: 2_000,
    ...overrides,
  };
}

function mockMatchMedia(hoverFine: boolean) {
  vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
    matches: query.includes("hover: hover") && query.includes("pointer: fine") ? hoverFine : false,
    media: query,
    onchange: null,
    addListener: () => {},
    removeListener: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    dispatchEvent: () => false,
  }));
}

describe("侧栏视觉退让、PREVIEW=3、shiftGuard 与悬停预加载", () => {
  beforeEach(() => {
    resetMruSessions();
    usePrefs.setState({
      sideCollapsed: false,
      panelExpanded: false,
      panelMaximized: false,
      sidebarFilter: "project",
    });
    useMesh.setState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      sessions: [],
      activeId: null,
      mode: "chat",
      narrowView: "chat",
      panels: {},
      dialog: null,
      lightbox: null,
      runStartedAt: {},
      pendingVersion: 0,
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("SessionRow 正确标记视觉退让分级与活跃子会话微角标（无嵌套按钮）", () => {
    const cases: { session: Session; waitingCollab?: boolean; busyChild?: number; exp: string }[] =
      [
        { session: makeSession({ id: "i", title: "空闲" }), exp: "idle" },
        { session: makeSession({ id: "r", title: "运行中", status: "running" }), exp: "running" },
        { session: makeSession({ id: "u", title: "未读完成", unread: true }), exp: "unread" },
        {
          session: makeSession({ id: "e", title: "未读失败", status: "error", unread: true }),
          exp: "error",
        },
        {
          session: makeSession({ id: "w", title: "待审批", status: "waiting_approval" }),
          exp: "waiting",
        },
        {
          session: makeSession({ id: "wc", title: "子审批冒泡" }),
          waitingCollab: true,
          busyChild: 1,
          exp: "waiting",
        },
      ];
    for (const c of cases) {
      const view = render(
        <SessionRow
          session={c.session}
          active={false}
          unread={c.session.unread}
          pinned={false}
          runStartedAt={null}
          waitingCollab={c.waitingCollab}
          childCount={c.busyChild ? 2 : 0}
          busyChildCount={c.busyChild}
          onSelect={() => {}}
        />,
      );
      const row = view.container.querySelector(`[data-session-id="${c.session.id}"]`);
      expect(row?.getAttribute("data-attention")).toBe(c.exp);
      if (c.busyChild) {
        expect(row?.textContent).toContain("2");
        expect(row?.querySelector('button[title*="子会话"]')).toBeNull();
      }
      view.unmount();
    }
  });

  it("项目分组默认 PREVIEW=3 不折叠第 4 条后的运行中、待审批、未读与当前激活会话，折叠组显示优先级计数", () => {
    useMesh.setState({
      activeId: "s6",
      sessions: [
        makeSession({ id: "s1", title: "普通1", updated_at: 9_000 }),
        makeSession({ id: "s2", title: "普通2", updated_at: 8_000 }),
        makeSession({ id: "s3", title: "普通3", updated_at: 7_000 }),
        makeSession({ id: "s4", title: "隐藏普通4", updated_at: 6_000 }),
        makeSession({ id: "s5", title: "第5运行中", status: "running", updated_at: 5_000 }),
        makeSession({ id: "s6", title: "第6当前激活", updated_at: 4_000 }),
        makeSession({ id: "s7", title: "第7未读完成", unread: true, updated_at: 3_000 }),
        makeSession({
          id: "s8",
          title: "第8未读失败",
          status: "error",
          unread: true,
          updated_at: 2_000,
        }),
      ],
    });
    const view = render(<SessionList query="" narrow={false} />);
    expect(view.queryByTitle("隐藏普通4")).toBeNull();
    expect(view.getByTitle("第5运行中")).toBeTruthy();
    expect(view.getByTitle("第6当前激活")).toBeTruthy();
    expect(view.getByTitle("第7未读完成")).toBeTruthy();
    expect(view.getByTitle("第8未读失败")).toBeTruthy();
    expect(view.getByText("更多 (1)")).toBeTruthy();

    // 折叠分组：展示聚合待关注/活跃数量（运行中 + 未读完成 + 未读失败 = 3）。
    fireEvent.click(view.getByRole("button", { name: "proj-a" }));
    const groupHeader = view.container.querySelector('[aria-expanded="false"]');
    expect(groupHeader?.textContent).toContain("3");
  });

  it("shiftGuard 在非用户重排后锁定 500ms 阻止指针误击，放行键盘激活与用户主动操作", () => {
    let clock = 1_000;
    const guard = createSidebarShiftGuard({ lockMs: SHIFT_GUARD_MS, now: () => clock });
    guard.record([
      { id: "a", top: 0 },
      { id: "b", top: 32 },
    ]);
    expect(guard.isLocked("a")).toBe(false);

    // 后台事件导致 b 上浮、a 下移：两者均锁定 500ms。
    guard.record([
      { id: "b", top: 0 },
      { id: "a", top: 32 },
    ]);
    expect(guard.isLocked("a")).toBe(true);
    expect(guard.shouldBlockClick("a", 1)).toBe(true);
    expect(guard.shouldBlockClick("a", 0)).toBe(false); // 键盘激活放行

    clock += SHIFT_GUARD_MS - 1;
    expect(guard.isLocked("a")).toBe(true);
    clock += 1;
    expect(guard.isLocked("a")).toBe(false);

    // 用户主动触发变更立刻解除锁定。
    guard.record([
      { id: "a", top: 0 },
      { id: "b", top: 32 },
    ]);
    expect(guard.isLocked("a")).toBe(true);
    guard.record(
      [
        { id: "b", top: 0 },
        { id: "a", top: 32 },
      ],
      true,
    );
    expect(guard.isLocked("a")).toBe(false);
    expect(guard.isLocked("b")).toBe(false);
  });

  it("SessionRow 仅在桌面 hover 设备悬停满 150ms 后触发预加载，提前移出则取消", () => {
    vi.useFakeTimers();
    mockMatchMedia(true);
    const onPrefetch = vi.fn();
    const s = makeSession({ id: "pref-1", title: "预加载测试" });
    const view = render(
      <SessionRow
        session={s}
        active={false}
        unread={false}
        pinned={false}
        runStartedAt={null}
        onSelect={() => {}}
        onPrefetch={onPrefetch}
      />,
    );
    const row = view.container.querySelector('[data-session-id="pref-1"]')!;
    fireEvent.pointerEnter(row);
    vi.advanceTimersByTime(100);
    expect(onPrefetch).not.toHaveBeenCalled();
    fireEvent.pointerLeave(row);
    vi.advanceTimersByTime(150);
    expect(onPrefetch).not.toHaveBeenCalled();

    fireEvent.pointerEnter(row);
    vi.advanceTimersByTime(150);
    expect(onPrefetch).toHaveBeenCalledTimes(1);
    expect(onPrefetch).toHaveBeenCalledWith("pref-1");
  });
});

describe("顶栏待处理分诊、Mod+K 快切、Ctrl+Tab 乒乓与工作区最大化", () => {
  beforeEach(() => {
    resetMruSessions();
    usePrefs.setState({
      sideCollapsed: false,
      panelExpanded: false,
      panelMaximized: false,
      sidebarFilter: "project",
    });
    vi.spyOn(connection, "capabilities").mockReturnValue({
      platform: "macos",
      canStartLocalHub: false,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    });
    useMesh.setState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      sessions: [],
      activeId: null,
      mode: "chat",
      narrowView: "chat",
      panels: {},
      dialog: null,
      lightbox: null,
      quotas: [],
      collabs: {},
      runStartedAt: {},
      pendingVersion: 0,
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("triage 优先级严格为 待审批(含子会话冒泡) > 未读失败 > 未读完成，并排除当前会话", () => {
    const sessions = [
      makeSession({ id: "cur", title: "当前", status: "waiting_approval", updated_at: 9_000 }),
      makeSession({ id: "u", title: "未读完成", unread: true, updated_at: 8_000 }),
      makeSession({
        id: "e",
        title: "未读失败",
        status: "error",
        unread: true,
        updated_at: 4_000,
      }),
      makeSession({ id: "pw", title: "子待批父会话", updated_at: 3_000 }),
      makeSession({
        id: "cw",
        title: "待批子会话",
        parent_id: "pw",
        status: "waiting_approval",
        updated_at: 3_500,
      }),
      makeSession({ id: "arch", title: "已归档", archived: true, unread: true, updated_at: 9_999 }),
    ];
    const queue = computeTriageQueue(sessions, "cur");
    expect(queue.map((q) => [q.session.id, q.level])).toEqual([
      ["pw", "waiting"],
      ["e", "error"],
      ["u", "unread"],
    ]);
  });

  it("TopBar 待处理胶囊在 N=0 隐藏、N>0 点击直达最高优目标，且支持桌面工作区最大化/还原", () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const cur = makeSession({ id: "cur", title: "当前会话" });
    useMesh.setState({ sessions: [cur], activeId: "cur" });

    const view = render(
      <TopBar session={cur} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    expect(view.queryByLabelText(/待处理/)).toBeNull();
    expect(view.queryByTitle("最大化工作区")).toBeNull();

    act(() => {
      useMesh.setState({
        sessions: [
          cur,
          makeSession({ id: "u", title: "完成未读", unread: true, updated_at: 9_000 }),
          makeSession({
            id: "w",
            title: "紧急审批",
            status: "waiting_approval",
            updated_at: 2_000,
          }),
        ],
      });
    });

    const pill = view.getByRole("button", { name: "待处理 2，跳到下一待处理会话" });
    fireEvent.click(pill);
    expect(selectSpy).toHaveBeenCalledWith("w");

    // 展开工作区后出现最大化按钮并持久化到 usePrefs。
    act(() => togglePanel("cur", false));
    expect(usePrefs.getState().panelExpanded).toBe(true);
    const maxBtn = view.getByTitle("最大化工作区");
    fireEvent.click(maxBtn);
    expect(usePrefs.getState().panelMaximized).toBe(true);
    fireEvent.click(view.getByTitle("还原工作区"));
    expect(usePrefs.getState().panelMaximized).toBe(false);
  });

  it("QuickSwitcher 支持模糊筛选、优先级排序、方向键+回车跳转、Esc 归还焦点与输入法保护", () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    trigger.focus();

    useMesh.setState({
      activeId: "s1",
      sessions: [
        makeSession({ id: "s1", title: "主修复任务", cwd: "/repo/alpha", updated_at: 9_000 }),
        makeSession({
          id: "s2",
          title: "上线审批",
          cwd: "/repo/beta",
          status: "waiting_approval",
          updated_at: 1_000,
        }),
        makeSession({
          id: "s3",
          title: "文档梳理",
          cwd: "/repo/gamma",
          unread: true,
          updated_at: 5_000,
        }),
      ],
    });
    const onClose = vi.fn();
    const view = render(<QuickSwitcher open onClose={onClose} />);
    const options = view.getAllByRole("option");
    expect(options.map((el) => el.getAttribute("data-session-id"))).toEqual(["s2", "s3", "s1"]);

    const input = view.getByLabelText("搜索会话");
    // 输入法组词期间忽略 Enter。
    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(selectSpy).not.toHaveBeenCalled();
    fireEvent.compositionEnd(input);

    // 按目录过滤并验证父组件重绘传入新内联 onClose 不清空查询词，再回车跳转。
    fireEvent.change(input, { target: { value: "gamma" } });
    view.rerender(<QuickSwitcher open onClose={() => onClose()} />);
    expect((view.getByLabelText("搜索会话") as HTMLInputElement).value).toBe("gamma");
    fireEvent.keyDown(input, { key: "Enter" });
    expect(selectSpy).toHaveBeenCalledWith("s3");
    expect(onClose).toHaveBeenCalledTimes(1);
    // 选定会话后关闭弹层：不得把焦点强行拉回触发按钮。
    view.rerender(<QuickSwitcher open={false} onClose={onClose} />);
    expect(document.activeElement).not.toBe(trigger);

    // 重新打开后按 Esc 取消：不跳转且关闭后归还焦点。
    trigger.focus();
    view.rerender(<QuickSwitcher open onClose={onClose} />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(2);
    view.rerender(<QuickSwitcher open={false} onClose={onClose} />);
    expect(document.activeElement).toBe(trigger);
    trigger.remove();
  });

  it("AppShell 持久化侧栏折叠、支持 Mod+K 快切、Mod+Alt+E 最大化与 Ctrl+Tab 乒乓切回", () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation((id) => {
      useMesh.setState({ activeId: id });
    });
    const s1 = makeSession({ id: "s1", title: "会话一", updated_at: 5_000 });
    const s2 = makeSession({ id: "s2", title: "会话二", updated_at: 4_000 });
    const s3 = makeSession({ id: "s3", title: "会话三", unread: true, updated_at: 3_000 });
    useMesh.setState({ sessions: [s1, s2, s3], activeId: "s1" });

    const view = render(<AppShell />);
    act(() => useMesh.setState({ activeId: "s2" }));
    expect(getPingPongTarget(useMesh.getState().sessions, "s2")).toBe("s1");

    // Ctrl+Tab 在 s2 <-> s1 之间乒乓切换。
    fireEvent.keyDown(window, { key: "Tab", ctrlKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith("s1");
    fireEvent.keyDown(window, { key: "Tab", ctrlKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith("s2");

    // Mod+B 折叠侧栏并持久化。
    fireEvent.keyDown(window, { key: "b", metaKey: true });
    expect(usePrefs.getState().sideCollapsed).toBe(true);

    // Mod+K 打开快切弹层。
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    expect(screen.getByRole("dialog", { name: "快速切换会话" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "快速切换会话" })).toBeNull();

    // Mod+Alt+E 切换桌面端工作区最大化 / 还原，且 AppShell 不再渲染遮挡顶栏的悬浮还原按钮（不含 Mod 文案）。
    fireEvent.keyDown(window, { key: "e", metaKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(true);
    expect(view.queryByTitle(/Mod\+Alt\+E/)).toBeNull();
    fireEvent.keyDown(window, { key: "e", metaKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(false);

    // Mod+Shift+J 一键跳到未读待处理会话。
    fireEvent.keyDown(window, { key: "j", metaKey: true, shiftKey: true });
    expect(selectSpy).toHaveBeenLastCalledWith("s3");
  });

  it("recordMruSession 无历史时回落到最近更新的主会话", () => {
    resetMruSessions();
    const sessions = [
      makeSession({ id: "a", title: "A", updated_at: 1_000 }),
      makeSession({ id: "b", title: "B", updated_at: 3_000 }),
    ];
    recordMruSession("a");
    expect(getPingPongTarget(sessions, "a")).toBe("b");
  });
});

describe("窄屏 Dialog Bottom Sheet 与移动端 SidebarFab", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("Dialog 包含 Bottom Sheet 顶部拖拽把手指示条并正常关闭", () => {
    const onClose = vi.fn();
    const view = render(
      <Dialog title="测试弹窗" onClose={onClose}>
        <div>内容</div>
      </Dialog>,
    );
    const dialog = view.getByRole("dialog", { name: "测试弹窗" });
    expect(dialog.querySelector('[class*="sheetHandle"]')).not.toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("SidebarFab 下滚缩圆为纯图标，回顶或停顿后恢复展开", () => {
    vi.useFakeTimers();
    const scrollEl = document.createElement("div");
    let scrollTop = 0;
    Object.defineProperty(scrollEl, "scrollTop", {
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });
    const scrollRef = createRef<HTMLDivElement>();
    (scrollRef as { current: HTMLDivElement | null }).current = scrollEl;
    const onClick = vi.fn();

    const view = render(<SidebarFab scrollRef={scrollRef} onClick={onClick} />);
    const fab = view.getByRole("button", { name: "新建会话" });
    expect(fab.getAttribute("data-compact")).toBeNull();

    // 向下滚动超过阈值 -> 缩圆
    act(() => {
      scrollTop = 80;
      scrollEl.dispatchEvent(new Event("scroll"));
    });
    expect(fab.getAttribute("data-compact")).toBe("true");

    // 停顿超过 650ms -> 恢复
    act(() => {
      vi.advanceTimersByTime(650);
    });
    expect(fab.getAttribute("data-compact")).toBeNull();

    // 再次下滚缩圆，然后回到顶部 -> 立即恢复
    act(() => {
      scrollTop = 120;
      scrollEl.dispatchEvent(new Event("scroll"));
    });
    expect(fab.getAttribute("data-compact")).toBe("true");
    act(() => {
      scrollTop = 0;
      scrollEl.dispatchEvent(new Event("scroll"));
    });
    expect(fab.getAttribute("data-compact")).toBeNull();

    fireEvent.click(fab);
    expect(onClick).toHaveBeenCalledTimes(1);
  });
});
