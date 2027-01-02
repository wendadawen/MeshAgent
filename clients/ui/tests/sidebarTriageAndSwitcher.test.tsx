// Phase 4-A4 综合单测：视觉退让、PREVIEW=3 放行、500ms shiftGuard、悬停预加载、
// 顶栏待处理分诊跳转、Mod+K 快切、Ctrl+Tab 乒乓、布局持久化与最大化、窄屏 FAB 与 Bottom Sheet。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef } from "react";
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
import { useUpdater } from "../src/state/updater";
import { AppShell } from "../src/views/AppShell";
import { TopBar } from "../src/views/chat/TopBar";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { SessionList } from "../src/views/sidebar/SessionList";
import { SessionRow } from "../src/views/sidebar/SessionRow";
import { SHIFT_GUARD_MS, createSidebarShiftGuard } from "../src/views/sidebar/shiftGuard";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { DEFAULT_TEST_CAPS, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

const makeSession = (overrides: Partial<Session> & { id: string; title: string }) =>
  testSession({
    model: "gpt-5.4",
    cwd: "/tmp/proj-a",
    permission: "auto",
    created_at: 1_000,
    updated_at: 2_000,
    ...overrides,
  });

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
    });
    resetMeshState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      narrowView: "chat",
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("SessionRow 正确标记视觉退让分级，不展示突兀的历史子会话计数角标，活跃协作仅用左侧状态点表达", () => {
    const cases: {
      session: Session;
      waitingCollab?: boolean;
      busyChild?: number;
      exp: string;
      word?: string;
    }[] = [
      { session: makeSession({ id: "i", title: "空闲" }), exp: "idle" },
      { session: makeSession({ id: "r", title: "运行中", status: "running" }), exp: "running" },
      { session: makeSession({ id: "u", title: "未读完成", unread: true }), exp: "unread" },
      {
        session: makeSession({ id: "e", title: "未读失败", status: "error", unread: true }),
        exp: "error",
        word: "出错",
      },
      {
        session: makeSession({ id: "w", title: "等命令", status: "waiting_approval" }),
        exp: "waiting",
        word: "待审批",
      },
      {
        session: makeSession({ id: "wc", title: "子命令冒泡" }),
        waitingCollab: true,
        busyChild: 1,
        exp: "waiting",
        word: "待审批",
      },
      {
        session: makeSession({ id: "rc", title: "子运行中" }),
        busyChild: 2,
        exp: "running",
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
          busyChildCount={c.busyChild}
          onSelect={() => {}}
        />,
      );
      const row = view.container.querySelector(`[data-session-id="${c.session.id}"]`);
      expect(row?.getAttribute("data-attention")).toBe(c.exp);
      for (const word of ["待审批", "出错"]) {
        expect(view.queryAllByText(word)).toHaveLength(word === c.word ? 1 : 0);
      }
      expect(row?.querySelector('button[title*="子会话"]')).toBeNull();
      expect(row?.querySelector('[aria-label*="个协作"]')).toBeNull();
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

    // 折叠分组：胶囊仅统计与最高优先级圆点同级的数量（1 条未读失败），不与运行中/普通未读混加误导。
    fireEvent.click(view.getByRole("button", { name: "proj-a" }));
    const groupHeader = view.container.querySelector('[aria-expanded="false"]');
    expect(groupHeader?.textContent).toContain("1");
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

  it("侧栏正常滚动导致视口坐标偏移 >12px 后，立即点击会话行绝不被 shiftGuard 误吞", () => {
    vi.useFakeTimers();
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const s1 = makeSession({ id: "sc-1", title: "滚动会话一", updated_at: 2_000 });
    const s2 = makeSession({ id: "sc-2", title: "滚动会话二", updated_at: 1_000 });
    useMesh.setState({ sessions: [s1, s2], activeId: null });

    let scrollTop = 0;
    const containerTop = 100;
    const contentTops: Record<string, number> = { "sc-1": 0, "sc-2": 44 };

    function ScrollHarness() {
      const ref = useRef<HTMLDivElement | null>(null);
      return (
        <div ref={ref} data-testid="scroll-host">
          <SessionList query="" narrow={false} scrollRef={ref} />
        </div>
      );
    }

    const view = render(<ScrollHarness />);
    const host = view.getByTestId("scroll-host");
    Object.defineProperty(host, "scrollTop", {
      get: () => scrollTop,
      configurable: true,
    });
    vi.spyOn(host, "getBoundingClientRect").mockImplementation(
      () => ({ top: containerTop }) as DOMRect,
    );
    for (const id of ["sc-1", "sc-2"]) {
      const el = view.container.querySelector(`[data-session-id="${id}"]`) as HTMLElement;
      vi.spyOn(el, "getBoundingClientRect").mockImplementation(
        () => ({ top: containerTop + contentTops[id]! - scrollTop }) as DOMRect,
      );
    }

    // 先记录稳定基线并等待初始布局锁窗口过期，随后模拟用户向下滚动 80px 并触发后台重绘。
    act(() => {
      useMesh.setState({ sessions: [{ ...s1 }, { ...s2 }] });
    });
    vi.advanceTimersByTime(SHIFT_GUARD_MS + 50);

    scrollTop = 80;
    act(() => {
      useMesh.setState({ sessions: [{ ...s1 }, { ...s2, unread: true }] });
    });

    // 滚动后 0ms 内立即用真实指针点击（detail=1），绝不被 shiftGuard 吞掉。
    fireEvent.click(view.getByText("滚动会话二"), { detail: 1 });
    expect(selectSpy).toHaveBeenCalledWith("sc-2");
  });
});

describe("顶栏待处理分诊、Mod+K 快切、Ctrl+Tab 乒乓与工作区最大化", () => {
  beforeEach(() => {
    resetMruSessions();
    usePrefs.setState({
      sideCollapsed: false,
      panelExpanded: false,
      panelMaximized: false,
    });
    vi.spyOn(connection, "capabilities").mockReturnValue(DEFAULT_TEST_CAPS);
    resetMeshState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      narrowView: "chat",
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

  it("TopBar 待处理胶囊在侧栏展开时隐藏防重复、侧栏收起后 N>0 点击直达最高优目标，且不再重复渲染工作区最大化按钮", () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const cur = makeSession({ id: "cur", title: "当前会话" });
    useMesh.setState({ sessions: [cur], activeId: "cur" });

    const view = render(
      <TopBar session={cur} narrow={false} collapsed={true} onExpand={() => {}} />,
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

    // 桌面端侧栏已展开时隐藏顶栏待处理胶囊，避免与侧栏收件箱重复。
    view.rerender(<TopBar session={cur} narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(view.queryByLabelText(/待处理/)).toBeNull();

    // 展开工作区后，最大化按钮归属右侧工作区顶栏唯一持有，TopBar 不重复显示。
    act(() => togglePanel("cur", false));
    expect(usePrefs.getState().panelExpanded).toBe(true);
    expect(view.queryByTitle("最大化工作区")).toBeNull();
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

    // Mod+Alt+E 切换桌面端工作区最大化 / 还原，且兼容 macOS Option+E 死键（key="Dead", code="KeyE"）。
    fireEvent.keyDown(window, { key: "Dead", code: "KeyE", metaKey: true, altKey: true });
    expect(usePrefs.getState().panelMaximized).toBe(true);
    expect(view.queryByTitle(/Mod\+Alt\+E/)).toBeNull();
    fireEvent.keyDown(window, { key: "Dead", code: "KeyE", metaKey: true, altKey: true });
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

describe("窄屏 Dialog Bottom Sheet 与移动端顶栏新建入口", () => {
  beforeEach(() => {
    vi.spyOn(connection, "capabilities").mockReturnValue(DEFAULT_TEST_CAPS);
    resetMeshState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      narrowView: "list",
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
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

  it("窄屏 Sidebar 在顶栏提供新建会话入口并移除悬浮 FAB 与项目行整组归档按钮", () => {
    const openNewSpy = vi.spyOn(actionsMod, "openNewChat").mockImplementation(() => {});
    const s1 = makeSession({ id: "m1", title: "移动端会话", cwd: "/tmp/proj-a" });
    useMesh.setState({ sessions: [s1], activeId: s1.id });

    const view = render(<Sidebar narrow active onCollapse={() => {}} />);
    expect(view.container.querySelector('button[class*="fab"]')).toBeNull();
    expect(view.container.querySelector('button[title^="归档「proj-a」"]')).toBeNull();

    const topBar = view.container.querySelector('[class*="top"]');
    const newBtn = topBar?.querySelector<HTMLButtonElement>('button[aria-label="新建会话"]');
    expect(newBtn).toBeTruthy();
    expect(newBtn?.disabled).toBe(false);

    fireEvent.click(newBtn!);
    expect(openNewSpy).toHaveBeenCalledTimes(1);

    // 离线时顶栏新建会话按钮自动禁用。
    act(() => {
      useMesh.setState({
        connection: { state: "disconnected", reason: null },
        reconnectGrace: null,
      });
    });
    expect(newBtn?.disabled).toBe(true);
  });

  it("窄屏下 ConnBanner 与 UpdateBanner 位于外层壳顶部，在 list/chat/panel 三页均可见且不被 inert 屏蔽", () => {
    vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
      matches: query.includes("max-width: 959px"),
      media: query,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false,
    }));
    useMesh.setState({
      hubId: "hub-1",
      hubName: "测试 Hub",
      connection: { state: "reconnecting", attempt: 2 },
      reconnectGrace: null,
      narrowView: "list",
    });
    useUpdater.setState({
      supported: true,
      state: { status: "available", current: "0.7.0", version: "0.9.0", notes: null },
      dismissedVersion: null,
    });

    const view = render(<AppShell />);
    for (const v of ["list", "chat", "panel"] as const) {
      act(() => {
        useMesh.setState({ narrowView: v });
      });
      const connText = view.getByText(/测试 Hub 已断开，重连中（2）/);
      const updateText = view.getByText(/发现新版本 v0\.9\.0/);
      expect(connText.closest("main")).toBeNull();
      expect(updateText.closest("main")).toBeNull();
      expect(connText.closest("[inert]")).toBeNull();
      expect(updateText.closest("[inert]")).toBeNull();
    }
    useUpdater.setState({ state: { status: "idle", current: "" }, dismissedVersion: null });
  });
});
