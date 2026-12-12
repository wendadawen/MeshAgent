// 对话性能 TTFT / TPOT 核心口径与 TurnFooter 折叠交互测试。

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { Event, EventEnvelope, TurnInference, TurnUsage } from "../src/protocol";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { addUsage } from "../src/state/timelineHelpers";
import {
  MAX_TURN_INFERENCES,
  calcTurnInferences,
  calcTurnTiming,
  formatInferenceInput,
  formatTpot,
  formatTtft,
} from "../src/state/timing";
import type { TurnEntry } from "../src/state/types";
import { TurnFooter } from "../src/views/chat/TurnFooter";

const env = (seq: number, ts: number, event: Event): EventEnvelope => ({
  seq,
  ts,
  session_id: "s1",
  event,
});

const finish = (
  over: Partial<Extract<Event, { type: "turn_finished" }>> = {},
): Extract<Event, { type: "turn_finished" }> => ({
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
  ...over,
});

const usage = (input: number, output: number, extra: Partial<TurnUsage> = {}): TurnUsage => ({
  input_tokens: input,
  output_tokens: output,
  total_tokens: input + output,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
  ...extra,
});

function foldTurn(events: EventEnvelope[]): TurnEntry {
  const turn = foldEvents(events, EMPTY_TIMELINE).entries.find((e) => e.kind === "turn");
  if (!turn || turn.kind !== "turn") throw new Error("缺少回合");
  return turn;
}

afterEach(cleanup);

describe("turn timing", () => {
  it("区分首正文/首思考观测、上报推算 TPOT、既有 TPS 与折叠口径展示", () => {
    const chunk = "abcdefghij".repeat(4);
    const turn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1600, { type: "text_delta", text: chunk }),
      env(3, 2100, { type: "text_delta", text: chunk }),
      env(4, 2600, { type: "text_delta", text: chunk }),
      env(5, 3100, { type: "text_delta", text: chunk }),
      env(6, 3200, finish({ duration_ms: 2200, usage: usage(12_000, 40) })),
    ]);

    const s = calcTurnTiming(turn);
    expect(s.ttft).toEqual({ value: 600, estimated: false, kind: "text", note: "首正文观测" });
    expect(s.tpot.estimated).toBe(false);
    expect(s.tpot.value).toBeCloseTo(50, 1);

    const { container } = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    const btn = screen.getByRole("button", { name: /性能明细/ });
    expect(btn.textContent).toContain("TTFT 600ms · TPOT 50ms/tok");
    expect(container.textContent).toContain("18 tok/s");
    expect(screen.queryByRole("region", { name: "本轮性能详情" })).toBeNull();

    fireEvent.click(btn);
    const region = screen.getByRole("region", { name: "本轮性能详情" });
    expect(region.textContent).toContain("首正文观测");
    expect(region.textContent).toContain("流式区间与上报输出推算");
    expect(region.textContent).toContain("非服务端实测");
    expect(region.textContent).not.toContain("$");

    // 思考切换正文不拆分独立请求，TTFT 明确标首思考观测
    const thinkTurn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1350, { type: "thinking_delta", text: "先分析问题并规划步骤" }),
      env(3, 1850, { type: "text_delta", text: "再输出最终正文结论说明" }),
      env(4, 1900, finish({ duration_ms: 900, usage: usage(500, 20) })),
    ]);
    expect(calcTurnTiming(thinkTurn).ttft).toMatchObject({
      value: 350,
      estimated: false,
      kind: "think",
      note: "首思考观测",
    });
  });

  it("处理前置工具与重叠人工审批、未闭合工具，且 TPOT 不被工具参数污染", () => {
    const turn = foldTurn([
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
      env(6, 33_100, { type: "text_delta", text: "第一段简短输出内容" }),
      env(7, 33_600, { type: "text_delta", text: "第二段简短输出内容用于估算" }),
      env(8, 33_700, finish({ duration_ms: 2700, wait_ms: 30_000, usage: usage(20_000, 7000) })),
    ]);
    const s = calcTurnTiming(turn);
    expect(s.ttft).toMatchObject({ value: 1000, estimated: true });
    expect(formatTtft(s.ttft)).toBe("~1.0s");
    expect(s.tpot.estimated).toBe(true);
    expect(s.tpot.value).toBeGreaterThan(20);
    expect(formatTpot(s.tpot)).toMatch(/^~\d+ms\/tok$/);

    const unclosed = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1300, { type: "tool_started", call_id: "c2", name: "bash", input_summary: "ls" }),
      env(3, 2500, { type: "text_delta", text: "中途输出" }),
      env(4, 2600, finish({ duration_ms: 1600 })),
    ]);
    expect(calcTurnTiming(unclosed).ttft.value).toBeNull();
  });

  it("处理空输出、控制前缀、单块缓冲与隐藏推理 token 偏差", () => {
    const empty = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
        env(2, 1400, { type: "text_delta", text: " \n" }),
        env(3, 1800, finish({ duration_ms: 800 })),
      ]),
    );
    expect(empty.ttft.value).toBeNull();
    expect(empty.tpot.value).toBeNull();

    const ctrl = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
        env(2, 1200, { type: "text_delta", text: '::browser-complete{title="doc' }),
        env(3, 1400, { type: "text_delta", text: '"}\n' }),
        env(4, 1750, { type: "text_delta", text: "真正可见正文" }),
        env(5, 2250, { type: "text_delta", text: "继续流式输出" }),
        env(6, 2300, finish({ duration_ms: 1300 })),
      ]),
    );
    expect(ctrl.ttft).toMatchObject({ value: 750, estimated: false });

    const single = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t3", kind: "chat" }),
        env(2, 2980, { type: "text_delta", text: "一次性返回正文" }),
        env(3, 3000, finish({ duration_ms: 2000, usage: usage(100, 30) })),
      ]),
    );
    expect(single.ttft.estimated).toBe(true);
    expect(single.tpot.value).toBeNull();

    const hidden = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t4", kind: "chat" }),
        env(2, 6000, { type: "text_delta", text: "ok" }),
        env(3, 6400, { type: "text_delta", text: "!" }),
        env(4, 6500, finish({ duration_ms: 5500, usage: usage(100, 1500) })),
      ]),
    );
    expect(hidden.tpot.value).toBeNull();
  });

  it("处理缺起点断线补回、重复回放、任意切页缝合与进行中/已打断展示", () => {
    const partial = calcTurnTiming(
      foldTurn([
        env(10, 5000, { type: "text_delta", text: "补回前半段内容" }),
        env(11, 5500, { type: "text_delta", text: "补回后半段足够长的流式文本" }),
        env(12, 5600, finish({ duration_ms: 2000, usage: usage(1000, 200) })),
      ]),
    );
    expect(partial.ttft.value).toBeNull();
    expect(partial.tpot.estimated).toBe(true);

    const events: EventEnvelope[] = [
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1400, { type: "thinking_delta", text: "思考第一步" }),
      env(3, 1800, { type: "text_delta", text: "第一段正文内容" }),
      env(4, 2100, { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" }),
      env(5, 3600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(6, 4000, { type: "text_delta", text: "工具后第一段正文" }),
      env(7, 4500, { type: "text_delta", text: "工具后第二段正文用于验证接缝" }),
      env(8, 4600, finish({ duration_ms: 3600, usage: usage(300, 80) })),
    ];
    const base = foldEvents(events, EMPTY_TIMELINE);
    const expected = calcTurnTiming(base.entries[0] as TurnEntry);
    expect(calcTurnTiming(foldEvents(events.slice(0, 5), base).entries[0] as TurnEntry)).toEqual(
      expected,
    );

    for (let split = 1; split < events.length; split += 1) {
      const stitched = prependOlderEvents(
        events.slice(0, split),
        false,
        foldEvents(events.slice(split), EMPTY_TIMELINE),
      );
      expect(calcTurnTiming(stitched.entries[0] as TurnEntry)).toEqual(expected);
    }

    const waiting = foldTurn([env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" })]);
    const { rerender, container } = render(<TurnFooter sessionId="s1" turn={waiting} isLast />);
    expect(container.textContent).not.toContain("TTFT");

    rerender(
      <TurnFooter
        sessionId="s1"
        turn={foldTurn([
          env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
          env(2, 1450, { type: "text_delta", text: "生成中" }),
        ])}
        isLast
      />,
    );
    expect(container.textContent).toContain("TTFT 450ms");
  });

  it("累计 TurnUsage 时只汇总令牌、不拼接逐次推理明细", () => {
    const first = usage(1000, 50, {
      cache_read_tokens: 600,
      inferences: [
        {
          model: "claude-sonnet",
          input_tokens: 1000,
          output_tokens: 50,
          cache_read_tokens: 600,
          cache_creation_tokens: 0,
          stream_ms: 480,
        },
      ],
    });
    const second = usage(2000, 80, {
      cache_read_tokens: 1200,
      cache_creation_tokens: 100,
      inferences: [
        {
          input_tokens: 2000,
          output_tokens: 80,
          cache_read_tokens: 1200,
          cache_creation_tokens: 100,
        },
      ],
    });

    const summed = addUsage(first, second);
    expect(summed).toEqual({
      input_tokens: 3000,
      output_tokens: 130,
      total_tokens: 3130,
      cache_read_tokens: 1800,
      cache_creation_tokens: 100,
    });
    expect("inferences" in summed).toBe(false);

    const timeline = foldEvents(
      [
        env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
        env(2, 1600, finish({ turn_id: "t1", duration_ms: 600, usage: first })),
        env(3, 2000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
        env(4, 2700, finish({ turn_id: "t2", duration_ms: 700, usage: second })),
      ],
      EMPTY_TIMELINE,
    );
    expect(timeline.totalUsage).toEqual(summed);
    expect(timeline.totalUsage.inferences).toBeUndefined();
    const turns = timeline.entries.filter((e): e is TurnEntry => e.kind === "turn");
    expect(turns[0]?.usage?.inferences).toHaveLength(1);
    expect(turns[1]?.usage?.inferences).toHaveLength(1);
  });

  it("展开区按原生上报展示逐次推理，区分实测、估算与未知且缓存不重复累加", () => {
    const steps: TurnInference[] = [
      {
        model: "claude-sonnet-4-5-20250929",
        input_tokens: 10_000,
        output_tokens: 21,
        cache_read_tokens: 6_000,
        cache_creation_tokens: 1_500,
        stream_ms: 1000,
      },
      {
        input_tokens: 500,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        stream_ms: 400,
      },
      {
        model: "claude-haiku-4-5-very-long-custom-bedrock-endpoint-identifier-without-spaces",
        input_tokens: 9_876_543_210,
        output_tokens: 120_000,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        stream_ms: 250,
      },
      {
        model: "claude-opus-4-5",
        input_tokens: 800,
        output_tokens: 30,
        cache_read_tokens: 200,
        cache_creation_tokens: 0,
      },
    ];
    // 整轮总用量故意大于逐次之和（如含原生子代理），验证不篡改轮级汇总
    const turn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1500, { type: "text_delta", text: "abcdefghij".repeat(4) }),
      env(3, 2000, { type: "text_delta", text: "abcdefghij".repeat(4) }),
      env(
        4,
        2200,
        finish({
          duration_ms: 1200,
          usage: usage(25_000, 300, { cache_read_tokens: 8_000, inferences: steps }),
        }),
      ),
    ]);

    const summary = calcTurnInferences(turn);
    expect(summary.capped).toBe(false);
    expect(summary.steps[0]?.tpot).toEqual({
      value: 50,
      estimated: true,
      note: "流式观测估算",
    });
    expect(summary.steps[0]?.tps).toBeCloseTo(20, 4);
    expect(formatInferenceInput(summary.steps[0]!)).toBe("10.0k（含缓存读 6.0k · 写 1.5k）");
    expect(formatInferenceInput(summary.steps[3]!)).toBe("800（含缓存 200）");
    expect(summary.steps[1]?.tpot.value).toBeNull();
    expect(summary.steps[2]?.tpot.value).toBeNull();
    expect(summary.steps[3]?.streamMs).toBeNull();
    expect(summary.steps[3]?.tpot.value).toBeNull();

    const { container } = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    const btn = screen.getByRole("button", { name: /性能明细/ });
    // 默认保持单轮概要，不提前展开逐次推理，且轮级汇总保持整轮值
    expect(btn.textContent).toContain("TTFT 500ms");
    expect(container.textContent).toContain("25.0k 输入（含 8.0k 缓存）· 300 输出");
    expect(screen.queryByRole("list", { name: "逐次推理明细" })).toBeNull();

    fireEvent.click(btn);
    const region = screen.getByRole("region", { name: "本轮性能详情" });
    const items = within(screen.getByRole("list", { name: "逐次推理明细" })).getAllByRole(
      "listitem",
    );
    expect(items).toHaveLength(4);
    expect(items[0]?.textContent).toContain("claude-sonnet-4-5-20250929");
    expect(items[0]?.textContent).toContain("输入 10.0k（含缓存读 6.0k · 写 1.5k）");
    expect(items[0]?.textContent).not.toContain("17.5k");
    expect(items[0]?.textContent).toContain("输出 21");
    expect(items[0]?.textContent).toContain("用时 1.0s");
    expect(items[0]?.textContent).toContain("TPOT ~50ms/tok");
    expect(items[0]?.textContent).toContain("TPS ~20 tok/s");
    expect(items[0]?.textContent).not.toContain("TTFT");
    expect(within(items[0]!).getByText(/TPOT/).getAttribute("title")).toContain("非服务端实测");

    expect(items[1]?.textContent).toContain("未知模型");
    expect(items[1]?.textContent).toContain("TPOT 未知");
    expect(items[1]?.textContent).toContain("TPS 未知");

    expect(items[2]?.textContent).toContain(steps[2]!.model!);
    expect(items[2]?.textContent).toContain("9876.54M");
    expect(items[2]?.textContent).toContain("TPOT 未知");

    expect(items[3]?.textContent).toContain("输入 800（含缓存 200）");
    expect(items[3]?.textContent).toContain("用时 未知");
    expect(items[3]?.textContent).toContain("TPOT 未知");
    expect(region.textContent).toContain("单次 TTFT 未上报，速度为估算，仅含完整推理。");
    expect(region.textContent).not.toContain("$");
  });

  it("无原生边界不凭工具间隔造步，达 64 步上限仅声明展示前 64 步", () => {
    const noBoundary = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1200, { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" }),
      env(3, 1800, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(4, 2100, { type: "text_delta", text: "工具后的回复正文" }),
      env(5, 2200, finish({ duration_ms: 1200, usage: usage(1200, 40, { inferences: [] }) })),
    ]);
    render(<TurnFooter sessionId="s1" turn={noBoundary} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /性能明细/ }));
    expect(screen.queryByRole("list", { name: "逐次推理明细" })).toBeNull();
    expect(screen.getByRole("region", { name: "本轮性能详情" }).textContent).toContain(
      "未上报逐次推理边界",
    );

    cleanup();
    const many: TurnInference[] = Array.from({ length: MAX_TURN_INFERENCES + 2 }, (_, i) => ({
      model: `m-${i + 1}`,
      input_tokens: 100 + i,
      output_tokens: 10,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      stream_ms: 500,
    }));
    const cappedTurn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 2000, finish({ duration_ms: 1000, usage: usage(9000, 640, { inferences: many }) })),
    ]);
    render(<TurnFooter sessionId="s1" turn={cappedTurn} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /性能明细/ }));
    expect(
      within(screen.getByRole("list", { name: "逐次推理明细" })).getAllByRole("listitem"),
    ).toHaveLength(MAX_TURN_INFERENCES);
    expect(screen.getByRole("region", { name: "本轮性能详情" }).textContent).toContain(
      "仅展示前 64 步",
    );
  });
});
