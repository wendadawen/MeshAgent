import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProviderQuota } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { isBurnPaceFast, QuotaBuckets, QuotaPopover } from "../src/views/sidebar/QuotaStrip";
import bucketStyles from "../src/views/sidebar/QuotaPopover.module.css";
import { summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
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
  resetMeshState();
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
    expect(items[1]).toMatchObject({ provider: "agy", remaining: 99 });
    expect(items[2]).toMatchObject({ provider: "claude", remaining: null });

    // 一个独立模型池用光不代表整家没额度；有总额度时以总额度为准。
    const week = (scope: string, remaining_percent: number) => ({
      scope,
      window_duration_mins: 10_080,
      label: scope,
      remaining_percent,
      resets_at: null,
    });
    const pools = summarizeQuotaStrip([
      { ...quotas[1]!, buckets: [week("claude_gpt", 0), week("gemini", 73)] },
      { ...quotas[0]!, buckets: [week("opus", 0), week("global", 60)] },
    ]);
    expect(pools[1]).toMatchObject({ provider: "agy", remaining: 73 });
    expect(pools[2]).toMatchObject({ provider: "claude", remaining: 60 });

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
