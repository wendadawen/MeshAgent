import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ProviderQuota } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { isBurnPaceFast, QuotaPopover } from "../src/views/sidebar/QuotaStrip";
import bucketStyles from "../src/views/sidebar/QuotaPopover.module.css";
import { quotaMeta, quotaTitle, summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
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
    render(<QuotaPopover />);
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(screen.getByTitle("刷新中…")).toBeTruthy();

    act(() => useMesh.setState({ connection: disconnected, quotas: [] }));
    act(() => useMesh.setState({ connection: connected, quotas: [] }));
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(2));
    expect(screen.getByTitle("刷新中…")).toBeTruthy();

    await act(async () => {
      gates[0]?.();
    });
    expect(screen.getByTitle("刷新中…")).toBeTruthy();

    await act(async () => {
      gates[1]?.();
    });
    await waitFor(() => expect(screen.getByTitle("刷新")).toBeTruthy());
  });

  it("打开弹层即刷新，各额度按剩余多少着色", async () => {
    const refresh = vi.spyOn(hubActions, "refreshQuotas").mockResolvedValue(undefined);
    const bucket = (label: string, remaining_percent: number) => ({
      label,
      remaining_percent,
      resets_at: null,
    });
    useMesh.setState({
      quotas: [{ ...sampleQuota, buckets: [bucket("每周", 20), bucket("5 小时", 5)] }],
      connection: connected,
    });
    render(<QuotaPopover />);
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
    expect(screen.getByText("20%").className).toContain(bucketStyles.pctWarn);
    expect(screen.getByText("5%").className).toContain(bucketStyles.pctErr);
  });

  it("按结构化 scope/id 归类额度池并克制提示消耗偏快与 stale 状态", () => {
    const now = Date.now();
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
    render(<QuotaPopover />);
    expect(screen.getByText("偏快")).toBeTruthy();
    expect(screen.getByText(/上次/)).toBeTruthy();
    expect(screen.getByText("同步失败，暂未获取")).toBeTruthy();
    expect(screen.queryByText("未登录")).toBeNull();
  });

  it("侧栏额度总览取 5 小时与 7 天里更紧的窗口，纯月度套餐平滑兜底", () => {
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
    expect(items[0]).toMatchObject({
      provider: "codex",
      quota: { remaining: 12, period: "5小时" },
    });
    expect(items[1]).toMatchObject({ provider: "agy", quota: { remaining: 99, period: "7天" } });
    expect(items[2]).toMatchObject({
      provider: "claude",
      quota: { remaining: 8, period: "5小时" },
    });

    // 周期与刷新倒计时格式化，缺哪项就不写哪项；悬停写全称和具体刷新时刻。
    const baseNow = new Date(2027, 0, 2, 10, 0, 0).getTime();
    expect(
      quotaMeta(
        { remaining: 41, label: "5 小时", period: "5小时", resetsAt: baseNow + 7_260_000 },
        baseNow,
      ),
    ).toBe("5小时 · 2h后");
    expect(
      quotaMeta(
        { remaining: 70, label: "7 天", period: "7天", resetsAt: baseNow + 3 * 86_400_000 },
        baseNow,
      ),
    ).toBe("7天 · 3d后");
    expect(
      quotaMeta({ remaining: 70, label: "7 天", period: "7天", resetsAt: null }, baseNow),
    ).toBe("7天");
    expect(
      quotaMeta(
        { remaining: 70, label: "自定义", period: null, resetsAt: baseNow + 7_260_000 },
        baseNow,
      ),
    ).toBe("2h后刷新");
    expect(
      quotaMeta({ remaining: 70, label: "自定义", period: null, resetsAt: null }, baseNow),
    ).toBe("");
    expect(
      quotaTitle(
        "Codex",
        { remaining: 41, label: "5 小时", period: "5小时", resetsAt: baseNow + 7_200_000 },
        baseNow,
      ),
    ).toBe("Codex 5 小时剩余 41% · 今天 12:00 刷新");
    expect(
      quotaTitle(
        "Codex",
        { remaining: 41, label: "5 小时", period: "5小时", resetsAt: null },
        baseNow,
      ),
    ).toBe("Codex 5 小时剩余 41%");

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
    expect(pools[1]).toMatchObject({ provider: "agy", quota: { remaining: 73 } });
    expect(pools[2]).toMatchObject({ provider: "claude", quota: { remaining: 60 } });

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
    expect(monthlyOnly[0]).toMatchObject({
      provider: "codex",
      quota: { remaining: 72, period: "本月" },
    });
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
