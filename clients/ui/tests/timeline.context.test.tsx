// 时间线跨页缝合、上下文长度变化序列与曲线图组件测试。

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ContextChart } from "../src/components/ContextChart";
import { ToolCard } from "../src/components/ToolCard";
import type { Event, EventEnvelope, Session } from "../src/protocol";
import { useMesh } from "../src/state/store";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  seedSessionStats,
} from "../src/state/timeline";
import { calcFinishedTokRate, calcLiveTokRate, calcTurnLlmMs } from "../src/state/timelineHelpers";
import { calcTurnTiming } from "../src/state/timing";
import type { TurnEntry } from "../src/state/types";
import { TopBar } from "../src/views/chat/TopBar";

function env(seq: number, event: Event, ts = 1_700_000_000_000 + seq * 60_000): EventEnvelope {
  return { seq, ts, session_id: "s1", event };
}

afterEach(cleanup);

describe("timeline contextHistory & cross-page stitching", () => {
  it("记录上下文变化、去重连续平稳点并保留明确的压缩标记", () => {
    const events: EventEnvelope[] = [
      env(1, { type: "context_updated", used: 40_000, limit: 1_000_000 }),
      env(2, { type: "context_updated", used: 40_000, limit: 1_000_000 }),
      env(3, { type: "context_updated", used: 180_000, limit: 1_000_000 }),
      env(4, { type: "context_updated", used: 260_000, limit: 1_000_000 }),
      // 只有驱动确认的压缩才产生标记。
      env(5, { type: "context_updated", used: 72_000, limit: 1_000_000, reset: "compact" }),
      env(6, { type: "context_updated", used: 95_000, limit: 1_000_000 }),
    ];
    const tl = foldEvents(events, EMPTY_TIMELINE);
    expect(tl.contextHistory).toHaveLength(5);
    expect(tl.contextHistory.map((p) => p.used)).toEqual([
      40_000, 180_000, 260_000, 72_000, 95_000,
    ]);
    expect(tl.contextHistory[3]?.reset).toBe("compact");
    expect(tl.contextHistory[4]?.reset).toBeUndefined();
  });

  it("跨页翻页时无缝缝合被切分的同一回合与上下文曲线接缝", () => {
    const olderPage: EventEnvelope[] = [
      env(1, { type: "user_message", text: "帮我重构", images: [] }),
      env(2, { type: "turn_started", turn_id: "t1", kind: "chat" }),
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
    expect(stitched.contextHistory[1]?.reset).toBeUndefined();
    expect(stitched.contextCompactions).toBe(0);
  });

  it("ContextChart 正确展示峰值、压缩次数与点击切点读数", () => {
    const points = [
      { seq: 1, ts: 1_700_000_000_000, used: 50_000, limit: 1_000_000 },
      { seq: 2, ts: 1_700_000_060_000, used: 260_000, limit: 1_000_000 },
      { seq: 3, ts: 1_700_000_120_000, used: 72_000, limit: 1_000_000, reset: "compact" as const },
    ];
    const { container } = render(<ContextChart points={points} peak={260_000} compactions={1} />);

    expect(screen.getByText("上下文变化")).toBeTruthy();
    expect(screen.getByText("峰值 260k")).toBeTruthy();
    expect(screen.getByText("压缩 1 次")).toBeTruthy();
    expect(screen.getByText("压缩完成")).toBeTruthy();

    const hits = container.querySelectorAll("rect");
    expect(hits.length).toBe(3);
    fireEvent.click(hits[1]!);
    expect(screen.getByText("260k · 26%")).toBeTruthy();
  });

  it("按采样顺序均匀绘图，不因跨天休眠挤扁近期波动，且线程边界断开曲线无虚构零水位", () => {
    const points = [
      { seq: 1, ts: 1000, used: 12_000, limit: 200_000 },
      { seq: 2, ts: 2000, used: 22_000, limit: 200_000 },
      { seq: 3, ts: 3000, used: 0, limit: 0, measured: false, reset: "switch" as const },
      { seq: 4, ts: 90_000_000, used: 20_000, limit: 950_000 },
      { seq: 5, ts: 90_001_000, used: 35_000, limit: 950_000 },
    ];
    const { container } = render(<ContextChart points={points} peak={35_000} compactions={0} />);
    expect(container.querySelectorAll("path")).toHaveLength(4);
    const hits = container.querySelectorAll("rect");
    // 5 个点在 280px 画布中均匀分布，不因 25 小时时间跨度把前 3 点挤在最左侧。
    const x2 = Number(hits[2]?.getAttribute("x"));
    const x3 = Number(hits[3]?.getAttribute("x"));
    expect(x2).toBeGreaterThan(80);
    expect(x2).toBeLessThan(150);
    expect(x3 - x2).toBeGreaterThan(40);
    expect(x3 - x2).toBeLessThan(90);
    fireEvent.click(hits[2]!);
    expect(screen.getByText("线程切换")).toBeTruthy();
    expect(screen.getByText("—")).toBeTruthy();
  });

  it("采样达到上限时仍按全部明确事件保留峰值和压缩次数", () => {
    const events = Array.from({ length: 260 }, (_, i) =>
      env(i + 1, {
        type: "context_updated",
        used: i === 10 ? 700_000 : i + 1000,
        limit: 950_000,
        ...(i === 20 || i === 200 ? { reset: "compact" as const } : {}),
      }),
    );
    const timeline = foldEvents(events);
    expect(timeline.contextHistory).toHaveLength(200);
    expect(timeline.contextHistory.some((p) => p.used === 700_000)).toBe(false);
    expect(timeline.contextPeak).toBe(700_000);
    expect(timeline.contextCompactions).toBe(2);
  });

  it("Hub 权威 SessionStats 初始化后，向上翻页不重复计数，仅对后续新事件增量叠加", () => {
    const page2: EventEnvelope[] = [
      env(10, { type: "user_message", text: "最新一轮", images: [] }),
      env(11, { type: "turn_started", turn_id: "t5", kind: "chat" }),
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
      env(2, { type: "turn_started", turn_id: "t1", kind: "chat" }),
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

  it("tok/s 速率按扣除工具执行后的真实模型耗时同口径计算，不因 genMs 偏短或单块突推虚高", () => {
    const baseTurn: TurnEntry = {
      kind: "turn",
      key: "t1",
      ts: 1_000_000,
      parts: [
        // 工具 1 含 30s 人工审批等待（服务端 durationMs 已扣除该等待，不能二次扣除）
        {
          kind: "tool",
          id: "tool-1",
          name: "run",
          input: "cargo test",
          output: "ok",
          ok: true,
          startedAt: 1_010_000,
          durationMs: 35_000,
        },
        {
          kind: "approval",
          id: "ap-1",
          ts: 1_011_000,
          tool: "run",
          command: "cargo test",
          reason: null,
          decision: "allow",
          by: "human",
          resolvedAt: 1_041_000,
          cancelled: false,
        },
        // 并行工具 2 与工具 1 重叠 2s，只额外贡献 5s 执行时间
        {
          kind: "tool",
          id: "tool-2",
          name: "read",
          input: "a.rs",
          output: "ok",
          ok: true,
          startedAt: 1_043_000,
          durationMs: 7_000,
        },
      ],
      state: "done",
      error: null,
      finishedAt: 1_140_000,
      durationMs: 110_000,
      waitMs: 30_000,
      provider: "agy",
      model: "gemini-4-neon",
      usage: {
        input_tokens: 50_000,
        output_tokens: 7_000,
        total_tokens: 57_000,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
      },
      retry: null,
      compactFrom: null,
      // 模拟最后只流式吐了 0.5s 正文：旧算法会算出 7000/0.5 = 14000 tok/s
      genMs: 500,
      genEstTokens: 50,
      lastStreamAt: null,
      streamSamples: [],
    };
    // 工具总区间 [1010s, 1050s]=40s，减与审批重叠的 30s => 纯工具执行 10s => 模型耗时 100s => 70 tok/s
    expect(calcTurnLlmMs(baseTurn)).toBe(100_000);
    const finished = calcFinishedTokRate(baseTurn);
    expect(finished?.estimated).toBe(false);
    expect(finished?.rate).toBeCloseTo(70, 1);

    // 实时流式速率：仅单块大段推送不显示虚高速率；多块流式剔除起点突推后准确计算
    const burstOnly: TurnEntry = {
      ...baseTurn,
      state: "live",
      streamSamples: [{ ts: 2_000_000, tokens: 1500 }],
    };
    expect(calcLiveTokRate(burstOnly, 2_000_100)).toBeNull();

    const steadyStream: TurnEntry = {
      ...baseTurn,
      state: "live",
      streamSamples: [
        { ts: 2_000_000, tokens: 800 },
        { ts: 2_000_500, tokens: 40 },
        { ts: 2_001_000, tokens: 40 },
      ],
    };
    expect(calcLiveTokRate(steadyStream, 2_001_000)).toBeCloseTo(80, 1);
  });

  it("tool_finished 回填启动时为空的搜索词，且 ToolCard 正确剥离双引号外壳与展示运行占位", () => {
    const timeline = foldEvents(
      [
        env(1, { type: "turn_started", turn_id: "t1", kind: "chat" }),
        env(2, { type: "tool_started", call_id: "ws-1", name: "search", input_summary: "" }),
        env(3, {
          type: "tool_finished",
          call_id: "ws-1",
          ok: true,
          output_summary: "Rust Tokio Select",
          input_summary: "rust tokio channel select",
        }),
      ],
      EMPTY_TIMELINE,
    );
    const turn = timeline.entries[0];
    expect(turn?.kind).toBe("turn");
    if (turn?.kind === "turn") {
      const part = turn.parts[0];
      expect(part?.kind).toBe("tool");
      if (part?.kind === "tool") {
        expect(part.input).toBe("rust tokio channel select");
        expect(part.output).toBe("Rust Tokio Select");
      }
    }

    const { rerender } = render(
      <ToolCard
        name="shell"
        input={`/bin/zsh -lc "git show 1a2b3c4d5e:src/ops.py | sed -n '1,120p'"`}
        output="ok"
        ok={true}
        duration="0.1s"
      />,
    );
    expect(screen.getByText("git show 1a2b3c4d5e:src/ops.py | sed -n '1,120p'")).toBeTruthy();

    rerender(<ToolCard name="search" input="" output={null} ok={null} duration={null} />);
    expect(screen.getByText("执行中…")).toBeTruthy();
  });

  it("跨页缝合连续流式输出时补齐接缝耗时并恢复 TTFT", () => {
    const olderPage: EventEnvelope[] = [
      env(1, { type: "turn_started", turn_id: "t9", kind: "chat" }, 10_000),
      env(2, { type: "text_delta", text: "前半页第一段流式输出内容" }, 10_600),
    ];
    const newerPage: EventEnvelope[] = [
      env(3, { type: "text_delta", text: "后半页第二段流式输出内容" }, 11_100),
      env(
        4,
        {
          type: "turn_finished",
          turn_id: "t9",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 1200,
          wait_ms: 0,
          model: "claude-4",
          provider: "claude",
          usage: null,
        },
        11_200,
      ),
    ];
    const current = foldEvents(newerPage, EMPTY_TIMELINE);
    const partialTurn = current.entries[0];
    expect(partialTurn?.kind).toBe("turn");
    if (partialTurn?.kind === "turn") {
      expect(calcTurnTiming(partialTurn).ttft.value).toBeNull();
    }

    const stitched = prependOlderEvents(olderPage, false, current);
    const mergedTurn = stitched.entries[0];
    expect(mergedTurn?.kind).toBe("turn");
    if (mergedTurn?.kind === "turn") {
      const timing = calcTurnTiming(mergedTurn);
      expect(mergedTurn.genMs).toBe(500);
      expect(timing.ttft).toEqual({ value: 600, estimated: false });
    }
  });

  it("TopBar 合并额度与上下文为单一入口胶囊，展开统一呈现「上下文与会话」与「官方额度」", () => {
    const mkSession = (over: Partial<Session>): Session => ({
      id: "s-top",
      title: "开发中",
      provider: "agy",
      model: "gemini-4-neon",
      cwd: "/Users/me/proj",
      status: "idle",
      permission: "ask",
      effort: null,
      fast: false,
      thinking: false,
      context_tier: null,
      context_used: 126_500,
      context_limit: 1_000_000,
      parent_id: null,
      external_id: null,
      unread: false,
      pinned_at: null,
      created_at: Date.now() - 60_000,
      updated_at: Date.now(),
      archived: false,
      process_alive: false,
      ...over,
    });
    const future = Date.now() + 2 * 3_600_000;
    const mkBucket = (label: string, remaining_percent: number, scope?: string) => ({
      label,
      ...(scope ? { scope } : {}),
      remaining_percent,
      resets_at: future,
    });
    const geminiSession = mkSession({});
    const claudeOnAgy = mkSession({ id: "s-claude", model: "claude-opus-5-5" });
    useMesh.setState({
      sessions: [geminiSession, claudeOnAgy],
      activeId: geminiSession.id,
      mode: "chat",
      quotas: [
        {
          provider: "codex",
          logged_in: true,
          plan_label: "Plus",
          buckets: [mkBucket("5 小时", 78), mkBucket("7 天", 36)],
        },
        {
          provider: "claude",
          logged_in: false,
          plan_label: null,
          buckets: [],
        },
        {
          provider: "agy",
          logged_in: true,
          plan_label: "Antigravity",
          buckets: [
            mkBucket("Gemini · 5 小时", 84, "gemini"),
            mkBucket("Claude / GPT · 5 小时", 0, "claude_gpt"),
          ],
        },
      ],
    });

    const view = render(
      <TopBar session={geminiSession} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    // 顶栏不再出现独立的额度胶囊文字
    expect(view.container.textContent).not.toContain("Gemini84%");
    expect(view.container.textContent).not.toContain("额度");
    const entryBtn = screen.getByRole("button", { name: /会话与额度/ });
    expect(entryBtn.textContent).toContain("126.5k / 1M");

    // 点击单一入口展开弹层，包含「上下文与会话」与「官方额度」两区
    fireEvent.click(entryBtn);
    const ctxSection = screen.getByRole("region", { name: "上下文与会话" });
    expect(ctxSection.textContent).toContain("126.5k / 1M");
    const quotaSection = screen.getByRole("region", { name: "官方额度" });
    expect(quotaSection.textContent).toContain("Antigravity");
    expect(quotaSection.textContent).toContain("剩余 84%");
    expect(quotaSection.textContent).toContain("Codex");
    expect(quotaSection.textContent).toContain("剩余 36%");
    // 未登录的非当前厂商不挤占弹层空间
    expect(quotaSection.textContent).not.toContain("Claude Code");

    fireEvent.click(within(quotaSection).getByRole("button", { name: "查看官方额度" }));
    expect(useMesh.getState().mode).toBe("settings");
    expect(useMesh.getState().settingsPage).toBe("usage");
    view.unmount();

    // 当前模型额度用尽但其他可用时：仍保持单一胶囊，用提示与警示点标识
    const depletedView = render(
      <TopBar session={claudeOnAgy} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const depletedBtn = screen.getByRole("button", { name: /会话与额度/ });
    expect(depletedBtn.getAttribute("title")).toContain("已用尽 · 其他可用");
    expect(depletedBtn.textContent).toContain("126.5k / 1M");
    expect(depletedView.container.textContent).not.toContain("当前0%");
    depletedView.unmount();
  });
});
