// 对话性能 TTFT / TPS 核心口径与极简单行 TurnFooter / 展开详情交互测试。

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Event, EventEnvelope, TurnInference, TurnUsage } from "../src/protocol";
import { compactDuration } from "../src/lib/format";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { addUsage } from "../src/state/timelineHelpers";
import {
  MAX_TURN_INFERENCES,
  calcTurnInferences,
  calcFinishedTokRate,
  calcTurnTiming,
  formatTtft,
} from "../src/state/timing";
import type { TurnEntry } from "../src/state/types";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import {
  testApprovalEvent,
  testApprovalResolvedEvent,
  testEnvelope,
  testTurnFinished,
} from "./fixtures/domain";

const env = (seq: number, ts: number, event: Event) => testEnvelope(seq, "s1", event, ts);

const finish = (
  over: Partial<Extract<Event, { type: "turn_finished" }>> = {},
): Extract<Event, { type: "turn_finished" }> =>
  testTurnFinished("t1", true, {
    duration_ms: 2000,
    model: "claude-4",
    provider: "claude",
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
  it("compactDuration 输出极简紧凑时长格式", () => {
    expect(compactDuration(0)).toBe("0ms");
    expect(compactDuration(850)).toBe("850ms");
    expect(compactDuration(12_000)).toBe("12s");
    expect(compactDuration(254_000)).toBe("4m14s");
    expect(compactDuration(3_720_000)).toBe("1h02m");
  });

  it("页脚双端统一精简直出耗时、TPS 与令牌/缓存命中率，无冗余桌面文字与多余卡片", () => {
    const chunk = "abcdefghij".repeat(4);
    const turn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1600, { type: "text_delta", text: chunk }),
      env(3, 2100, { type: "text_delta", text: chunk }),
      env(4, 2600, { type: "text_delta", text: chunk }),
      env(5, 3100, { type: "text_delta", text: chunk }),
      env(
        6,
        3200,
        finish({
          duration_ms: 254_000,
          usage: usage(12_000, 40, { cache_read_tokens: 8_000, cache_creation_tokens: 500 }),
        }),
      ),
    ]);

    const s = calcTurnTiming(turn);
    expect(s.ttft).toEqual({ value: 600, estimated: false });

    const { container } = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    const strip = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(strip.textContent).toContain("4m14s");
    // 展示紧凑相对时间符号，完整相对与绝对时间保留于 aria-label，双端统一无冗余文字前缀
    expect(strip.textContent).toMatch(/(<1m|\d+(m|h|d|mo))/);
    const timeEl = container.querySelector("[data-turn-time]");
    expect(timeEl?.getAttribute("aria-label")).toMatch(/(刚刚|\d+\s*(分钟|小时|天)前|昨天)/);
    expect(strip.textContent).not.toContain("claude-4");
    expect(strip.textContent).toContain("首字 600ms");
    expect(strip.textContent).not.toContain("写 500");
    expect(strip.textContent).toContain("↑12.0k");
    expect(strip.textContent).toContain("↓40");
    expect(strip.textContent).toContain("67%");
    expect(container.querySelector('[title="输入 12.0k"]')).not.toBeNull();
    expect(container.querySelector('[title="输出 40"]')).not.toBeNull();
    expect(container.querySelector('[title="缓存：读 8.0k · 写 500"]')).not.toBeNull();
    expect(strip.textContent).not.toContain("输入");
    expect(strip.textContent).not.toContain("输出");
    expect(strip.textContent).not.toContain("缓存");
    expect(strip.textContent).not.toContain("完成于");
    expect(strip.textContent).not.toContain("用时");
    expect(strip.textContent).not.toContain("TPOT");
    expect(strip.textContent).not.toContain("首正文观测");
    expect(strip.textContent).not.toContain("流式区间");
    expect(strip.textContent).not.toContain("事件流观测口径");
    expect(strip.textContent).not.toContain("非服务端实测");
    expect(strip.textContent).not.toContain("$");
    // 无逐次推理步数时，不出现任何多余展开按钮或表格
    expect(screen.queryByRole("button", { name: /逐次推理明细/ })).toBeNull();
    expect(screen.queryByRole("table", { name: "逐次推理明细" })).toBeNull();

    // 已停止与失败态展示极简摘要，无啰嗦文案
    cleanup();
    const stopped = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t-stop", kind: "chat" }),
      env(
        2,
        13_000,
        finish({ turn_id: "t-stop", ok: false, interrupted: true, duration_ms: 12_000 }),
      ),
    ]);
    const stopView = render(<TurnFooter sessionId="s1" turn={stopped} isLast />);
    const stopParts = Array.from(
      stopView.container.querySelector("[data-turn-time]")?.children ?? [],
    ).map((el) => el.textContent);
    expect(stopParts.slice(-2)).toEqual(["已停止", "12s"]);
    expect(stopView.container.textContent).not.toContain("·");
    expect(stopView.container.textContent).not.toContain("用时");

    cleanup();
    const failed = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t-err", kind: "chat" }),
      env(
        2,
        13_000,
        finish({
          turn_id: "t-err",
          ok: false,
          error: { code: "unknown", detail: "boom" },
          duration_ms: 12_000,
        }),
      ),
    ]);
    const errView = render(<TurnFooter sessionId="s1" turn={failed} isLast />);
    const errParts = Array.from(
      errView.container.querySelector("[data-turn-time]")?.children ?? [],
    ).map((el) => el.textContent);
    expect(errParts.slice(-2)).toEqual(["失败", "12s"]);
    expect(errView.container.textContent).not.toContain("·");
    expect(errView.container.textContent).not.toContain("用时");

    // 思考切换正文不拆分独立请求，TTFT 仍按首思考计算
    const thinkTurn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1350, { type: "thinking_delta", text: "先分析问题并规划步骤" }),
      env(3, 1850, { type: "text_delta", text: "再输出最终正文结论说明" }),
      env(4, 1900, finish({ duration_ms: 900, usage: usage(500, 20) })),
    ]);
    expect(calcTurnTiming(thinkTurn).ttft).toEqual({
      value: 350,
      estimated: false,
    });
  });

  it("首字时间有数据时紧凑显示，无首字输出时整项不渲染", () => {
    const chunk = "abcdefghij".repeat(4);
    const withFirst = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1600, { type: "text_delta", text: chunk }),
      env(3, 2100, { type: "text_delta", text: chunk }),
      env(4, 2600, finish({ duration_ms: 2000, usage: usage(100, 40) })),
    ]);
    expect(calcTurnTiming(withFirst).ttft.value).toBe(600);

    const shown = render(<TurnFooter sessionId="s1" turn={withFirst} isLast />);
    const strip = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(strip.textContent).toContain("首字 600ms");
    expect(shown.container.querySelector('[title="首字时间 600ms"]')).not.toBeNull();
    cleanup();

    const noOutput = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 3000, finish({ turn_id: "t2", duration_ms: 2000, usage: usage(100, 40) })),
    ]);
    expect(calcTurnTiming(noOutput).ttft.value).toBeNull();
    const hidden = render(<TurnFooter sessionId="s1" turn={noOutput} isLast />);
    const bare = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(bare.textContent).not.toContain("首字");
    expect(hidden.container.querySelector("[data-fit='ttft']")).toBeNull();
  });

  it("单行放不下时按优先级隐藏指标，时间与步数按钮始终保留", () => {
    const chunk = "abcdefghij".repeat(4);
    const turn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1600, { type: "text_delta", text: chunk }),
      env(3, 2100, { type: "text_delta", text: chunk }),
      env(4, 2600, finish({ duration_ms: 2000, usage: usage(100, 40, { cache_read_tokens: 50 }) })),
    ]);
    // 模拟布局：条带宽 W，子项按 DOM 顺序从左到右排列，每个可见项宽 40px，越过 W 即溢出。
    const widthOf = (el: HTMLElement) => (el.hidden ? 0 : 40);
    let stripWidth = 10_000;
    const spy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const parent = this.parentElement;
        if (this.getAttribute("role") === "group") return { right: stripWidth } as DOMRect;
        const siblings = Array.from(parent?.children ?? []) as HTMLElement[];
        const before = siblings
          .slice(0, siblings.indexOf(this))
          .reduce((sum, el) => sum + widthOf(el), 0);
        return { right: before + widthOf(this) } as DOMRect;
      });
    try {
      // 条带只够放时间与速度（各 40px，共 80px）：输入、输出、缓存、首字依次隐藏，速度保留。
      stripWidth = 90;
      const { container } = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
      const hiddenOf = (key: string) =>
        container.querySelector<HTMLElement>(`[data-fit="${key}"]`)?.hidden;
      expect(hiddenOf("speed")).toBe(false);
      expect(hiddenOf("ttft")).toBe(true);
      expect(hiddenOf("input")).toBe(true);
      expect(hiddenOf("output")).toBe(true);
      expect(hiddenOf("cache")).toBe(true);
      expect(container.querySelector("[data-turn-time]")).not.toBeNull();
      cleanup();

      // 宽度充足：全部显示。
      stripWidth = 10_000;
      const wide = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
      for (const key of ["cache", "input", "output", "ttft", "speed"]) {
        expect(wide.container.querySelector<HTMLElement>(`[data-fit="${key}"]`)?.hidden).toBe(
          false,
        );
      }
    } finally {
      spy.mockRestore();
    }
  });

  it("首步先调工具时 TTFT 不跨推理轮次强算，单步整轮 TPS 正确扣除首步 TTFT", () => {
    const turn = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1500, { type: "tool_started", call_id: "c1", name: "bash", input_summary: "test" }),
      env(
        3,
        1600,
        testApprovalEvent("ap1", "s1", { tool_name: "bash", summary: "test", created_at: 1600 }),
      ),
      env(4, 31_600, testApprovalResolvedEvent("ap1")),
      env(5, 32_600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(6, 33_100, { type: "text_delta", text: "第一段简短输出内容" }),
      env(7, 33_600, { type: "text_delta", text: "第二段简短输出内容用于估算" }),
      env(8, 33_700, finish({ duration_ms: 2700, wait_ms: 30_000, usage: usage(20_000, 7000) })),
    ]);
    const s = calcTurnTiming(turn);
    // 首步先调用工具时后续文本属第 2+ 轮推理，不得把多轮等待拼成虚假 TTFT
    expect(s.ttft.value).toBeNull();
    expect(formatTtft(s.ttft)).toBe("未知");

    const unclosed = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(2, 1300, { type: "tool_started", call_id: "c2", name: "bash", input_summary: "ls" }),
      env(3, 2500, { type: "text_delta", text: "中途输出" }),
      env(4, 2600, finish({ turn_id: "t2", duration_ms: 1600 })),
    ]);
    expect(calcTurnTiming(unclosed).ttft.value).toBeNull();

    // 单步无前置工具：2s 总耗时含 1s 首字等待，输出 100 tok => 纯解码 1s => 100t/s，免点击直接可见
    const singleStep = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t3", kind: "chat" }),
      env(2, 2000, { type: "text_delta", text: "首段回复" }),
      env(3, 3000, { type: "text_delta", text: "尾段回复" }),
      env(4, 3000, finish({ turn_id: "t3", duration_ms: 2000, usage: usage(1000, 100) })),
    ]);
    expect(calcTurnTiming(singleStep).ttft).toMatchObject({ value: 1000, estimated: false });
    const { container } = render(<TurnFooter sessionId="s1" turn={singleStep} isLast />);
    expect(container.textContent).toContain("100t/s");

    // 原生逐次推理完整含 stream_ms 时，整轮 TPS 直接汇总各步纯解码耗时（剔除所有步 prefill 与工具）
    cleanup();
    const claudeMulti = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t4", kind: "chat" }),
      env(2, 4000, { type: "tool_started", call_id: "c4", name: "read", input_summary: "a.rs" }),
      env(3, 6000, { type: "tool_finished", call_id: "c4", ok: true, output_summary: "ok" }),
      env(4, 9000, { type: "text_delta", text: "完整回答内容" }),
      env(
        5,
        11_000,
        finish({
          turn_id: "t4",
          duration_ms: 10_000,
          usage: usage(5000, 150, {
            inferences: [
              {
                model: "claude-sonnet-4-5",
                input_tokens: 2000,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                stream_ms: 1000,
              },
              {
                model: "claude-sonnet-4-5",
                input_tokens: 3000,
                output_tokens: 100,
                cache_read_tokens: 1500,
                cache_creation_tokens: 0,
                stream_ms: 2000,
              },
            ],
          }),
        }),
      ),
    ]);
    const multiView = render(<TurnFooter sessionId="s1" turn={claudeMulti} isLast />);
    expect(multiView.container.textContent).toContain("50t/s");
  });

  it("处理空输出、控制前缀与单块缓冲", () => {
    const empty = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
        env(2, 1400, { type: "text_delta", text: " \n" }),
        env(3, 1800, finish({ duration_ms: 800 })),
      ]),
    );
    expect(empty.ttft.value).toBeNull();

    const ctrl = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t2", kind: "chat" }),
        env(2, 1200, { type: "text_delta", text: '::browser-complete{title="doc' }),
        env(3, 1400, { type: "text_delta", text: '"}\n' }),
        env(4, 1750, { type: "text_delta", text: "真正可见正文" }),
        env(5, 2250, { type: "text_delta", text: "继续流式输出" }),
        env(6, 2300, finish({ turn_id: "t2", duration_ms: 1300 })),
      ]),
    );
    expect(ctrl.ttft).toMatchObject({ value: 750, estimated: false });

    const single = calcTurnTiming(
      foldTurn([
        env(1, 1000, { type: "turn_started", turn_id: "t3", kind: "chat" }),
        env(2, 2980, { type: "text_delta", text: "一次性返回正文" }),
        env(3, 3000, finish({ turn_id: "t3", duration_ms: 2000, usage: usage(100, 30) })),
      ]),
    );
    expect(single.ttft.estimated).toBe(true);
  });

  it("处理缺起点断线补回、重复回放、任意切页缝合与进行中 TTFT 展示", () => {
    const partial = calcTurnTiming(
      foldTurn([
        env(10, 5000, { type: "text_delta", text: "补回前半段内容" }),
        env(11, 5500, { type: "text_delta", text: "补回后半段足够长的流式文本" }),
        env(12, 5600, finish({ duration_ms: 2000, usage: usage(1000, 200) })),
      ]),
    );
    expect(partial.ttft.value).toBeNull();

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
    expect(container.textContent).not.toContain("TTFT");
    expect(container.textContent).toMatch(/\d+(s|m\d{2}s|h\d{2}m|y\+)/);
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

  it("展开区以紧凑表格展示逐次推理（无 TPOT、无废话、缓存不重复累加）", () => {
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
    expect(summary.steps[0]?.tps).toBeCloseTo(21, 4);
    expect(summary.steps[1]?.tps).toBeNull();
    expect(summary.steps[2]?.tps).toBeNull();
    expect(summary.steps[3]?.streamMs).toBeNull();

    render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    const strip = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(strip.textContent).toContain("1s");
    // 核心 TPS 免点击直出，逐次推理表格默认折叠按需展开。
    expect(strip.textContent).toContain("429t/s");
    expect(screen.queryByRole("table", { name: "逐次推理明细" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /逐次推理明细/ }));
    const region = screen.getByRole("region", { name: "逐次推理" });
    const table = screen.getByRole("table", { name: "逐次推理明细" });
    const rows = within(table).getAllByRole("row").slice(1);
    expect(rows).toHaveLength(4);
    expect(table.textContent).not.toContain("TPOT");
    expect(rows[0]?.textContent).toContain("claude-sonnet-4-5-20250929");
    expect(rows[0]?.textContent).toContain("10.0k");
    expect(rows[0]?.textContent).toContain("缓 6.0k · 写 1.5k");
    expect(rows[0]?.textContent).not.toContain("17.5k");
    expect(rows[0]?.textContent).toContain("21");
    expect(rows[0]?.textContent).toContain("1.0s");
    expect(rows[0]?.textContent).toContain("21t/s");
    expect(rows[0]?.textContent).not.toContain("~21t/s");

    expect(rows[1]?.textContent).toContain("—");
    expect(rows[2]?.textContent).toContain(steps[2]!.model!);
    expect(rows[2]?.textContent).toContain("9876.54M");
    expect(rows[3]?.textContent).toContain("800");
    expect(rows[3]?.textContent).toContain("缓 200");
    expect(region.textContent).not.toContain("单次 TTFT");
    expect(region.textContent).not.toContain("非服务端实测");
    expect(region.textContent).not.toContain("$");

    // 单步原生推理时，整轮 TPS 与逐次明细 TPS 公式完全一致且均不带 ~ 估算前缀
    cleanup();
    const singleNative = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t-single-native", kind: "chat" }),
      env(
        2,
        2500,
        finish({
          turn_id: "t-single-native",
          duration_ms: 1500,
          usage: usage(1000, 42, {
            inferences: [
              {
                model: "claude-sonnet-4-5",
                input_tokens: 1000,
                output_tokens: 42,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                stream_ms: 1000,
              },
            ],
          }),
        }),
      ),
    ]);
    render(<TurnFooter sessionId="s1" turn={singleNative} isLast />);
    const singleStrip = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(singleStrip.textContent).toContain("42t/s");
    expect(singleStrip.textContent).not.toContain("~42t/s");
    fireEvent.click(screen.getByRole("button", { name: /逐次推理明细/ }));
    const singleTable = screen.getByRole("table", { name: "逐次推理明细" });
    expect(singleTable.textContent).toContain("42t/s");
    expect(singleTable.textContent).not.toContain("~42t/s");
  });

  it("无原生推理边界时不渲染推理区块也不写解释句；达 64 步上限仅标「前 64 步」", () => {
    const noBoundary = foldTurn([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1200, { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" }),
      env(3, 1800, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(4, 2100, { type: "text_delta", text: "工具后的回复正文" }),
      env(5, 2200, finish({ duration_ms: 1200, usage: usage(1200, 40, { inferences: [] }) })),
    ]);
    render(<TurnFooter sessionId="s1" turn={noBoundary} isLast />);
    expect(screen.queryByRole("button", { name: /逐次推理明细/ })).toBeNull();
    expect(screen.queryByRole("table", { name: "逐次推理明细" })).toBeNull();
    const strip = screen.getByRole("group", { name: "本轮性能摘要" });
    expect(strip.textContent).not.toContain("事件流观测口径");
    expect(strip.textContent).not.toContain("未上报逐次推理边界");
    expect(strip.textContent).not.toContain("TPOT");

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
      env(
        2,
        2000,
        finish({ turn_id: "t2", duration_ms: 1000, usage: usage(9000, 640, { inferences: many }) }),
      ),
    ]);
    const longTurn = {
      ...cappedTurn,
      usage: {
        ...usage(9000, 2000),
        inferences: many.slice(0, MAX_TURN_INFERENCES),
        inference_totals: { steps: 65, output_tokens: 1650, stream_ms: 42000 },
      },
    };
    expect(calcFinishedTokRate(longTurn)?.rate).toBeCloseTo(1650 / 42);
    expect(calcTurnInferences(longTurn)).toMatchObject({ total: 65, capped: true });
    const exact = usage(9000, 640, { inferences: many.slice(0, MAX_TURN_INFERENCES) });
    expect(calcTurnInferences({ ...cappedTurn, usage: exact }).capped).toBe(false);
    render(<TurnFooter sessionId="s1" turn={cappedTurn} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /逐次推理明细/ }));
    expect(
      within(screen.getByRole("table", { name: "逐次推理明细" }))
        .getAllByRole("row")
        .slice(1),
    ).toHaveLength(MAX_TURN_INFERENCES);
    expect(screen.getByRole("region", { name: "逐次推理" }).textContent).toContain("前 64 步");
  });
});

it("同一批连续吐字只修改私有数组，滚动时间窗和逐条消费等价", () => {
  const base = foldEvents([
    env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
    env(2, 1200, { type: "text_delta", text: "首字" }),
  ]);
  const original = base.entries[0];
  if (original?.kind !== "turn") throw new Error("缺少回合");
  Object.freeze(original.parts);
  Object.freeze(original.streamSamples);
  const deltas = Array.from({ length: 120 }, (_, i) =>
    env(i + 3, 1250 + i * 45, { type: i % 2 ? "text_delta" : "thinking_delta", text: "片段🚀" }),
  );
  const batch = foldEvents(deltas, base);
  const sequential = deltas.reduce((tl, item) => foldEvents([item], tl), base);
  expect(batch).toEqual(sequential);
  expect(original.parts).toMatchObject([{ text: "首字" }]);
  expect(original.streamSamples).toHaveLength(1);
  const turn = batch.entries[0];
  if (turn?.kind !== "turn") throw new Error("缺少增量回合");
  expect(turn.parts).not.toBe(original.parts);
  expect(turn.streamSamples).not.toBe(original.streamSamples);
  expect(turn.timing?.streamChunks).toBe(121);
});
