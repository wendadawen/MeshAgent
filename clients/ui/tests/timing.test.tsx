// 对话性能 TTFT、TPOT、TPS 统计与 TurnFooter/TurnTiming 交互测试。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { Event, EventEnvelope, TurnUsage } from "../src/protocol";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { calcTurnTiming, formatTpot, formatTtft } from "../src/state/timing";
import type { TurnEntry } from "../src/state/types";
import { TurnFooter } from "../src/views/chat/TurnFooter";

function env(seq: number, ts: number, event: Event): EventEnvelope {
  return { seq, ts, session_id: "s1", event };
}

function finish(
  overrides: Partial<Extract<Event, { type: "turn_finished" }>> = {},
): Extract<Event, { type: "turn_finished" }> {
  return {
    type: "turn_finished",
    turn_id: "t1",
    ok: true,
    interrupted: false,
    error: null,
    duration_ms: 2000,
    wait_ms: 0,
    model: "claude-4",
    provider: "claude",
    usage: null,
    ...overrides,
  };
}

function usage(input: number, output: number, extra: Partial<TurnUsage> = {}): TurnUsage {
  return {
    input_tokens: input,
    output_tokens: output,
    total_tokens: input + output,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    ...extra,
  };
}

function firstTurn(events: EventEnvelope[]): TurnEntry {
  const turn = foldEvents(events, EMPTY_TIMELINE).entries.find((e) => e.kind === "turn");
  if (!turn || turn.kind !== "turn") throw new Error("缺少目标回合");
  return turn;
}

afterEach(cleanup);

describe("turn timing metrics & TurnTiming UI", () => {
  it("纯流式正文回合区分观测 TTFT、推算 TPOT 与既有 TPS，展开不显示费用且注明口径", () => {
    // 4 段等长英文块，每块约 10 tok，每 500ms 一块：后 3 块覆盖 75% 输出、耗时 1500ms。
    const chunk = "abcdefghij".repeat(4);
    const turn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1600, { type: "text_delta", text: chunk }),
      env(3, 2100, { type: "text_delta", text: chunk }),
      env(4, 2600, { type: "text_delta", text: chunk }),
      env(5, 3100, { type: "text_delta", text: chunk }),
      env(
        6,
        3200,
        finish({
          duration_ms: 2200,
          usage: usage(12_000, 40, {
            cache_read_tokens: 8_000,
            cache_creation_tokens: 500,
            cost_usd_micros: 123_456,
          }),
        }),
      ),
    ]);

    const summary = calcTurnTiming(turn);
    expect(summary.ttft.quality).toBe("observed");
    expect(summary.ttft.firstOutputKind).toBe("text");
    expect(summary.ttft.ms).toBe(600);
    expect(summary.tpot.quality).toBe("derived");
    // 1500ms / (40 * 0.75) = 50ms/tok
    expect(summary.tpot.msPerToken).toBeCloseTo(50, 1);
    expect(summary.tps.quality).toBe("derived");

    const { container } = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    const trigger = screen.getByRole("button", { name: /性能明细/ });
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(trigger.textContent).toContain("TTFT 600ms · TPOT 50ms/tok");
    expect(container.textContent).toContain("18 tok/s");
    expect(screen.queryByRole("region", { name: "本轮性能详情" })).toBeNull();

    fireEvent.click(trigger);
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    const region = screen.getByRole("region", { name: "本轮性能详情" });
    expect(region.textContent).toContain("首正文 · 观测");
    expect(region.textContent).toContain("推算");
    expect(region.textContent).toContain("缓存命中 8.0k");
    expect(region.textContent).toContain("缓存写入 500");
    expect(region.textContent).toContain("非服务端实测");
    expect(region.textContent).toContain("不按思考切换或工具间隔拆分独立请求");
    expect(region.textContent).not.toContain("$");
    expect(region.textContent).not.toContain("费用");

    fireEvent.click(trigger);
    expect(screen.queryByRole("region", { name: "本轮性能详情" })).toBeNull();
  });

  it("思考切换正文时区分首思考与首正文，不把思考切换拆成独立请求", () => {
    const turn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1350, { type: "thinking_delta", text: "先分析现有事件结构和时间锚点" }),
      env(3, 1750, { type: "thinking_delta", text: "再核对边界条件与回退逻辑" }),
      env(4, 2150, { type: "text_delta", text: "最终结论：按事件流口径展示。" }),
      env(5, 2550, { type: "text_delta", text: "补充说明：不虚构单次请求边界。" }),
      env(6, 2600, finish({ duration_ms: 1600, usage: usage(500, 40) })),
    ]);

    const summary = calcTurnTiming(turn);
    expect(summary.ttft.quality).toBe("observed");
    expect(summary.ttft.firstOutputKind).toBe("think");
    expect(summary.ttft.ms).toBe(350);
    expect(summary.ttft.firstTextMs).toBe(1150);
    expect(summary.ttft.firstTextEstimated).toBe(false);
    expect(summary.tpot.quality).toBe("derived");

    render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /性能明细/ }));
    const region = screen.getByRole("region", { name: "本轮性能详情" });
    expect(region.textContent).toContain("首思考 · 观测");
    expect(region.textContent).toContain("首正文 1.1s");
  });

  it("工具与重叠人工审批在首输出前时 TTFT 标估计且不重复扣等待，TPOT 不被未流式工具参数污染", () => {
    const turn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1500, { type: "tool_started", call_id: "c1", name: "bash", input_summary: "test" }),
      env(3, 1600, {
        type: "approval_requested",
        request: {
          id: "ap1",
          session_id: "s1",
          tool_name: "bash",
          summary: "test",
          detail: null,
          created_at: 1600,
        },
      }),
      env(4, 31_600, {
        type: "approval_resolved",
        approval_id: "ap1",
        decision: "allow_once",
        resolved_by: "human",
      }),
      env(5, 32_600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      // 首输出在工具完成后到达：raw=32_100ms，扣并发合并工具+审批区间 31_100ms => 估计 1000ms
      env(6, 33_100, { type: "text_delta", text: "第一段简短输出内容" }),
      env(7, 33_600, { type: "text_delta", text: "第二段简短输出内容用于校验流式估算" }),
      env(
        8,
        33_700,
        finish({
          duration_ms: 2700,
          wait_ms: 30_000,
          // 模拟工具参数占用了大量 output_tokens，绝不能拿 7000 除 500ms 流式区间
          usage: usage(20_000, 7000),
        }),
      ),
    ]);

    const summary = calcTurnTiming(turn);
    expect(summary.ttft.quality).toBe("estimated");
    expect(summary.ttft.ms).toBe(1000);
    expect(formatTtft(summary.ttft)).toBe("~1.0s");
    expect(summary.tpot.quality).toBe("estimated");
    expect(summary.tpot.msPerToken).toBeGreaterThan(20);
    expect(formatTpot(summary.tpot)).toMatch(/^~\d+ms\/tok$/);
    expect(summary.durations.toolExecMs).toBe(1100);
    expect(summary.durations.waitMs).toBe(30_000);

    // 首输出前存在未闭合工具耗时，TTFT 必须回落未知
    const brokenToolTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1300, { type: "tool_started", call_id: "c2", name: "bash", input_summary: "ls" }),
      env(3, 2500, { type: "text_delta", text: "中途输出" }),
      env(4, 2600, finish({ duration_ms: 1600 })),
    ]);
    expect(calcTurnTiming(brokenToolTurn).ttft.quality).toBe("unknown");
  });

  it("处理空输出、控制前缀、单块缓冲输出与隐藏推理 token 偏差", () => {
    const emptyTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1400, { type: "text_delta", text: "   \n" }),
      env(3, 1800, finish({ duration_ms: 800 })),
    ]);
    const emptySummary = calcTurnTiming(emptyTurn);
    expect(emptySummary.ttft.quality).toBe("unknown");
    expect(emptySummary.tpot.quality).toBe("unknown");

    // 剥离分片到达的 ::browser-complete 控制标记，仅从真正可见正文起算 TTFT
    const controlTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1200, { type: "text_delta", text: '::browser-complete{title="doc' }),
      env(3, 1400, { type: "text_delta", text: '"}\n' }),
      env(4, 1750, { type: "text_delta", text: "真正可见的第一段正文" }),
      env(5, 2250, { type: "text_delta", text: "第二段可见正文用于形成区间" }),
      env(6, 2300, finish({ duration_ms: 1300 })),
    ]);
    expect(calcTurnTiming(controlTurn).ttft.ms).toBe(750);
    expect(calcTurnTiming(controlTurn).ttft.quality).toBe("observed");

    // 单块贴近结束的缓冲输出：TTFT 标估计，TPOT 标未知
    const buffered = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t3", kind: "chat" }),
      env(2, 2980, { type: "text_delta", text: "整段一次性返回的正文内容" }),
      env(3, 3000, finish({ duration_ms: 2000, usage: usage(100, 30) })),
    ]);
    expect(calcTurnTiming(buffered).ttft.quality).toBe("estimated");
    expect(calcTurnTiming(buffered).tpot.quality).toBe("unknown");

    // 上报 output_tokens 远高于可见短流式输出（例如隐藏推理），拒绝虚假高推算，回落未知
    const hiddenReasoning = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t4", kind: "chat" }),
      env(2, 6000, { type: "text_delta", text: "ok" }),
      env(3, 6400, { type: "text_delta", text: "!" }),
      env(4, 6500, finish({ duration_ms: 5500, usage: usage(100, 1500) })),
    ]);
    expect(calcTurnTiming(hiddenReasoning).tpot.quality).toBe("unknown");
  });

  it("处理断线补回无起点与重复事件回放，且任意切分页缝合与全量回放完全一致", () => {
    // 断线补回从流式半途接入：缺少 turn_started -> TTFT 未知，TPOT 仅基于已收流式估算
    const partial = firstTurn([
      env(10, 5000, { type: "text_delta", text: "补回前半段内容" }),
      env(11, 5500, { type: "text_delta", text: "补回后半段足够长的流式文本" }),
      env(12, 5600, finish({ duration_ms: 2000, usage: usage(1000, 200) })),
    ]);
    const partialSummary = calcTurnTiming(partial);
    expect(partialSummary.ttft.quality).toBe("unknown");
    expect(partialSummary.tpot.quality).toBe("estimated");

    // 重复序号回放不重复累计计时
    const fullEvents: EventEnvelope[] = [
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1400, { type: "thinking_delta", text: "思考第一步" }),
      env(3, 1800, { type: "text_delta", text: "第一段正文内容" }),
      env(4, 2100, { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" }),
      env(5, 3600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(6, 4000, { type: "text_delta", text: "工具后的第一段正文" }),
      env(7, 4500, { type: "text_delta", text: "工具后的第二段正文用于验证接缝" }),
      env(8, 4600, finish({ duration_ms: 3600, usage: usage(300, 80) })),
    ];
    const base = foldEvents(fullEvents, EMPTY_TIMELINE);
    const replayed = foldEvents(fullEvents.slice(0, 5), base);
    const expected = calcTurnTiming(base.entries[0] as TurnEntry);
    expect(calcTurnTiming(replayed.entries[0] as TurnEntry)).toEqual(expected);

    // 在任意两个事件之间切分页，向上翻页缝合后应与全量折叠得出一致的 TTFT/TPOT/TPS
    for (let split = 1; split < fullEvents.length; split += 1) {
      const newer = foldEvents(fullEvents.slice(split), EMPTY_TIMELINE);
      const stitched = prependOlderEvents(fullEvents.slice(0, split), false, newer);
      const turn = stitched.entries.find((e) => e.kind === "turn");
      expect(turn?.kind).toBe("turn");
      if (turn?.kind === "turn") {
        expect(calcTurnTiming(turn)).toEqual(expected);
      }
    }
  });

  it("进行中仅在首输出到达后展示 TTFT，已打断回合保留可展开性能详情", () => {
    const waitingTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
    ]);
    const { rerender, container } = render(<TurnFooter sessionId="s1" turn={waitingTurn} isLast />);
    expect(container.textContent).toContain("进行中");
    expect(container.textContent).not.toContain("TTFT");

    const streamingTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1450, { type: "text_delta", text: "正在生成回答" }),
    ]);
    rerender(<TurnFooter sessionId="s1" turn={streamingTurn} isLast />);
    expect(container.textContent).toContain("TTFT 450ms");

    const stoppedTurn = firstTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1450, { type: "text_delta", text: "打断前输出第一段" }),
      env(3, 1950, { type: "text_delta", text: "打断前输出第二段足够长文本" }),
      env(4, 2000, finish({ ok: false, interrupted: true, duration_ms: 1000 })),
    ]);
    rerender(<TurnFooter sessionId="s1" turn={stoppedTurn} isLast />);
    expect(container.textContent).toContain("已打断");
    fireEvent.click(screen.getByRole("button", { name: /性能明细/ }));
    expect(screen.getByRole("region", { name: "本轮性能详情" }).textContent).toContain("已打断");
  });
});
