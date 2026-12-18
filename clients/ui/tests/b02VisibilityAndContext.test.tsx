// B0-2 模型可见性黑名单、置顶排序与上下文自动压缩红线单测。

import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ContextChart } from "../src/components/ContextChart";
import type { ContextSample, ModelInfo, ProviderInfo } from "../src/protocol";
import {
  filterVisibleModels,
  normalizeModelPrefs,
  resolveNewChatChoice,
} from "../src/state/modelPrefs";

afterEach(() => {
  cleanup();
});

function makeModel(id: string, label: string): ModelInfo {
  return {
    id,
    label,
    efforts: [],
    default_effort: null,
    supports_fast: false,
    supports_thinking: false,
    default_thinking: false,
    supports_image: true,
    context_tiers: [],
    default_context_tier: null,
  };
}

describe("B0-2 黑名单可见性与置顶", () => {
  const models = [
    makeModel("old-1", "Old 1"),
    makeModel("mid-2", "Mid 2"),
    makeModel("new-flagship", "New Flagship"),
    makeModel("fav-3", "Fav 3"),
  ];

  it("hidden_models 黑名单让新发旗舰默认可见，且保留当前会话模型与置顶顺序", () => {
    const visibleWithCurrent = filterVisibleModels(models, ["old-1"], "old-1", {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3", "new-flagship"],
    });
    expect(visibleWithCurrent.map((m) => m.id)).toEqual([
      "fav-3",
      "new-flagship",
      "old-1",
      "mid-2",
    ]);

    const visibleWithoutCurrent = filterVisibleModels(models, ["old-1"], undefined, {
      hiddenIds: ["old-1"],
      pinnedIds: ["fav-3"],
    });
    expect(visibleWithoutCurrent.map((m) => m.id)).toEqual(["fav-3", "mid-2", "new-flagship"]);
  });

  it("无 hidden_models 时兼容旧 enabled_models 白名单", () => {
    const visible = filterVisibleModels(models, ["old-1", "mid-2"], "fav-3");
    expect(visible.map((m) => m.id)).toEqual(["old-1", "mid-2", "fav-3"]);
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
      auto_compact: { mode: "configurable", supports_off: true, supports_percent: true, presets: [] },
      native_steer: false,
      native_compact: true,
    };
    const prefs = normalizeModelPrefs({
      by_provider: {},
      hidden_models: { claude: ["old-1", "mid-2"] },
      pinned_models: { claude: ["fav-3"] },
    });
    const resolved = resolveNewChatChoice([provider], { claude: ["old-1"] }, prefs, null);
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
    view.unmount();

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
