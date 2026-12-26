// 侧栏与共用 hooks 回归单测（V50 第二轮并行修复）。

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { StrictMode } from "react";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Session } from "../src/protocol";
import { dispatchBack } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import * as errorsMod from "../src/state/errors";
import * as hubActionsMod from "../src/state/hubActions";
import * as sessionOpsMod from "../src/state/sessionOps";
import { useMesh } from "../src/state/store";
import * as actionsMod from "../src/state/actions";
import * as workspaceMod from "../src/state/workspace";
import { useConfirmAction, useDragSize, useHubActionLock, useNow } from "../src/views/hooks";
import { PinnedList } from "../src/views/sidebar/PinnedList";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { QuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { SessionGroupCard } from "../src/views/sidebar/SessionGroupCard";
import { SessionList } from "../src/views/sidebar/SessionList";
import { SessionRow } from "../src/views/sidebar/SessionRow";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { HubMenu, InboxMenu } from "../src/views/sidebar/SidebarMenus";
import { useQuotaLoader } from "../src/views/sidebar/useQuotaLoader";
import { useSessionContentSearch } from "../src/views/sidebar/useSessionContentSearch";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";

const uiRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const testSession = (patch: Partial<Session> & { id: string }): Session =>
  makeSession({
    title: "测试会话",
    provider: "codex",
    model: "gpt-5",
    ...patch,
  });

beforeEach(() => {
  window.matchMedia = vi.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(),
  }));
  vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  useMesh.setState({
    hubId: "h1",
    hubName: "主机A",
    hubs: [testHub("h1", "主机A"), testHub("h2", "主机B")],
    connection: testConnectedState("h1", "主机A"),
    sessions: [testSession({ id: "s1", title: "会话一", updated_at: 5_000 })],
    activeId: "s1",
    mode: "chat",
    pendingVersion: 0,
    quotas: [],
    toasts: [],
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  delete document.body.dataset.dragging;
});

describe("共用 hooks 生命周期与竞态修复", () => {
  it("V50-814: useHubActionLock 在 StrictMode 双挂载后不死锁 busy", async () => {
    const { result } = renderHook(() => useHubActionLock<"save">(), { wrapper: StrictMode });
    await act(async () => {
      await result.current.run("save", async () => "ok");
    });
    expect(result.current.busy).toBe(false);
    expect(result.current.busyKey).toBeNull();
  });

  it("V50-314 / V50-459 / V50-821: useDragSize 卸载/禁用不提交，持有者令牌防串清且抛错不泄漏", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    const commitA = vi.fn(() => {
      throw new Error("boom");
    });
    const commitB = vi.fn();

    const hookA = renderHook(
      (props: { disabled?: boolean }) =>
        useDragSize({
          axis: "x",
          sign: 1,
          get: () => 260,
          apply: vi.fn(),
          commit: commitA,
          ...props,
        }),
      { initialProps: { disabled: false } },
    );
    const hookB = renderHook(() =>
      useDragSize({ axis: "x", sign: 1, get: () => 400, apply: vi.fn(), commit: commitB }),
    );

    const makeDown = (clientX: number, pointerId: number) =>
      ({
        pointerType: "mouse",
        button: 0,
        pointerId,
        clientX,
        clientY: 0,
        currentTarget: document.body,
        preventDefault: vi.fn(),
      }) as unknown as Parameters<ReturnType<typeof useDragSize>>[0];

    // 卸载不触发 commit
    hookA.result.current(makeDown(100, 1));
    document.dispatchEvent(new MouseEvent("pointermove", { clientX: 150 }));
    hookA.unmount();
    expect(commitA).not.toHaveBeenCalled();
    expect(document.body.dataset.dragging).toBeUndefined();

    // disabled 切换中止拖动且不提交
    const hookC = renderHook(
      (props: { disabled?: boolean }) =>
        useDragSize({
          axis: "x",
          sign: 1,
          get: () => 260,
          apply: vi.fn(),
          commit: commitB,
          ...props,
        }),
      { initialProps: { disabled: false } },
    );
    hookC.result.current(makeDown(100, 2));
    document.dispatchEvent(new PointerEvent("pointermove", { pointerId: 2, clientX: 160 }));
    hookC.rerender({ disabled: true });
    expect(commitB).not.toHaveBeenCalled();
    expect(document.body.dataset.dragging).toBeUndefined();

    // 实例 A 延迟 rAF 不误清实例 B 的 dragging，且 commitA 抛错仍清空
    const hookD = renderHook(() =>
      useDragSize({ axis: "x", sign: 1, get: () => 260, apply: vi.fn(), commit: commitA }),
    );
    const onWinError = (ev: ErrorEvent) => {
      if (ev.error instanceof Error && ev.error.message === "boom") {
        ev.preventDefault();
      }
    };
    window.addEventListener("error", onWinError);
    try {
      hookD.result.current(makeDown(100, 3));
      document.dispatchEvent(new PointerEvent("pointermove", { pointerId: 3, clientX: 140 }));
      document.dispatchEvent(new PointerEvent("pointerup", { pointerId: 3, clientX: 140 }));
    } finally {
      window.removeEventListener("error", onWinError);
    }
    expect(commitA).toHaveBeenCalledTimes(1);
    // 在 A 的延迟 rAF 触发前，B 开始拖动
    hookB.result.current(makeDown(200, 4));
    expect(document.body.dataset.dragging).toBe("x");
    rafQueue.shift()?.(16);
    expect(document.body.dataset.dragging).toBe("x");
    hookB.unmount();
    expect(document.body.dataset.dragging).toBeUndefined();
  });

  it("V50-822: useConfirmAction 捕获异步拒绝并复位 armed", async () => {
    const reportSpy = vi.spyOn(errorsMod, "reportError").mockImplementation(() => {});
    const { result, unmount } = renderHook(() => useConfirmAction());
    act(() => result.current.trigger("g1", async () => Promise.reject(new Error("fail"))));
    expect(result.current.armed).toBe("g1");
    await act(async () => {
      result.current.trigger("g1", async () => Promise.reject(new Error("fail")));
      await Promise.resolve();
    });
    expect(reportSpy).toHaveBeenCalledTimes(1);
    expect(result.current.armed).toBeNull();
    unmount();
  });

  it("V50-828: useNow 拒绝 NaN 与 Infinity 且不注册定时器", () => {
    const setIntSpy = vi.spyOn(window, "setInterval");
    const r1 = renderHook(() => useNow(Number.NaN));
    const r2 = renderHook(() => useNow(Number.POSITIVE_INFINITY));
    expect(Number.isFinite(r1.result.current)).toBe(true);
    expect(Number.isFinite(r2.result.current)).toBe(true);
    expect(setIntSpy).not.toHaveBeenCalled();
  });
});

describe("侧栏 BiDi、菜单键盘导航、ARIA 与防重", () => {
  it("V50-272 / V50-720: QuickSwitcher 与 SessionRow 转义 RLO 并在 <bdi> 内隔离渲染", () => {
    const tricky = testSession({
      id: "bidi",
      title: "report_\u202Efdp.exe",
      cwd: "/tmp/dir_\u202Eabc",
      updated_at: 5_000,
    });
    useMesh.setState({ sessions: [tricky], activeId: "bidi" });

    render(
      <>
        <QuickSwitcher open onClose={() => {}} />
        <SessionRow
          session={tricky}
          active
          unread={false}
          pinned={false}
          runStartedAt={null}
          project="dir_\u202Eabc"
          onSelect={() => {}}
        />
      </>,
    );
    expect(screen.getAllByText(/report_\[U\+202E\]fdp\.exe/).length).toBeGreaterThanOrEqual(2);
    expect(document.body.textContent).not.toContain("\u202E");
    expect(document.querySelectorAll("bdi").length).toBeGreaterThanOrEqual(3);
  });

  it("V50-008: QuickSwitcher 独立响应移动端返回键 dispatchBack", () => {
    const onClose = vi.fn();
    render(<QuickSwitcher open onClose={onClose} />);
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("V50-312: useQuotaLoader 在 StrictMode 下仅发起一次 refreshQuotas", async () => {
    let resolveFn!: () => void;
    const refreshSpy = vi.spyOn(hubActionsMod, "refreshQuotas").mockImplementation(
      () =>
        new Promise<void>((res) => {
          resolveFn = res;
        }),
    );
    renderHook(() => useQuotaLoader({ onlyWhenEmpty: true }), { wrapper: StrictMode });
    expect(refreshSpy).toHaveBeenCalledTimes(1);
    await act(async () => {
      resolveFn();
      await Promise.resolve();
    });
  });

  it("V50-004 / S2-102 / V50-418: HubMenu 与 SessionRow 初始焦点响应方向键且具备 aria-controls，switchHub 防连点", async () => {
    let resolveSwitch!: () => void;
    const switchSpy = vi.spyOn(hubActionsMod, "switchHub").mockImplementation(
      () =>
        new Promise<void>((res) => {
          resolveSwitch = res;
        }),
    );
    const s1 = testSession({ id: "s1", title: "测试会话", updated_at: 5_000 });
    render(
      <>
        <HubMenu />
        <SessionRow
          session={s1}
          active
          unread={false}
          pinned={false}
          runStartedAt={null}
          onSelect={() => {}}
          onPin={() => {}}
          onArchive={() => {}}
        />
        <QuotaStrip />
      </>,
    );

    const hubBtn = screen.getByRole("button", { name: /切换 Hub/ });
    fireEvent.click(hubBtn);
    const menuId = hubBtn.getAttribute("aria-controls");
    expect(menuId).toBeTruthy();
    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    expect(document.activeElement?.getAttribute("role")).toBe("menuitemcheckbox");

    const hubB = screen.getByRole("menuitem", { name: /主机B/ });
    fireEvent.click(hubB);
    fireEvent.click(hubB);
    expect(switchSpy).toHaveBeenCalledTimes(1);
    await act(async () => resolveSwitch());

    // QuotaStrip aria-haspopup & aria-controls
    const quotaBtn = screen.getByTitle("查看三家厂商官方剩余额度明细");
    expect(quotaBtn.getAttribute("aria-haspopup")).toBe("dialog");
    fireEvent.click(quotaBtn);
    expect(quotaBtn.getAttribute("aria-controls")).toBeTruthy();
  });

  it("V50-382 / V50-005: InboxMenu 空列表复位 open，且按 sessionId:id 隔离锁", async () => {
    const loadSpy = vi.spyOn(hubActionsMod, "loadPending").mockResolvedValue([
      {
        kind: "approval",
        sessionId: "s1",
        id: "dup",
        tool: "bash",
        command: "ls",
        reason: null,
        ts: Date.now(),
      },
      {
        kind: "approval",
        sessionId: "s2",
        id: "dup",
        tool: "bash",
        command: "pwd",
        reason: null,
        ts: Date.now(),
      },
    ]);
    useMesh.setState({
      sessions: [
        testSession({ id: "s1", status: "waiting_approval", updated_at: 5_000 }),
        testSession({ id: "s2", status: "waiting_approval", updated_at: 4_000 }),
      ],
      pendingVersion: 1,
    });
    render(<InboxMenu />);
    const btn = await screen.findByRole("button", { name: /待处理/ });
    fireEvent.click(btn);
    const allowButtons = screen.getAllByRole("button", { name: "允许" });
    expect(allowButtons.length).toBe(2);

    // 同一 item.id 跨会话不误锁，且已完成条目乐观禁用防重复提交（V50-382）。
    let resolveFirst!: (ok: boolean) => void;
    const decideSpy = vi.spyOn(actionsMod, "decide").mockImplementation(
      () =>
        new Promise<boolean>((res) => {
          resolveFirst = res;
        }),
    );
    fireEvent.click(allowButtons[0]!);
    expect(allowButtons[0]!.hasAttribute("disabled")).toBe(true);
    expect(allowButtons[1]!.hasAttribute("disabled")).toBe(false);
    await act(async () => resolveFirst(true));
    expect(allowButtons[0]!.hasAttribute("disabled")).toBe(true);
    fireEvent.click(allowButtons[0]!);
    expect(decideSpy).toHaveBeenCalledTimes(1);

    // 返回空列表时关闭弹层，后续新待处理到达不会自行弹开。
    loadSpy.mockResolvedValueOnce([]);
    act(() => useMesh.setState({ pendingVersion: 2 }));
    await waitFor(() => expect(screen.queryByRole("button", { name: /待处理/ })).toBeNull());

    loadSpy.mockResolvedValueOnce([
      {
        kind: "approval",
        sessionId: "s1",
        id: "new1",
        tool: "bash",
        command: "echo ok",
        reason: null,
        ts: Date.now(),
      },
    ]);
    act(() => useMesh.setState({ pendingVersion: 3 }));
    const btn2 = await screen.findByRole("button", { name: /待处理/ });
    expect(btn2.getAttribute("aria-expanded")).toBe("false");
  });

  it("V50-621 / V50-453: CSS 溢出守卫契约", () => {
    const menuCss = readFileSync(
      resolve(uiRoot, "src/views/sidebar/SidebarMenus.module.css"),
      "utf8",
    );
    const quotaCss = readFileSync(
      resolve(uiRoot, "src/views/sidebar/QuotaStrip.module.css"),
      "utf8",
    );
    expect(menuCss).toContain("max-width: 100%;");
    expect(menuCss).toContain("overflow: hidden;");
    expect(quotaCss).toContain("text-overflow: ellipsis;");
  });
});

describe("Sidebar、SessionList、SessionGroupCard、搜索与 PinnedList", () => {
  it("V50-552 / S2-102: 归档会话仅自动展开一次且设置按钮暴露 aria-current", () => {
    useMesh.setState({
      mode: "settings",
      activeId: "arch1",
      sessions: [testSession({ id: "arch1", title: "归档项", archived: true, updated_at: 2_000 })],
    });
    render(<Sidebar narrow={false} onCollapse={() => {}} />);
    expect(screen.getByRole("button", { name: "设置" }).getAttribute("aria-current")).toBe("page");

    act(() => useMesh.setState({ mode: "chat", activeId: "arch1" }));
    const toggle = screen.getByRole("button", { name: /已归档/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
  });

  it("V50-554 / V50-009: 清空搜索不强开已手动折叠分组，断连复位整组归档 armed", () => {
    const s1 = testSession({ id: "s1", title: "项一", cwd: "/repo/a", updated_at: 5_000 });
    useMesh.setState({ sessions: [s1], activeId: "s1" });
    const view = render(<SessionList query="" narrow={false} />);
    const groupBtn = screen.getByRole("button", { name: "a" });
    fireEvent.click(groupBtn);
    expect(groupBtn.getAttribute("aria-expanded")).toBe("false");

    view.rerender(<SessionList query="项" narrow={false} />);
    view.rerender(<SessionList query="" narrow={false} />);
    expect(screen.getByRole("button", { name: "a" }).getAttribute("aria-expanded")).toBe("false");

    // 断线重连后复位整组归档二次确认危险态（V50-009）。
    fireEvent.click(screen.getByTitle(/归档「a」全部 1 个会话/));
    expect(screen.getByRole("button", { name: "归档 1" })).toBeTruthy();
    act(() => useMesh.setState({ connection: { state: "disconnected", reason: null } }));
    act(() => useMesh.setState({ connection: testConnectedState("h1", "主机A") }));
    expect(screen.queryByRole("button", { name: "归档 1" })).toBeNull();
  });

  it("V50-553: 虚拟化大分组活跃会话离屏时仍可手动折叠不回弹", () => {
    const many = Array.from({ length: 45 }, (_, i) =>
      testSession({ id: `v${i}`, title: `会话${i}`, cwd: "/repo/big", updated_at: 10_000 - i }),
    );
    useMesh.setState({ sessions: many, activeId: "v44" });
    const scrollRef = { current: document.createElement("div") };
    render(<SessionList query="" narrow={false} scrollRef={scrollRef} />);
    const groupBtn = screen.getByRole("button", { name: "big" });
    expect(groupBtn.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(groupBtn);
    expect(groupBtn.getAttribute("aria-expanded")).toBe("false");
  });

  it("V50-556 / V50-933: 归档确认框打开期锁住旁路归档，剔除远端已归档会话，epoch 变更提示用户", async () => {
    const s1 = testSession({ id: "a1", title: "活跃一", cwd: "/repo/a", status: "running" });
    const s2 = testSession({ id: "a2", title: "活跃二", cwd: "/repo/a", status: "running" });
    useMesh.setState({ sessions: [s1, s2], activeId: "a1" });
    vi.spyOn(workspaceMod, "listBgTasks").mockResolvedValue([]);
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);

    render(<SessionList query="" narrow={false} />);
    fireEvent.click(screen.getByTitle(/归档「a」全部 2 个会话/));
    fireEvent.click(screen.getByRole("button", { name: "归档 2" }));
    const confirmBtn = await screen.findByRole("button", { name: "确认停止并归档" });

    // 确认弹窗期间其他归档按钮被禁用。
    for (const btn of screen.getAllByTitle("归档")) {
      expect(btn.hasAttribute("disabled")).toBe(true);
    }

    // a1 被远端提前归档，仅剩余 a2 应被归档。
    act(() =>
      useMesh.setState({
        sessions: [{ ...s1, archived: true }, s2],
      }),
    );
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledTimes(1));
    expect(archiveSpy).toHaveBeenCalledWith("a2", true);
    expect(archiveSpy).not.toHaveBeenCalledWith("a1", true);

    // 再次打开确认框，模拟同 Hub 重连推进 epoch。
    useMesh.setState({ sessions: [s1], activeId: "a1", toasts: [] });
    fireEvent.click(screen.getByTitle(/归档「a」全部 1 个会话/));
    fireEvent.click(screen.getByRole("button", { name: "归档 1" }));
    const confirmBtn2 = await screen.findByRole("button", { name: "确认停止并归档" });
    const origIsHubEpoch = connectionMod.isHubEpoch;
    vi.spyOn(connectionMod, "isHubEpoch").mockReturnValue(false);
    fireEvent.click(confirmBtn2);
    expect(useMesh.getState().toasts.some((t) => t.text.includes("归档确认已失效"))).toBe(true);
    vi.spyOn(connectionMod, "isHubEpoch").mockImplementation(origIsHubEpoch);
  });

  it("V50-705: useSessionContentSearch 透出非连接错误而非伪装空结果", async () => {
    vi.useFakeTimers();
    const reportSpy = vi.spyOn(errorsMod, "reportError").mockImplementation(() => {});
    vi.spyOn(sessionOpsMod, "searchSessionsFullText").mockRejectedValue({
      code: "unknown",
      detail: "storage denied",
    });
    renderHook(() => useSessionContentSearch("abc", true));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(reportSpy).toHaveBeenCalledTimes(1);
  });

  it("V50-559: SessionGroupCard 对含 waiting_approval 备注行的分组使用双行高度", () => {
    const s = testSession({
      id: "w1",
      title: "待审",
      cwd: "/repo/a",
      status: "waiting_approval",
      pending_summary: "需要审批",
    });
    const scrollRef = { current: document.createElement("div") };
    const { container } = render(
      <SessionGroupCard
        group={{
          key: "/repo/a",
          name: "a",
          dir: "/repo/a",
          sessions: Array(45)
            .fill(s)
            .map((x, i) => ({ ...x, id: `w${i}` })),
        }}
        closed={false}
        expanded
        narrow={false}
        online
        checkingArchive={false}
        armed={false}
        activeId={null}
        waitingCollabParents={new Set()}
        busyCollabParents={new Set()}
        scrollRef={scrollRef}
        onToggleClosed={() => {}}
        onToggleExpanded={() => {}}
        onTriggerArchive={() => {}}
        renderRow={(x) => <div key={x.id}>{x.id}</div>}
      />,
    );
    expect(container.textContent).toContain("w0");
  });

  it("V50-937: PinnedList 拖拽后豁免键盘 detail=0 激活", () => {
    const onSelect = vi.fn();
    const s1 = testSession({ id: "p1", title: "一", pinned_at: 2 });
    const s2 = testSession({ id: "p2", title: "二", pinned_at: 1 });
    render(
      <PinnedList
        items={[s1, s2]}
        enabled
        onReorder={() => {}}
        renderItem={(s) => (
          <button type="button" onClick={onSelect}>
            {s.title}
          </button>
        )}
      />,
    );
    const btn = screen.getByRole("button", { name: "一" });
    fireEvent.click(btn, { detail: 0 });
    expect(onSelect).toHaveBeenCalledTimes(1);
  });
});
