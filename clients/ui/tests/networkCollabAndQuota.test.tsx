// 更新协议真源、离线 ?token= 警示、协作离线强刷意图与额度补拉/告警/置顶回归单测。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CollabChild, ProviderQuota } from "../src/protocol";
import { collabTurnKey } from "../src/state/collabModel";
import * as collaboration from "../src/state/collaboration";
import * as hubActions from "../src/state/hubActions";
import { EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { useMesh } from "../src/state/store";
import { initUpdater, useUpdater } from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { ChildRow } from "../src/views/chat/CollabRows";
import { NetworkPage } from "../src/views/settings/HubPages";
import { isBurnPaceFast, QuotaBuckets, QuotaPopover } from "../src/views/sidebar/QuotaPopover";
import bucketStyles from "../src/views/sidebar/QuotaPopover.module.css";
import { summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { createTestBridge, testConnectedState, testHub, testServerInfo } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

const connected = testConnectedState("h1", "Hub", {
  server: testServerInfo("h1", "Hub", { version: "1", data_dir: "/tmp", log_path: "" }),
  latencyMs: 1,
});

const disconnected = { state: "disconnected" as const, reason: null };

const sampleQuota: ProviderQuota = {
  provider: "codex",
  logged_in: true,
  plan_label: "Plus",
  buckets: [{ label: "5 小时", remaining_percent: 40, resets_at: null }],
};

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1")],
    localHub: EMPTY_LOCAL_HUB,
    connection: disconnected,
    sessions: [],
    collabs: {},
    collabDirty: {},
    collabTurnEvents: {},
    relayUrl: null,
  });
  useUpdater.setState({
    supported: false,
    checking: false,
    installing: false,
    actionPhase: null,
    dismissedVersion: null,
    state: { status: "idle", current: "" },
  });
});

describe("useUpdateAction 单一真源、NetworkPage 离线警示与 CollabRows 离线强刷", () => {
  it("仅依据 state/updater 传入的 error.protocolVersion 判断协议不匹配，不跨版本残留局部缓存", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true, canStartLocalHub: true },
      getUpdateState: async () => ({ status: "idle", current: "0.10.4" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: false }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        version: "0.10.4",
        protocolVersion: 5,
        embedded: true,
        activeSessions: 1,
        activeBgTasks: 0,
      },
      sessions: [testSession({ id: "s1", status: "running" })],
    });
    useUpdater.setState({
      supported: true,
      actionPhase: "download",
      state: {
        status: "available",
        current: "0.10.4",
        version: "2.0.0",
        notes: null,
        protocolVersion: 9,
      },
    });
    const view = render(<UpdateBanner />);
    // 若 updater 落入无 protocolVersion 的 error 态，组件不应凭借局部缓存误判为协议不匹配，而应走保活热更新直接重试。
    act(() => {
      useUpdater.setState({
        actionPhase: "download",
        state: {
          status: "error",
          current: "0.10.4",
          message: "下载失败",
        },
      });
    });
    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(screen.queryByRole("button", { name: "空闲后自动更新" })).toBeNull();
    await waitFor(() => expect(installUpdate).toHaveBeenCalledTimes(1));
    view.unmount();
  });

  it("NetworkPage 离线保存带 ?token= 的地址后重连仍保留提示，直至在线保存成功才清除", async () => {
    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example/ws" }],
      });
      return false;
    });
    const updateSpy = vi.spyOn(hubActions, "updateHubSettings").mockResolvedValue(true);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: disconnected,
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example/ws"));
    expect(screen.getByRole("note").textContent).toContain("未同步至 Hub");

    // 恢复在线后警示必须保留，提醒用户重新保存口令至 Hub。
    act(() => {
      useMesh.setState({
        connection: testConnectedState("h1", "Hub 1"),
        relayUrl: "wss://relay.example/ws",
      });
    });
    expect(screen.getByRole("note").textContent).toContain("未同步至 Hub");

    // 在线重新保存成功后才清除警示。
    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() =>
      expect(updateSpy).toHaveBeenCalledWith({ relayUrl: "wss://relay.example/ws?token=secret" }),
    );
    await waitFor(() => expect(screen.queryByRole("note")).toBeNull());
  });

  it("CollabRows 离线期间展开已 loaded 的运行中轮次，重连后补发一次 { force: true } 且后续重渲染不重复触发", async () => {
    const loadTurnSpy = vi
      .spyOn(collaboration, "loadCollabTurnEvents")
      .mockResolvedValue(undefined);
    const parent = testSession({ id: "p1", title: "主会话" });
    const runningChild: CollabChild = {
      child_id: "c-run",
      title: "运行中任务",
      provider: "codex",
      model: "gpt-5",
      status: "running",
      archived: false,
      active_bg_tasks: 0,
      turns: [
        {
          turn_id: "t-1",
          parent_id: "p1",
          child_id: "c-run",
          round: 1,
          status: "running",
          start_seq: 1,
          end_seq: null,
          summary: "运行中",
          error: null,
          handled_at: null,
          created_at: Date.now() - 1000,
          finished_at: null,
        },
      ],
    };
    useMesh.setState({
      collabTurnEvents: {
        [collabTurnKey("h1", "p1", "c-run", "t-1")]: {
          events: [],
          hasMore: false,
          loading: false,
          loaded: true,
          error: null,
          reqId: 1,
          stale: false,
        },
      },
    });

    const rowEl = (openTurns: Record<string, boolean>, online: boolean) => (
      <ul>
        <ChildRow
          hubId="h1"
          parent={parent}
          child={runningChild}
          open
          openTurns={openTurns}
          connected={online}
          stopping={false}
          canOpen
          pageActive
          onToggleChild={vi.fn()}
          onToggleTurn={vi.fn()}
          onStopChild={vi.fn()}
          onOpenChild={vi.fn()}
        />
      </ul>
    );

    const view = render(rowEl({}, false));
    // 离线期间展开运行中轮次：不得立即发包，也不得丢掉展开意图。
    view.rerender(rowEl({ "t-1": true }, false));
    expect(loadTurnSpy).not.toHaveBeenCalled();

    // 重连后消费 pendingForceRefreshRef，补做一次 force 强刷。
    view.rerender(rowEl({ "t-1": true }, true));
    await waitFor(() =>
      expect(loadTurnSpy).toHaveBeenCalledWith("p1", "c-run", "t-1", { force: true }),
    );
    expect(loadTurnSpy).toHaveBeenCalledTimes(1);

    // 再次抖动重连（轮次未收起重新展开）不再重复强刷。
    loadTurnSpy.mockClear();
    view.rerender(rowEl({ "t-1": true }, false));
    view.rerender(rowEl({ "t-1": true }, true));
    expect(loadTurnSpy).not.toHaveBeenCalled();
  });
});

describe("额度补拉与告警阈值", () => {
  it("弹层在重连且额度仍为空时补拉，慢回包不提前结束加载", async () => {
    const gates: Array<() => void> = [];
    const refresh = vi.spyOn(hubActions, "refreshQuotas").mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          gates.push(resolve);
        }),
    );
    useMesh.setState({ quotas: [], connection: connected });
    render(<QuotaPopover currentProvider="codex" currentModel="gpt" />);
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("button", { name: "刷新中…" })).toBeTruthy();

    act(() => useMesh.setState({ connection: disconnected, quotas: [] }));
    act(() => useMesh.setState({ connection: connected, quotas: [] }));
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: "刷新中…" })).toBeTruthy();

    await act(async () => {
      gates[0]?.();
    });
    expect(screen.getByRole("button", { name: "刷新中…" })).toBeTruthy();

    await act(async () => {
      gates[1]?.();
    });
    await waitFor(() => expect(screen.getByRole("button", { name: "刷新" })).toBeTruthy());
  });

  it("已有额度时重连不补拉，额度被清空后再连上会补拉", async () => {
    const refresh = vi.spyOn(hubActions, "refreshQuotas").mockResolvedValue(undefined);
    useMesh.setState({ quotas: [sampleQuota], connection: disconnected });
    const view = render(<QuotaPopover currentProvider="codex" currentModel="gpt" />);
    act(() => useMesh.setState({ connection: connected }));
    await act(async () => {
      await Promise.resolve();
    });
    expect(refresh).not.toHaveBeenCalled();

    view.unmount();
    useMesh.setState({ quotas: [sampleQuota], connection: connected });
    render(<QuotaPopover currentProvider="codex" currentModel="gpt" />);
    expect(refresh).not.toHaveBeenCalled();
    act(() => useMesh.setState({ connection: disconnected, quotas: [] }));
    act(() => useMesh.setState({ connection: connected, quotas: [] }));
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
  });

  it("QuotaBuckets 按各自 zeroAt / lowAt 阈值着色并支持无百分比详情", () => {
    const low = render(
      <QuotaBuckets
        zeroAt={0}
        lowAt={20}
        items={[{ key: "a", label: "套餐", remainingPercent: 5, resetText: null }]}
      />,
    );
    expect(low.getByText("剩余 5%").className).toBe(bucketStyles.pctLow);
    low.unmount();

    const zero = render(
      <QuotaBuckets
        zeroAt={5}
        lowAt={20}
        items={[{ key: "a", label: "套餐", remainingPercent: 5, resetText: null }]}
      />,
    );
    expect(zero.getByText("剩余 5%").className).toBe(bucketStyles.pctZero);
  });

  it("按结构化 scope/id 归类额度池并克制提示消耗偏快与 stale 状态", () => {
    const now = 1_700_000_000_000;
    const windowMins = 300;
    const windowMs = windowMins * 60_000;
    // 即使 label 不含任何厂商关键字，也能按 scope 精确匹配模型池。
    const quotas: ProviderQuota[] = [
      {
        provider: "agy",
        logged_in: true,
        plan_label: "Antigravity",
        checked_at: now - 60_000,
        stale: true,
        buckets: [
          {
            id: "claude_gpt_7d",
            scope: "claude_gpt",
            window_duration_mins: 10_080,
            label: "Pool A",
            remaining_percent: 0,
            resets_at: now + 3_600_000,
          },
          {
            id: "gemini_5h",
            scope: "gemini",
            window_duration_mins: windowMins,
            label: "Pool B",
            remaining_percent: 40,
            resets_at: now + windowMs * 0.7, // 过了 30% 时间却消耗了 60%
          },
        ],
      },
      {
        provider: "codex",
        logged_in: false,
        plan_label: null,
        stale: true,
        buckets: [],
      },
    ];

    expect(isBurnPaceFast(quotas[0]!.buckets[1]!, now)).toBe(true);
    // 窗口刚开始 2% 不误报偏快。
    expect(
      isBurnPaceFast(
        {
          id: "five_hour",
          scope: "global",
          window_duration_mins: windowMins,
          label: "5 小时",
          remaining_percent: 80,
          resets_at: now + windowMs * 0.98,
        },
        now,
      ),
    ).toBe(false);

    useMesh.setState({ quotas, connection: connected });
    render(<QuotaPopover currentProvider="agy" currentModel="gemini-2.5-pro" />);
    expect(screen.getByText(/上次/)).toBeTruthy();
    expect(screen.getByText("同步失败，暂未获取")).toBeTruthy();
    expect(screen.queryByText("未登录")).toBeNull();
  });

  it("侧栏额度总览仅统计周额度并忽略 5 小时窗口，纯月度套餐平滑兜底", () => {
    const quotas: ProviderQuota[] = [
      {
        provider: "claude",
        logged_in: true,
        plan_label: "Max",
        checked_at: 1000,
        buckets: [
          {
            id: "five_hour",
            window_duration_mins: 300,
            label: "5 小时",
            remaining_percent: 8,
            resets_at: null,
          },
          {
            id: "monthly_spend",
            label: "月度额外消费",
            remaining_percent: 50,
            resets_at: null,
          },
        ],
      },
      {
        provider: "agy",
        logged_in: true,
        plan_label: "Antigravity",
        checked_at: 1000,
        buckets: [
          {
            id: "gemini_5h",
            scope: "gemini",
            window_duration_mins: 300,
            label: "Gemini · 5 小时",
            remaining_percent: 14,
            resets_at: null,
          },
          {
            id: "gemini_7d",
            scope: "gemini",
            window_duration_mins: 10_080,
            label: "Gemini · 7 天",
            remaining_percent: 93,
            resets_at: null,
          },
          {
            id: "claude_gpt_7d",
            scope: "claude_gpt",
            window_duration_mins: 10_080,
            label: "Claude / GPT · 7 天",
            remaining_percent: 99,
            resets_at: null,
          },
        ],
      },
      {
        provider: "codex",
        logged_in: true,
        plan_label: "Plus",
        checked_at: 1000,
        buckets: [
          { label: "5 小时窗口", remaining_percent: 12, resets_at: null },
          { label: "周额度", remaining_percent: 68, resets_at: null },
        ],
      },
    ];
    const items = summarizeQuotaStrip(quotas);
    expect(items).toHaveLength(3);
    expect(items[0]).toMatchObject({ provider: "codex", remaining: 68 });
    expect(items[1]).toMatchObject({ provider: "agy", remaining: 93 });
    expect(items[2]).toMatchObject({ provider: "claude", remaining: null });

    const monthlyOnly = summarizeQuotaStrip([
      {
        provider: "codex",
        logged_in: true,
        plan_label: "Free",
        checked_at: 1000,
        buckets: [
          {
            id: "monthly",
            window_duration_mins: 43_200,
            label: "30 天",
            remaining_percent: 72,
            resets_at: null,
          },
        ],
      },
    ]);
    expect(monthlyOnly[0]).toMatchObject({ provider: "codex", remaining: 72 });
  });

  it("桌面端与移动端侧栏均将额度条统一置顶于会话列表上方，并在搜索会话时自动收起", () => {
    const sess = testSession({ id: "s-quota-pos", title: "测试会话" });
    useMesh.setState({
      hubId: "h1",
      connection: connected,
      sessions: [sess],
      quotas: [
        {
          provider: "agy",
          logged_in: true,
          plan_label: "Antigravity",
          buckets: [
            {
              id: "weekly",
              window_duration_mins: 10_080,
              label: "周额度",
              remaining_percent: 98,
              resets_at: null,
            },
          ],
        },
      ],
    });

    for (const narrow of [false, true]) {
      const { unmount } = render(<Sidebar narrow={narrow} onCollapse={() => {}} />);
      const stripBtn = screen.getByTitle("查看三家厂商官方剩余额度明细");
      const sessionNode = screen.getByText("测试会话");
      // 额度条严格位于会话列表之前
      expect(
        Boolean(stripBtn.compareDocumentPosition(sessionNode) & Node.DOCUMENT_POSITION_FOLLOWING),
      ).toBe(true);
      // 输入搜索词时额度条自动隐藏，清空后恢复
      const searchInput = screen.getByPlaceholderText("搜索会话");
      fireEvent.change(searchInput, { target: { value: "测试" } });
      expect(screen.queryByTitle("查看三家厂商官方剩余额度明细")).toBeNull();
      fireEvent.change(searchInput, { target: { value: "" } });
      expect(screen.getByTitle("查看三家厂商官方剩余额度明细")).toBeTruthy();
      unmount();
    }
  });
});
