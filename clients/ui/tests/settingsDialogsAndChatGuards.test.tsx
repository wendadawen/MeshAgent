// 设置页返回栈、MCP 断线编辑态、本机重启忙碌确认、草稿离页刷盘、收件箱失败恢复与侧栏虚表回归测试。

import { createRef } from "react";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import * as actions from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { useUpdater } from "../src/state/updater";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { bindChatScrollRuntime } from "../src/views/chat/chatScrollObserver";
import { createChatScrollState } from "../src/views/chat/chatWindow";
import { useComposerDraft } from "../src/views/composer/useComposerDraft";
import { HubServicePage } from "../src/views/settings/HubPages";
import { McpPage } from "../src/views/settings/McpPage";
import { SettingsView } from "../src/views/settings/SettingsView";
import { SessionGroupCard } from "../src/views/sidebar/SessionGroupCard";
import { InboxMenu } from "../src/views/sidebar/SidebarMenus";
import { DESKTOP_ROW_HEIGHT, DESKTOP_SUB_ROW_HEIGHT } from "../src/views/sidebar/SessionRow";
import { formatActiveWorkNote, useUpdateAction } from "../src/views/useUpdateAction";
import { testCaps, testConnectedState, testHub, testLink, testServerInfo } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession, testTimeline, testTurn } from "./fixtures/domain";

const connected = (hubId: string, name = `Hub ${hubId}`) =>
  testConnectedState(hubId, name, {
    server: testServerInfo(hubId, name, {
      version: "0.8.50",
      data_dir: "/tmp",
      log_path: "/tmp/hub.log",
    }),
    latencyMs: 5,
    link: testLink(`l-${hubId}`, `Link ${hubId}`),
  });

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  useUpdater.setState({
    supported: false,
    checking: false,
    installing: false,
    state: { status: "idle", current: "" },
  });
  resetMeshState({
    hubId: "h1",
    hubName: "Hub h1",
    hubs: [testHub("h1", "Hub h1"), testHub("h2", "Hub h2")],
    connection: { state: "disconnected", reason: null },
    providers: PROVIDERS,
    idleMinutes: 30,
  });
});

describe("设置页、MCP、本机重启与更新文案", () => {
  it("SettingsView 未保存二次确认弹窗接入 useModalBack，系统返回键可关闭弹窗解除死锁", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: connected("h1"),
      currentLink: testLink("l-h1", "Self"),
      settingsPage: "network",
    });
    render(<SettingsView narrow={false} collapsed={false} onExpand={vi.fn()} />);
    fireEvent.change(screen.getByPlaceholderText("wss://relay.example.com"), {
      target: { value: "wss://dirty.example" },
    });
    fireEvent.click(screen.getByRole("button", { name: "关于" }));
    expect(screen.getByRole("dialog", { name: "放弃未保存的更改？" })).toBeTruthy();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(screen.queryByRole("dialog", { name: "放弃未保存的更改？" })).toBeNull();
    expect(screen.getByRole("heading", { name: "网络" })).toBeTruthy();
  });

  it("McpPage 断线清空 externalMcps 时保持编辑态，重连拉取失败继续保持，成功拉取后再核对", async () => {
    const reloadGate = deferred<boolean>();
    vi.spyOn(hubActions, "loadExternalMcps")
      .mockResolvedValueOnce(true)
      .mockImplementationOnce(() => reloadGate.promise)
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(true);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
    });
    render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    // 重连瞬间清单尚为空，等待 loadExternalMcps 完成期间不得踢回新增模式。
    act(() => {
      useMesh.setState({ connection: connected("h1"), externalMcps: [] });
    });
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    await act(async () => {
      useMesh.setState({
        externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
      });
      reloadGate.resolve(true);
      await Promise.resolve();
    });
    expect(screen.getByText("编辑「srv」")).toBeTruthy();
    expect(screen.queryByText("添加外部 MCP")).toBeNull();

    // 再次断线重连但拉取返回 false 时，保持 awaitingReload 不误踢编辑态。
    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    await act(async () => {
      useMesh.setState({ connection: connected("h1"), externalMcps: [] });
      await Promise.resolve();
    });
    expect(screen.getByText("编辑「srv」")).toBeTruthy();
    expect(screen.queryByText("添加外部 MCP")).toBeNull();

    // 下次重连拉取成功（仍为空列表）后，正常退出编辑态并提示已移除。
    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    await act(async () => {
      useMesh.setState({ connection: connected("h1"), externalMcps: [] });
      await Promise.resolve();
    });
    await waitFor(() => expect(screen.getByText("添加外部 MCP")).toBeTruthy());
    expect(screen.getByRole("alert").textContent).toContain("已被移除");
  });

  it("HubServicePage 重启换新在存在后台任务时弹二次确认框，且返回键可取消", async () => {
    const upgradeSpy = vi.spyOn(hubActions, "upgradeLocalHub").mockResolvedValue();
    vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue();
    vi.spyOn(connection, "capabilities").mockReturnValue(
      testCaps({ platform: "macos", canStartLocalHub: true, canAutoUpdate: true }),
    );
    useUpdater.setState({ supported: true, state: { status: "idle", current: "0.9.0" } });
    useMesh.setState({
      hubId: "h1",
      hubName: "Local",
      hubs: [{ ...testHub("h1", "Local"), lanUrls: ["ws://127.0.0.1:4000/ws"] }],
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        activeSessions: 0,
        activeBgTasks: 2,
      },
      connection: connected("h1", "Local"),
      sessions: [],
    });
    render(<HubServicePage />);
    fireEvent.click(screen.getByRole("button", { name: "重启换新" }));
    expect(upgradeSpy).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "确认重启本机 Hub？" })).toBeTruthy();
    expect(screen.getByText(/2 个后台任务正在运行/)).toBeTruthy();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(screen.queryByRole("dialog", { name: "确认重启本机 Hub？" })).toBeNull();
    expect(upgradeSpy).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "重启换新" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重启" }));
    await waitFor(() => expect(upgradeSpy).toHaveBeenCalledTimes(1));
  });

  it("useUpdateAction 在仅后台任务运行且无法预约时绝不显示 0 个会话", () => {
    expect(formatActiveWorkNote(0, 2, "重启")).toBe(
      "当前有 2 个后台任务正在运行，重启将中断当前任务",
    );
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Remote")],
      sessions: [],
      localHub: {
        supported: false,
        running: true,
        pairingCode: null,
        activeSessions: 0,
        activeBgTasks: 3,
      },
    });
    useUpdater.setState({
      supported: true,
      state: { status: "ready", current: "0.9.0", version: "0.9.1", notes: null },
    });
    const { result } = renderHook(() => useUpdateAction());
    expect(result.current.confirmNote).toContain("3 个后台任务");
    expect(result.current.confirmNote).not.toContain("0 个会话");
  });
});

describe("草稿离页刷盘、收件箱失败恢复、审批静默重连、侧栏虚表与收起防跳", () => {
  it("useComposerDraft 在 NewChat 暂存离页卸载时刷盘最后 200ms 草稿，已提交销毁则跳过", () => {
    vi.useFakeTimers();
    const textarea = document.createElement("textarea");
    document.body.appendChild(textarea);
    const inputRef = { current: textarea };
    try {
      // 1) 模拟 selectSession 暂存 newChat 到 hubDrafts 后卸载：末段防抖草稿必须刷盘。
      useMesh.setState({
        hubId: "h1",
        hubs: [testHub("h1", "H1")],
        newChat: { key: "nc-1", dir: null, noDir: true },
        drafts: {},
        hubDrafts: {},
      });
      const first = renderHook(() =>
        useComposerDraft({
          sid: "nc-1",
          hubId: "h1",
          storeDraft: undefined,
          inputRef,
          isNewChat: true,
        }),
      );
      act(() => {
        first.result.current.commitLocalText("H");
        first.result.current.commitLocalText("Hello world");
      });
      useMesh.setState({
        newChat: null,
        hubDrafts: {
          h1: { drafts: {}, newChat: { key: "nc-1", dir: null, noDir: true } },
        },
      });
      first.unmount();
      expect(useMesh.getState().drafts["nc-1"]?.text).toBe("Hello world");

      // 2) 模拟 startChat commitCreatedNewChatDraft 删除草稿与暂存后卸载：不写回孤儿草稿。
      useMesh.setState({
        hubId: "h1",
        newChat: { key: "nc-2", dir: null, noDir: true },
        drafts: {},
        hubDrafts: {},
      });
      const second = renderHook(() =>
        useComposerDraft({
          sid: "nc-2",
          hubId: "h1",
          storeDraft: undefined,
          inputRef,
          isNewChat: true,
        }),
      );
      act(() => {
        second.result.current.commitLocalText("A");
        second.result.current.commitLocalText("After send");
      });
      useMesh.setState({ newChat: null, drafts: {}, hubDrafts: {} });
      second.unmount();
      expect(useMesh.getState().drafts["nc-2"]).toBeUndefined();
    } finally {
      textarea.remove();
    }
  });

  it("InboxPopover 在 decide/answer 返回 false 时恢复按钮可点态，绝不永久禁用", async () => {
    const s1 = testSession({ id: "s-wait", title: "审批会话", status: "waiting_approval" });
    vi.spyOn(hubActions, "loadPending").mockResolvedValue([
      {
        kind: "approval",
        id: "ap-1",
        sessionId: s1.id,
        tool: "bash",
        command: "rm -rf /tmp/x",
        reason: null,
        ts: Date.now(),
      },
    ]);
    const decideSpy = vi
      .spyOn(actions, "decide")
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(true);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      sessions: [s1],
      pendingVersion: 1,
    });
    render(<InboxMenu />);
    const entry = await screen.findByRole("button", { name: /待处理/ });
    fireEvent.click(entry);
    const allowBtn = (await screen.findByRole("button", { name: "允许" })) as HTMLButtonElement;
    fireEvent.click(allowBtn);
    await waitFor(() => expect(decideSpy).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(allowBtn.disabled).toBe(false));

    fireEvent.click(allowBtn);
    await waitFor(() => expect(decideSpy).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(allowBtn.disabled).toBe(true));
  });

  it("DecisionDock 在 <3s 静默重连期间保留子会话拒绝理由且提交按钮仍可点", async () => {
    const parent = testSession({ id: "p1", title: "主会话" });
    const child = testSession({
      id: "c1",
      parent_id: "p1",
      title: "子会话",
      status: "waiting_approval",
    });
    vi.spyOn(hubActions, "loadPending").mockResolvedValue([
      {
        kind: "approval",
        id: "ap-child",
        sessionId: child.id,
        tool: "bash",
        command: "echo hi",
        reason: null,
        ts: 1000,
      },
    ]);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      reconnectGrace: null,
      sessions: [parent, child],
      timelines: {
        p1: testTimeline([testTurn({ key: "t0", turnId: "t0", parts: [] })]),
      },
    });
    render(<DecisionDock session={parent} />);
    await screen.findByText(/子会话 · 子会话/);
    fireEvent.click(screen.getByRole("button", { name: "拒绝并说明" }));
    const reasonInput = screen.getByLabelText("拒绝原因") as HTMLInputElement;
    fireEvent.change(reasonInput, { target: { value: "请先备份" } });

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
      });
    });
    expect((screen.getByLabelText("拒绝原因") as HTMLInputElement).value).toBe("请先备份");
    expect((screen.getByRole("button", { name: "拒绝并发送" }) as HTMLButtonElement).disabled).toBe(
      false,
    );
  });

  it("SessionGroupCard 单条会话进入待处理时虚表按逐行偏移计算，不将全部行跳为 52px", () => {
    const sessions = Array.from({ length: 50 }, (_, i) =>
      testSession({
        id: `g-${i}`,
        title: `会话 ${i}`,
        cwd: "/repo",
        status: i === 2 ? "waiting_approval" : "idle",
        pending_summary: i === 2 ? "等待审批" : undefined,
      }),
    );
    const scrollRef = createRef<HTMLDivElement>();
    const { container } = render(
      <div ref={scrollRef}>
        <SessionGroupCard
          group={{ key: "/repo", name: "repo", dir: "/repo", sessions }}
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
          onToggleClosed={vi.fn()}
          onToggleExpanded={vi.fn()}
          onTriggerArchive={vi.fn()}
          renderRow={(s) => (
            <div key={s.id} data-row={s.id}>
              {s.title}
            </div>
          )}
        />
      </div>,
    );
    const spacers = container.querySelectorAll('div[aria-hidden="true"]');
    const bottomSpacer = spacers[spacers.length - 1] as HTMLElement;
    // 默认窗口挂载 0..39 共 40 行，剩余 10 行（40..49）均为空闲单行 36px，不会因第 2 行待处理被误抬为 52px。
    expect(parseInt(bottomSpacer.style.height, 10)).toBe(10 * DESKTOP_ROW_HEIGHT);
    expect(DESKTOP_SUB_ROW_HEIGHT).toBeGreaterThan(DESKTOP_ROW_HEIGHT);

    // 当待处理行位于未挂载的尾部（i = 48）时，底部垫片仅该行增加 (52 - 36)px。
    const tailWaiting = sessions.map((s, i) => ({
      ...s,
      status: i === 48 ? ("waiting_approval" as const) : ("idle" as const),
      pending_summary: i === 48 ? "等待审批" : undefined,
    }));
    const tailView = render(
      <div ref={scrollRef}>
        <SessionGroupCard
          group={{ key: "/repo", name: "repo", dir: "/repo", sessions: tailWaiting }}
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
          onToggleClosed={vi.fn()}
          onToggleExpanded={vi.fn()}
          onTriggerArchive={vi.fn()}
          renderRow={(s) => (
            <div key={s.id} data-row={s.id}>
              {s.title}
            </div>
          )}
        />
      </div>,
    );
    const tailSpacers = tailView.container.querySelectorAll('div[aria-hidden="true"]');
    const tailBottom = tailSpacers[tailSpacers.length - 1] as HTMLElement;
    expect(parseInt(tailBottom.style.height, 10)).toBe(
      9 * DESKTOP_ROW_HEIGHT + DESKTOP_SUB_ROW_HEIGHT,
    );
  });

  it("chatScrollObserver 在 followBottom 返回 false 时不覆写 lastScrollH，保留折叠前高度", () => {
    const roHolder: { cb?: ResizeObserverCallback } = {};
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(cb: ResizeObserverCallback) {
          roHolder.cb = cb;
        }
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    );
    const box = document.createElement("div");
    let sh = 2000;
    Object.defineProperty(box, "clientHeight", { get: () => 600 });
    Object.defineProperty(box, "scrollHeight", { get: () => sh });
    const state = createChatScrollState(1, 10, 10);
    state.lastClientH = 600;
    state.lastScrollH = 2000;
    state.lastScrollTop = 1400;
    const scrollRef = { current: box };
    const flowRef = { current: document.createElement("div") };
    const dockRef = { current: document.createElement("div") };
    const cleanupRuntime = bindChatScrollRuntime({
      state,
      optsRef: {
        current: {
          entries: [],
          firstSeq: 1,
          lastSeq: 10,
          loaded: true,
          hasMore: false,
          loadingMore: false,
          onLoadEarlier: vi.fn(),
        },
      },
      scrollRef,
      flowRef,
      dockRef,
      entryObserverRef: { current: null },
      bottomEpsilon: 24,
      getPillThresholds: () => ({ showAt: 220, hideAt: 120 }),
      setPill: vi.fn(),
      setWin: vi.fn(),
      syncMetrics: vi.fn(),
      setProgrammaticScroll: vi.fn(),
      alignViewport: vi.fn(() => null),
      followBottom: () => false,
      settleJump: vi.fn(),
      syncWindowTop: vi.fn(),
      maybeAutoFill: () => false,
      onPullTopLoadEarlier: vi.fn(),
      cancelRafs: vi.fn(),
    });
    sh = 1300;
    expect(roHolder.cb).toBeDefined();
    roHolder.cb?.([], {} as ResizeObserver);
    expect(state.lastScrollH).toBe(2000);
    expect(state.lastClientH).toBe(600);
    cleanupRuntime();
  });
});
