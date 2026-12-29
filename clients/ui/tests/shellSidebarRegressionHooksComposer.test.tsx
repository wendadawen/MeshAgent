// 共用 hooks 生命周期、Select 返回栈与输入舱（Composer / Mention / QueueTray / ModelMenu）回归测试。

import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { Select } from "../src/components/Select";
import { dispatchBack, registerBackHandler } from "../src/state/back";
import * as connectionMod from "../src/state/connection";
import * as errorsMod from "../src/state/errors";
import * as hubActionsMod from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { TopBar } from "../src/views/chat/TopBar";
import { Composer } from "../src/views/composer/Composer";
import { ComposerActions, sameComposerSession } from "../src/views/composer/ComposerActions";
import { readImage } from "../src/views/composer/ComposerParts";
import { readImageDimensions } from "../src/views/composer/imageCompress";
import {
  FileMentionPopover,
  applyAtMention,
  detectAtMention,
} from "../src/views/composer/FileMentionPopover";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { QueueTray } from "../src/views/composer/QueueTray";
import { useConfirmAction, useDragSize, useHubActionLock, useNow } from "../src/views/hooks";
import { useQuotaLoader } from "../src/views/sidebar/useQuotaLoader";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import { flushMicrotasks, resetMeshState, testSession } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  vi.spyOn(connectionMod, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  vi.spyOn(connectionMod, "invoke").mockResolvedValue({ type: "ok" });
  usePrefs.setState({ sendKey: "enter" });
  resetMeshState({
    hubId: "h1",
    connection: testConnectedState("h1", "主机A"),
    providers: PROVIDERS,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  delete document.body.dataset.dragging;
});

describe("共用 hooks 生命周期与 Select 返回键栈", () => {
  it("useHubActionLock 与 useQuotaLoader 在 StrictMode 双挂载下不死锁且仅发起一次请求", async () => {
    const lock = renderHook(() => useHubActionLock<"save">(), { wrapper: StrictMode });
    await act(async () => {
      await lock.result.current.run("save", async () => "ok");
    });
    expect(lock.result.current.busy).toBe(false);
    expect(lock.result.current.busyKey).toBeNull();

    let resolveQuota!: () => void;
    const refreshSpy = vi.spyOn(hubActionsMod, "refreshQuotas").mockImplementation(
      () =>
        new Promise<void>((res) => {
          resolveQuota = res;
        }),
    );
    renderHook(() => useQuotaLoader({ onlyWhenEmpty: true }), { wrapper: StrictMode });
    expect(refreshSpy).toHaveBeenCalledTimes(1);
    await act(async () => {
      resolveQuota();
      await Promise.resolve();
    });
  });

  it("useDragSize 卸载/禁用不提交，持有者令牌防串清且抛错不泄漏", () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    const commitA = vi.fn(() => {
      throw new Error("boom");
    });
    const commitB = vi.fn();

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

    const hookA = renderHook(() =>
      useDragSize({ axis: "x", sign: 1, get: () => 260, apply: vi.fn(), commit: commitA }),
    );
    hookA.result.current(makeDown(100, 1));
    document.dispatchEvent(new MouseEvent("pointermove", { clientX: 150 }));
    hookA.unmount();
    expect(commitA).not.toHaveBeenCalled();
    expect(document.body.dataset.dragging).toBeUndefined();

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

    const hookB = renderHook(() =>
      useDragSize({ axis: "x", sign: 1, get: () => 400, apply: vi.fn(), commit: commitB }),
    );
    const hookD = renderHook(() =>
      useDragSize({ axis: "x", sign: 1, get: () => 260, apply: vi.fn(), commit: commitA }),
    );
    const onWinError = (ev: ErrorEvent) => {
      if (ev.error instanceof Error && ev.error.message === "boom") ev.preventDefault();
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

    hookB.result.current(makeDown(200, 4));
    expect(document.body.dataset.dragging).toBe("x");
    rafQueue.shift()?.(16);
    expect(document.body.dataset.dragging).toBe("x");
    hookB.unmount();
    expect(document.body.dataset.dragging).toBeUndefined();
  });

  it("useConfirmAction 捕获异步拒绝并复位 armed；useNow 拒绝 NaN/Infinity 不注册定时器", async () => {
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

    const setIntSpy = vi.spyOn(window, "setInterval");
    const r1 = renderHook(() => useNow(Number.NaN));
    const r2 = renderHook(() => useNow(Number.POSITIVE_INFINITY));
    expect(Number.isFinite(r1.result.current)).toBe(true);
    expect(Number.isFinite(r2.result.current)).toBe(true);
    expect(setIntSpy).not.toHaveBeenCalled();
  });

  it("Select 打开弹层时，Android 返回键优先关闭 Select 且不穿透底层页面", () => {
    const parentBack = vi.fn(() => true);
    const unreg = registerBackHandler(parentBack);
    try {
      render(
        <Select
          title="更新源"
          value="auto"
          groups={[
            {
              options: [
                { value: "auto", label: "自动" },
                { value: "direct", label: "直连 GitHub" },
              ],
            },
          ]}
        />,
      );
      fireEvent.click(screen.getByRole("combobox", { name: "更新源" }));
      expect(screen.getByRole("listbox", { name: "更新源" })).toBeTruthy();
      expect(document.querySelector("[data-ss-pop]")).not.toBeNull();

      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(screen.queryByRole("listbox")).toBeNull();
      expect(parentBack).not.toHaveBeenCalled();

      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(parentBack).toHaveBeenCalledTimes(1);
    } finally {
      unreg();
    }
  });

  it("TopBar 孤儿子会话窄屏退回列表、宽屏隐藏失效按钮，父会话存活时两端均跳回父会话", () => {
    const orphan = testSession({
      id: "child-orphan",
      parent_id: "missing-parent",
      title: "孤儿子会话",
    });
    useMesh.setState({ sessions: [orphan], activeId: orphan.id, narrowView: "chat" });

    const narrowOrphan = render(
      <TopBar session={orphan} narrow collapsed={false} onExpand={() => undefined} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "返回" }));
    expect(useMesh.getState().narrowView).toBe("list");
    expect(useMesh.getState().activeId).toBe(orphan.id);
    narrowOrphan.unmount();

    const wideOrphan = render(
      <TopBar session={orphan} narrow={false} collapsed={false} onExpand={() => undefined} />,
    );
    expect(screen.queryByRole("button", { name: "返回主会话" })).toBeNull();
    wideOrphan.unmount();

    const parent = testSession({ id: "parent-live", title: "存活主会话" });
    const child = testSession({ id: "child-live", parent_id: parent.id, title: "子会话" });
    useMesh.setState({ sessions: [parent, child], activeId: child.id, narrowView: "chat" });

    const narrowLive = render(
      <TopBar session={child} narrow collapsed={false} onExpand={() => undefined} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
    expect(useMesh.getState().activeId).toBe(parent.id);
    narrowLive.unmount();

    useMesh.setState({ activeId: child.id });
    render(<TopBar session={child} narrow={false} collapsed={false} onExpand={() => undefined} />);
    fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
    expect(useMesh.getState().activeId).toBe(parent.id);
  });
});

describe("输入舱 Composer、FileMentionPopover、QueueTray 与 ModelMenu 回归", () => {
  it("StrictMode 双次挂载取消首帧 rAF 后，输入舱多行自增高持续更新 --ta-h 不死锁", () => {
    let nextRafId = 1;
    const rafMap = new Map<number, FrameRequestCallback>();
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      const id = nextRafId++;
      rafMap.set(id, cb);
      return id;
    });
    vi.stubGlobal("cancelAnimationFrame", (id: number) => {
      rafMap.delete(id);
    });
    const flushRaf = () => {
      act(() => {
        const entries = [...rafMap.entries()];
        rafMap.clear();
        for (const [, cb] of entries) cb(16);
      });
    };

    const s1 = testSession({ id: "s-strict", title: "StrictMode 测试" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      drafts: { [s1.id]: { text: "初始第一行\n初始第二行", images: [] } },
    });
    render(
      <StrictMode>
        <Composer session={s1} />
      </StrictMode>,
    );

    const textarea = screen.getByRole<HTMLTextAreaElement>("textbox");
    let mockScrollH = 74;
    Object.defineProperty(textarea, "clientHeight", { configurable: true, get: () => 37 });
    Object.defineProperty(textarea, "scrollHeight", { configurable: true, get: () => mockScrollH });

    flushRaf();
    expect(textarea.style.getPropertyValue("--ta-h")).toBe("74px");

    mockScrollH = 112;
    fireEvent.change(textarea, { target: { value: "初始第一行\n初始第二行\n第三行\n第四行" } });
    flushRaf();
    expect(textarea.style.getPropertyValue("--ta-h")).toBe("112px");
  });

  it("FileMentionPopover 按 TopBar 与搜索栏底边动态钳位 --mention-max-h，detectAtMention/applyAtMention 支持中文与中段替换", () => {
    expect(detectAtMention("请看@src", 6)).toEqual({ start: 2, end: 6, query: "src" });
    expect(detectAtMention("（@App", 5)).toEqual({ start: 1, end: 5, query: "App" });
    expect(detectAtMention("user@example.com", 16)).toBeNull();
    expect(
      applyAtMention("see @src/old.ts next", { start: 4, end: 8, query: "src" }, "src/new.ts"),
    ).toEqual({ nextText: "see @src/new.ts  next", nextCursor: 16 });

    let roCb: ResizeObserverCallback | null = null;
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(cb: ResizeObserverCallback) {
          roCb = cb;
        }
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );

    let boxTop = 200;
    const view = render(
      <section>
        <header data-testid="topbar" />
        <div role="search" data-testid="searchbar" />
        <div data-testid="box">
          <FileMentionPopover
            query="src"
            matches={[{ path: "src/app.ts", line: null, preview: null }]}
            loading={false}
            activeIndex={0}
            onHoverIndex={() => undefined}
            onSelect={() => undefined}
          />
        </div>
      </section>,
    );

    const topbar = view.getByTestId("topbar");
    const searchbar = view.getByTestId("searchbar");
    const box = view.getByTestId("box");
    const popover = view.getByRole("listbox", { name: "提及工作区文件" });

    vi.spyOn(topbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 375, 52));
    vi.spyOn(searchbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 0, 0));
    vi.spyOn(box, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, boxTop, 375, 160),
    );

    act(() => window.dispatchEvent(new Event("resize")));
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("136px");

    vi.spyOn(searchbar, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 52, 375, 36));
    act(() => window.dispatchEvent(new Event("resize")));
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("100px");

    boxTop = 172;
    act(() => roCb?.([], {} as ResizeObserver));
    expect(popover.style.getPropertyValue("--mention-max-h")).toBe("72px");
  });

  it("sameComposerSession 比较 agent_models、readImage 拦截 0 字节空图、QueueTray 离线禁用保存与 ModelMenu 方向键切换", async () => {
    const a = testSession({
      id: "s1",
      agent_models: {
        claude: { model: "claude-opus-4-6", effort: "high", fast: false, thinking: true },
      },
    });
    const b = testSession({
      id: "s1",
      agent_models: {
        claude: { model: "claude-sonnet-4-6", effort: "high", fast: false, thinking: true },
      },
    });
    expect(sameComposerSession(a, b)).toBe(false);
    expect(sameComposerSession(a, { ...a, agent_models: { ...a.agent_models } })).toBe(true);

    const empty = new File([], "empty.png", { type: "image/png" });
    await expect(readImage(empty, "image/png")).resolves.toBeNull();

    // QueueTray 保存状态按条目隔离且离线禁用保存键
    let resolveQ1!: (ok: boolean) => void;
    const onEdit = vi.fn(
      (id: string) =>
        new Promise<boolean>((resolve) => {
          if (id === "q1") resolveQ1 = resolve;
          else resolve(true);
        }),
    );
    const queue = [
      { id: "q1", text: "第一条", images: [], queued_at: 1 },
      { id: "q2", text: "第二条", images: [], queued_at: 2 },
    ];
    const tray = render(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    fireEvent.click(screen.getAllByRole("button", { name: "编辑排队消息" })[0]!);
    fireEvent.change(screen.getByRole("textbox", { name: "编辑排队消息" }), {
      target: { value: "改后第一条" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onEdit).toHaveBeenCalledWith("q1", "改后第一条");

    tray.rerender(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive={false}
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => {
      resolveQ1(false);
      await flushMicrotasks();
    });
    tray.rerender(
      <QueueTray
        sessionId="s1"
        queue={queue}
        held={false}
        interactive
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />,
    );
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
    tray.unmount();

    // ModelMenu tablist 支持方向键切换，目标厂商不可用后禁用确认按钮
    const session = testSession({ id: "s-model", provider: "codex", model: "gpt-5" });
    render(<ModelMenu session={session} busy={false} />);
    const tabs = screen.getAllByRole("tab");
    expect(tabs.length).toBeGreaterThan(1);
    expect(tabs[0]?.getAttribute("aria-controls")).toBeTruthy();
    fireEvent.keyDown(tabs[0]!.parentElement!, { key: "ArrowRight" });
    expect((screen.getByRole("button", { name: "确认切换" }) as HTMLButtonElement).disabled).toBe(
      false,
    );

    act(() => {
      useMesh.setState({
        providers: PROVIDERS.map((p) => (p.kind !== "codex" ? { ...p, available: false } : p)),
      });
    });
    expect((screen.getByRole("button", { name: "厂商不可用" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
  });

  it("readImageDimensions 拒绝 segLen < 7 畸形 SOF 并支持超过 64 个正常 APP 段", async () => {
    const malformedSof = new Uint8Array([
      0xff, 0xd8, 0xff, 0xc0, 0x00, 0x04, 0x08, 0x01, 0x2c, 0x02, 0x58,
    ]);
    expect(await readImageDimensions(new Blob([malformedSof]))).toBeNull();

    const makeApp = () => new Uint8Array([0xff, 0xe1, 0x00, 0x04, 0x00, 0x00]);
    const apps = Array.from({ length: 70 }, makeApp);
    const validSof = new Uint8Array([
      0xff, 0xc0, 0x00, 0x0b, 0x08, 0x01, 0xe0, 0x02, 0x80, 0x01, 0x00,
    ]);
    expect(
      await readImageDimensions(new Blob([new Uint8Array([0xff, 0xd8]), ...apps, validSof])),
    ).toEqual({
      width: 640,
      height: 480,
    });
  });

  it("QueueTray 远端删除保存中条目即刻解锁；S1→S2→S1 重保同 id 时旧 RPC 不误清保存锁", async () => {
    const q1 = { id: "q1", text: "第一条", images: [], queued_at: 1 };
    const q2 = { id: "q2", text: "第二条", images: [], queued_at: 2 };
    let resolveOld!: (ok: boolean) => void;
    let resolveNew!: (ok: boolean) => void;
    const onEdit = vi
      .fn<(id: string, text: string) => Promise<boolean>>()
      .mockImplementationOnce(() => new Promise((r) => (resolveOld = r)))
      .mockImplementationOnce(() => new Promise((r) => (resolveNew = r)));
    const renderTray = (sid: string, list: (typeof q1)[]) => (
      <QueueTray
        sessionId={sid}
        queue={list}
        held={false}
        interactive
        archived={false}
        onEdit={onEdit}
        onDelete={vi.fn()}
        onResume={async () => true}
      />
    );

    const view = render(renderTray("s1", [q1, q2]));
    fireEvent.click(screen.getAllByRole("button", { name: "编辑排队消息" })[0]!);
    fireEvent.change(screen.getByRole("textbox", { name: "编辑排队消息" }), {
      target: { value: "旧保存" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onEdit).toHaveBeenCalledTimes(1);

    // 切会话 S1 -> S2 -> S1 并再次保存 q1：旧 RPC 先返回不得误清新保存锁。
    view.rerender(renderTray("s2", [q1, q2]));
    view.rerender(renderTray("s1", [q1, q2]));
    fireEvent.click(screen.getAllByRole("button", { name: "编辑排队消息" })[0]!);
    fireEvent.change(screen.getByRole("textbox", { name: "编辑排队消息" }), {
      target: { value: "新保存" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onEdit).toHaveBeenCalledTimes(2);

    await act(async () => {
      resolveOld(false);
      await flushMicrotasks();
    });
    expect((screen.getByRole("button", { name: "保存" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onEdit).toHaveBeenCalledTimes(2);

    // 正在保存的 q1 被远端出队删除后，保存锁立即释放，可直接编辑并保存 q2。
    view.rerender(renderTray("s1", [q2]));
    fireEvent.click(screen.getByRole("button", { name: "编辑排队消息" }));
    fireEvent.change(screen.getByRole("textbox", { name: "编辑排队消息" }), {
      target: { value: "改第二条" },
    });
    onEdit.mockResolvedValueOnce(true);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保存" }));
      await flushMicrotasks();
    });
    expect(onEdit).toHaveBeenCalledTimes(3);
    expect(onEdit).toHaveBeenLastCalledWith("q2", "改第二条");
    await act(async () => {
      resolveNew(false);
      await flushMicrotasks();
    });
  });

  it("ComposerActions 非 macOS 显示 Ctrl+Shift+Enter，macOS 显示 ⇧⌘Enter", () => {
    const baseCaps = connectionMod.capabilities();
    const capSpy = vi.spyOn(connectionMod, "capabilities");
    const base = {
      busy: true,
      archived: false,
      interactive: true,
      hasInput: true,
      canSend: true,
      sending: false,
      stopCooling: false,
      sendCooling: false,
      canSteer: true,
      sendKey: "mod" as const,
      hasKeyboard: true,
      onStop: vi.fn(),
      onSend: vi.fn(),
    };
    capSpy.mockReturnValue({ ...baseCaps, platform: "windows" });
    const view = render(<ComposerActions {...base} />);
    expect(screen.getByText("Ctrl+Enter 插话 · Ctrl+Shift+Enter 排队")).toBeTruthy();
    view.unmount();

    capSpy.mockReturnValue({ ...baseCaps, platform: "macos" });
    render(<ComposerActions {...base} />);
    expect(screen.getByText("⌘Enter 插话 · ⇧⌘Enter 排队")).toBeTruthy();
  });
});
