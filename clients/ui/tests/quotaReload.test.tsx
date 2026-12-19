// 额度弹层重连补拉，以及页面/弹层各自的剩余告警阈值。

import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { QuotaBuckets } from "../src/components/QuotaBuckets";
import bucketStyles from "../src/components/QuotaBuckets.module.css";
import type { ProviderQuota } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { isBurnPaceFast, QuotaPopover, resolveSessionQuota } from "../src/views/chat/QuotaPopover";
import { UsagePage } from "../src/views/settings/SettingsView";

const connected = {
  state: "connected" as const,
  server: {
    node_id: "h1",
    name: "Hub",
    version: "1",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "",
  },
  latestSeq: 1,
  latencyMs: 1,
  via: "lan" as const,
  link: null,
};

const disconnected = { state: "disconnected" as const, reason: null };

const sample: ProviderQuota = {
  provider: "codex",
  logged_in: true,
  plan_label: "Plus",
  buckets: [{ label: "5 小时", remaining_percent: 40, resets_at: null }],
};

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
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
    useMesh.setState({ quotas: [sample], connection: disconnected });
    const view = render(<QuotaPopover currentProvider="codex" currentModel="gpt" />);
    act(() => useMesh.setState({ connection: connected }));
    await act(async () => {
      await Promise.resolve();
    });
    expect(refresh).not.toHaveBeenCalled();

    view.unmount();
    useMesh.setState({ quotas: [sample], connection: connected });
    render(<QuotaPopover currentProvider="codex" currentModel="gpt" />);
    expect(refresh).not.toHaveBeenCalled();
    act(() => useMesh.setState({ connection: disconnected, quotas: [] }));
    act(() => useMesh.setState({ connection: connected, quotas: [] }));
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
  });

  it("额度页离线不拉取，连上后补拉", async () => {
    const refresh = vi.spyOn(hubActions, "refreshQuotas").mockResolvedValue(undefined);
    useMesh.setState({ quotas: [], connection: disconnected });
    render(<UsagePage />);
    expect(refresh).not.toHaveBeenCalled();
    act(() => useMesh.setState({ connection: connected }));
    await waitFor(() => expect(refresh).toHaveBeenCalledTimes(1));
  });

  it("额度页 0% 与弹层 5% 使用各自的错误色阈值", () => {
    const low = render(
      <QuotaBuckets
        variant="page"
        zeroAt={0}
        lowAt={20}
        items={[{ key: "a", label: "套餐", remainingPercent: 5, resetText: null }]}
      />,
    );
    expect(low.getByText("剩余 5%").className).toBe(bucketStyles.pctLow);
    low.unmount();

    const zero = render(
      <QuotaBuckets
        variant="compact"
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

    const summary = resolveSessionQuota(quotas, "agy", "gemini-2.5-pro");
    expect(summary?.remaining).toBe(40);
    expect(summary?.shortTag).toBe("Gemini");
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
});
