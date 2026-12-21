// B0-2 模型可见性黑名单、置顶排序与上下文自动压缩红线单测。

import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ContextChart } from "../src/components/ContextChart";
import type { ContextSample, ProviderInfo } from "../src/protocol";
import {
  filterVisibleModels,
  normalizeModelPrefs,
  resolveNewChatChoice,
} from "../src/state/modelPrefs";

afterEach(() => {
  cleanup();
});

import { testModel as makeModel } from "./fixtures/domain";

describe("B0-2 黑名单可见性与置顶", () => {
  const models = [
    makeModel("old-1", "Old 1"),
    makeModel("mid-2", "Mid 2"),
    makeModel("new-flagship", "New Flagship"),
    makeModel("fav-3", "Fav 3"),
  ];

  it("hidden_models 黑名单让新发旗舰默认可见，且保留当前会话模型与置顶顺序", () => {
    const visibleWithCurrent = filterVisibleModels(models, "old-1", {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3", "new-flagship"],
    });
    expect(visibleWithCurrent.map((m) => m.id)).toEqual([
      "fav-3",
      "new-flagship",
      "old-1",
      "mid-2",
    ]);

    const visibleWithoutCurrent = filterVisibleModels(models, undefined, {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3"],
    });
    expect(visibleWithoutCurrent.map((m) => m.id)).toEqual(["fav-3", "mid-2", "new-flagship"]);
  });

  it("resolveNewChatChoice 直接感知 modelPrefs 中的黑名单与置顶", () => {
    const provider: ProviderInfo = {
      kind: "claude",
      label: "Claude Code",
      protocol: "Stream",
      available: true,
      version: "1.0",
      models,
      default_model: "old-1",
      auto_compact: {
        mode: "configurable",
        supports_off: true,
        supports_percent: true,
        presets: [],
      },
      native_steer: false,
      native_compact: true,
    };
    const prefs = normalizeModelPrefs({
      by_provider: {},
      hidden_models: { claude: ["old-1", "mid-2"] },
      pinned_models: { claude: ["fav-3"] },
    });
    const resolved = resolveNewChatChoice([provider], prefs, null);
    expect(resolved?.model.id).toBe("fav-3");
  });
});

describe("B0-2 ContextChart 自动压缩红线", () => {
  const sample = (seq: number, used: number, limit: number): ContextSample => ({
    seq,
    ts: 1_700_000_000_000 + seq * 60_000,
    used,
    limit,
    measured: true,
  });

  it("仅在阈值已知且小于上限时绘制虚线压缩参考线", () => {
    const view = render(
      <ContextChart
        points={[sample(1, 200_000, 1_000_000), sample(2, 600_000, 1_000_000)]}
        peak={600_000}
        compactions={0}
        limit={1_000_000}
        autoCompactThreshold={850_000}
      />,
    );
    expect(screen.getByText("压缩 850k")).toBeTruthy();
    // 压缩线文字独立展示在画布外的图例栏，SVG 内不再叠加文字，避免与纵轴顶线刻度撞车。
    expect(view.container.querySelector("svg text")).toBeNull();
    expect(screen.getByText("900k")).toBeTruthy();
    view.unmount();

    // 峰值接近并超过压缩阈值时（如 554k vs 512k），图例与纵轴刻度分居两侧零重叠。
    const nearPeak = render(
      <ContextChart
        points={[
          sample(1, 300_000, 1_048_576),
          sample(2, 554_000, 1_048_576),
          sample(3, 464_000, 1_048_576),
        ]}
        peak={554_000}
        compactions={0}
        limit={1_048_576}
        autoCompactThreshold={512_000}
      />,
    );
    expect(nearPeak.container.querySelector("svg text")).toBeNull();
    expect(screen.getByText("压缩 512k")).toBeTruthy();
    expect(screen.getByText("560k")).toBeTruthy();
    nearPeak.unmount();

    // 阈值 >= limit 时不展示无效参考线。
    render(
      <ContextChart
        points={[sample(1, 200_000, 1_000_000)]}
        peak={200_000}
        compactions={0}
        limit={1_000_000}
        autoCompactThreshold={1_000_000}
      />,
    );
    expect(screen.queryByText(/压缩 /)).toBeNull();
  });
});
