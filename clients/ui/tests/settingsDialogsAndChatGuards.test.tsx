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
import { useComposerDraft } from "../src/views/composer/useComposerDraft";
import { HubServicePage } from "../src/views/settings/HubPages";
import { SessionGroupCard } from "../src/views/sidebar/SessionGroupCard";
import { InboxMenu } from "../src/views/sidebar/SidebarMenus";
import { DESKTOP_ROW_HEIGHT } from "../src/views/sidebar/SessionRow";
import { testCaps, testConnectedState, testHub, testLink, testServerInfo } from "./fixtures/bridge";
import { resetMeshState, testSession, testTimeline, testTurn } from "./fixtures/domain";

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
  it("HubServicePage 更新 Hub在存在后台任务时弹二次确认框，且返回键可取消", async () => {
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
        nodeId: "h1",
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
    fireEvent.click(screen.getByRole("button", { name: "更新" }));
    expect(upgradeSpy).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "更新会中断 2 个任务" })).toBeTruthy();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(screen.queryByRole("dialog", { name: "更新会中断 2 个任务" })).toBeNull();
    expect(upgradeSpy).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "更新" }));
    fireEvent.click(screen.getByRole("button", { name: "现在更新" }));
    await waitFor(() => expect(upgradeSpy).toHaveBeenCalledTimes(1));
  });
});

describe("草稿离页刷盘、收件箱失败恢复、审批静默重连、侧栏虚表与收起防跳", () => {
  it("离开新建页时写回最后 200ms 的输入；草稿已随会话建成而移走时不再写回", () => {
    vi.useFakeTimers();
    const textarea = document.createElement("textarea");
    document.body.appendChild(textarea);
    const type = () => {
      const view = renderHook(() =>
        useComposerDraft({
          sid: "new-chat",
          hubId: "h1",
          storeDraft: useMesh((s) => s.drafts["new-chat"]),
          inputRef: { current: textarea },
        }),
      );
      act(() => {
        view.result.current.commitLocalText("H");
        view.result.current.commitLocalText("Hello world");
      });
      return view;
    };
    try {
      useMesh.setState({ hubId: "h1", hubs: [testHub("h1", "H1")], drafts: {}, hubDrafts: {} });
      type().unmount();
      expect(useMesh.getState().drafts["new-chat"]?.text).toBe("Hello world");

      const sent = type();
      act(() => useMesh.setState({ drafts: {} }));
      sent.unmount();
      expect(useMesh.getState().drafts["new-chat"]).toBeUndefined();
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

  it("SessionGroupCard 长分组里有会话等审批时，未挂载部分的占位高度不变", () => {
    const sessions = Array.from({ length: 50 }, (_, i) =>
      testSession({
        id: `g-${i}`,
        title: `会话 ${i}`,
        cwd: "/repo",
        status: i === 48 ? "waiting_approval" : "idle",
        pending_summary: i === 48 ? "等待审批" : undefined,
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
          activeId={null}
          waitingCollabParents={new Set()}
          busyCollabParents={new Set()}
          scrollRef={scrollRef}
          onToggleClosed={vi.fn()}
          onToggleExpanded={vi.fn()}
          onArchive={vi.fn()}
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
    expect(parseInt(bottomSpacer.style.height, 10)).toBe(10 * DESKTOP_ROW_HEIGHT);
  });
});
