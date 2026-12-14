// 额度弹层重连补拉，以及页面/弹层各自的剩余告警阈值。

import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { QuotaBuckets } from "../src/components/QuotaBuckets";
import bucketStyles from "../src/components/QuotaBuckets.module.css";
import type { ProviderQuota } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { QuotaPopover } from "../src/views/chat/QuotaPopover";
import { UsagePage } from "../src/views/settings/UsagePage";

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
});
