// 时间线跨页缝合、上下文长度变化序列与曲线图组件测试。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ContextChart } from "../src/components/ContextChart";
import type { Event, EventEnvelope } from "../src/protocol";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  seedSessionStats,
} from "../src/state/timeline";

function env(seq: number, event: Event, ts = 1_700_000_000_000 + seq * 60_000): EventEnvelope {
  return { seq, ts, session_id: "s1", event };
}

afterEach(cleanup);

describe("timeline contextHistory & cross-page stitching", () => {
  it("记录上下文变化、去重连续平稳点并自动标记压缩回落", () => {
    const events: EventEnvelope[] = [
      env(1, { type: "context_updated", used: 40_000, limit: 1_000_000 }),
      env(2, { type: "context_updated", used: 40_000, limit: 1_000_000 }),
      env(3, { type: "context_updated", used: 180_000, limit: 1_000_000 }),
      env(4, { type: "context_updated", used: 260_000, limit: 1_000_000 }),
      // 模拟自动/手动压缩后从 260k 骤降至 72k
      env(5, { type: "context_updated", used: 72_000, limit: 1_000_000 }),
      env(6, { type: "context_updated", used: 95_000, limit: 1_000_000 }),
    ];
    const tl = foldEvents(events, EMPTY_TIMELINE);
    expect(tl.contextHistory).toHaveLength(5);
    expect(tl.contextHistory.map((p) => p.used)).toEqual([40_000, 180_000, 260_000, 72_000, 95_000]);
    expect(tl.contextHistory[3]?.reset).toBe("compact");
    expect(tl.contextHistory[4]?.reset).toBeUndefined();
  });

  it("跨页翻页时无缝缝合被切分的同一回合与上下文曲线接缝", () => {
    const olderPage: EventEnvelope[] = [
      env(1, { type: "user_message", text: "帮我重构", images: [] }),
      env(2, { type: "turn_started", turn_id: "t1" }),
      env(3, { type: "text_delta", text: "前半段" }),
      env(4, { type: "tool_started", call_id: "c1", name: "Read", input_summary: "a.rs" }),
      env(5, { type: "context_updated", used: 240_000, limit: 1_000_000 }),
    ];
    const newerPage: EventEnvelope[] = [
      env(6, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(7, { type: "text_delta", text: "后半段" }),
      env(8, { type: "context_updated", used: 68_000, limit: 1_000_000 }),
      env(9, {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 1200,
        wait_ms: 0,
        model: "claude-opus",
        provider: "claude",
        account_id: null,
        usage: null,
      }),
    ];

    const current = foldEvents(newerPage, EMPTY_TIMELINE);
    const stitched = prependOlderEvents(olderPage, false, current);

    expect(stitched.entries).toHaveLength(2);
    expect(stitched.entries[0]?.kind).toBe("user");
    const turn = stitched.entries[1];
    expect(turn?.kind).toBe("turn");
    if (turn?.kind === "turn") {
      expect(turn.state).toBe("done");
      const tool = turn.parts.find((p) => p.kind === "tool");
      expect(tool?.kind === "tool" && tool.ok).toBe(true);
      expect(tool?.kind === "tool" && tool.name).toBe("Read");
      const texts = turn.parts.filter((p) => p.kind === "text").map((p) => p.text);
      expect(texts.join("")).toBe("前半段后半段");
    }

    expect(stitched.contextHistory).toHaveLength(2);
    expect(stitched.contextHistory[1]?.reset).toBe("compact");
  });

  it("ContextChart 正确展示峰值、压缩次数与点击切点读数", () => {
    const points = [
      { seq: 1, ts: 1_700_000_000_000, used: 50_000, limit: 1_000_000 },
      { seq: 2, ts: 1_700_000_060_000, used: 260_000, limit: 1_000_000 },
      { seq: 3, ts: 1_700_000_120_000, used: 72_000, limit: 1_000_000, reset: "compact" as const },
    ];
    const { container } = render(<ContextChart points={points} limit={1_000_000} />);

    expect(screen.getByText("上下文变化")).toBeTruthy();
    expect(screen.getByText("峰值 260k")).toBeTruthy();
    expect(screen.getByText("压缩 1 次")).toBeTruthy();
    expect(screen.getByText("压缩回落")).toBeTruthy();

    const hits = container.querySelectorAll("rect");
    expect(hits.length).toBe(3);
    fireEvent.click(hits[1]!);
    expect(screen.getByText("260k (26%)")).toBeTruthy();
  });

  it("Hub 权威 SessionStats 初始化后，向上翻页不重复计数，仅对后续新事件增量叠加", () => {
    const page2: EventEnvelope[] = [
      env(10, { type: "user_message", text: "最新一轮", images: [] }),
      env(11, { type: "turn_started", turn_id: "t5" }),
      env(12, { type: "context_updated", used: 366_000, limit: 1_048_576 }),
      env(13, {
        type: "turn_finished",
        turn_id: "t5",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 800,
        wait_ms: 0,
        model: "gemini-4-neon",
        provider: "agy",
        account_id: null,
        usage: {
          input_tokens: 40_000,
          output_tokens: 8_000,
          total_tokens: 48_000,
          cache_read_tokens: 0,
          cache_creation_tokens: 0,
        },
      }),
    ];
    const seeded = seedSessionStats(foldEvents(page2, EMPTY_TIMELINE), {
      as_of_seq: 13,
      turn_count: 32,
      has_usage: true,
      total_usage: {
        input_tokens: 3_600_000,
        output_tokens: 540_000,
        total_tokens: 4_140_000,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
      },
      context_history: [
        { seq: 2, ts: 1_700_000_002_000, used: 524_000, limit: 1_048_576 },
        { seq: 3, ts: 1_700_000_003_000, used: 28_000, limit: 1_048_576, reset: "compact" },
        { seq: 12, ts: 1_700_000_012_000, used: 366_000, limit: 1_048_576 },
      ],
    });
    expect(seeded.turnCount).toBe(32);
    expect(seeded.totalUsage.input_tokens).toBe(3_600_000);
    expect(seeded.contextHistory).toHaveLength(3);

    // 向上翻页补回旧回合，不应把总轮数或总 tokens 重复叠加
    const olderPage: EventEnvelope[] = [
      env(1, { type: "user_message", text: "早期一轮", images: [] }),
      env(2, { type: "turn_started", turn_id: "t1" }),
      env(3, {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 500,
        wait_ms: 0,
        model: "gemini-4-neon",
        provider: "agy",
        account_id: null,
        usage: {
          input_tokens: 100_000,
          output_tokens: 10_000,
          total_tokens: 110_000,
          cache_read_tokens: 0,
          cache_creation_tokens: 0,
        },
      }),
    ];
    const afterPrepend = prependOlderEvents(olderPage, false, seeded);
    expect(afterPrepend.turnCount).toBe(32);
    expect(afterPrepend.totalUsage.input_tokens).toBe(3_600_000);
    expect(afterPrepend.contextHistory).toHaveLength(3);

    // 后续新实时回合（seq > 13）才递增
    const afterLive = foldEvents(
      [
        env(14, { type: "context_updated", used: 390_000, limit: 1_048_576 }),
        env(15, {
          type: "turn_finished",
          turn_id: "t6",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 500,
          wait_ms: 0,
          model: "gemini-4-neon",
          provider: "agy",
          account_id: null,
          usage: {
            input_tokens: 50_000,
            output_tokens: 5_000,
            total_tokens: 55_000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
          },
        }),
      ],
      afterPrepend,
    );
    expect(afterLive.turnCount).toBe(33);
    expect(afterLive.totalUsage.input_tokens).toBe(3_650_000);
    expect(afterLive.contextHistory).toHaveLength(4);
  });
});
