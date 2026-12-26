// Markdown 响应式宽表与对话隔离时钟回归测试：验证宽表横滑提示、时间边界精准跳变与 Flow 零重绘。

import { createRef } from "react";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Markdown } from "../src/components/Markdown";
import * as format from "../src/lib/format";
import {
  dayLabel,
  nextDayLabelDelayMs,
  nextRelAgoDelayMs,
  nextRelCompactDelayMs,
  relAgo,
  relCompact,
} from "../src/lib/format";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import * as timelineHelpers from "../src/state/timelineHelpers";
import type { TurnEntry } from "../src/state/types";
import { Flow } from "../src/views/chat/Flow";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { makeSession } from "../src/bridge/mockData";
import { testEnvelope, testTurnFinished } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("Markdown 宽表结构与横滑边缘提示", () => {
  it("渲染带外框容器的 GFM 表格并在溢出横滑时切换左右边缘提示", () => {
    const md = [
      "| 组件 | P50 | P95 | QPS | 内存 |",
      "| :--- | ---: | ---: | ---: | ---: |",
      "| 网关路由：16 并发 `HTTP/2` 池 | 12.4ms | 18.9ms | 24,000 | 128MB |",
      "| 单节点汇总 | 42.1ms | 58.4ms | 64,000 | 512MB |",
    ].join("\n");

    const { container } = render(<Markdown text={md} />);
    const table = container.querySelector("table");
    expect(table).not.toBeNull();
    const wrap = table!.parentElement as HTMLDivElement;
    const frame = wrap.parentElement as HTMLDivElement;

    // 模拟窄屏宽表横向溢出：初始右侧可滑，左滑到底后仅左侧可滑。
    let scrollLeft = 0;
    Object.defineProperty(wrap, "clientWidth", { configurable: true, get: () => 358 });
    Object.defineProperty(wrap, "scrollWidth", { configurable: true, get: () => 560 });
    Object.defineProperty(wrap, "scrollLeft", {
      configurable: true,
      get: () => scrollLeft,
      set: (v: number) => {
        scrollLeft = v;
      },
    });

    fireEvent.scroll(wrap);
    expect(frame.dataset.scrollLeft).toBeUndefined();
    expect(frame.dataset.scrollRight).toBe("true");

    scrollLeft = 100;
    fireEvent.scroll(wrap);
    expect(frame.dataset.scrollLeft).toBe("true");
    expect(frame.dataset.scrollRight).toBe("true");

    scrollLeft = 202;
    fireEvent.scroll(wrap);
    expect(frame.dataset.scrollLeft).toBe("true");
    expect(frame.dataset.scrollRight).toBeUndefined();

    // 保留 GFM 列对齐属性与表内行内代码
    const headers = Array.from(container.querySelectorAll("th"));
    expect(headers.map((h) => h.textContent)).toEqual(["组件", "P50", "P95", "QPS", "内存"]);
    expect(container.querySelector("td code")?.textContent).toBe("HTTP/2");
  });

  it("支持 GFM 任务清单复选框与多段落引用渲染", () => {
    const md = [
      "- [x] 补齐网格分界线",
      "- [ ] 核查窄屏首列宽度",
      "",
      "> 第一段说明",
      ">",
      "> 第二段补充",
    ].join("\n");

    const { container } = render(<Markdown text={md} />);
    const checks = container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(checks).toHaveLength(2);
    expect(checks[0]?.checked).toBe(true);
    expect(checks[1]?.checked).toBe(false);
    expect(container.querySelectorAll("blockquote p")).toHaveLength(2);
  });
});

describe("相对时间精准调度与会话流零重绘隔离", () => {
  it("nextRelAgoDelayMs 与 nextDayLabelDelayMs 精确命中下一次文案跳变边界", () => {
    const base = new Date(2026, 5, 10, 12, 0, 0).getTime();

    // 刚刚 -> 1 分钟前 -> 2 分钟前 -> 1 小时前 -> 2 小时前 -> 昨天 -> 2 天前
    const checkpoints = [
      0,
      45_000,
      90_000,
      3_570_000,
      3_600_000,
      4 * 3_600_000,
      86_400_000,
      172_800_000,
    ];
    for (const offset of checkpoints) {
      const now = base + offset;
      const before = relAgo(base, now);
      const delay = nextRelAgoDelayMs(base, now);
      expect(delay).not.toBeNull();
      expect(delay!).toBeGreaterThanOrEqual(50);
      expect(relAgo(base, now + delay!)).not.toBe(before);
    }

    for (const offset of [0, 60_000, 3_600_000, 86_400_000]) {
      const now = base + offset;
      const before = relCompact(base, now);
      const delay = nextRelCompactDelayMs(base, now);
      expect(delay).not.toBeNull();
      expect(delay!).toBeGreaterThanOrEqual(50);
      expect(relCompact(base, now + delay!)).not.toBe(before);
    }
    // 跨月延迟超过 32 位 setTimeout 上限，须封顶防溢出。
    expect(nextRelCompactDelayMs(base, base + 30 * 86_400_000)).toBeLessThanOrEqual(2_147_483_647);

    // 今天/昨天分隔线只在本地次日零点跳变，两天前永不调度定时器
    const todayTs = new Date(2026, 5, 10, 9, 30, 0).getTime();
    const todayDelay = nextDayLabelDelayMs(todayTs, base);
    expect(todayDelay).not.toBeNull();
    expect(dayLabel(todayTs, base)).toBe("今天 09:30");
    expect(dayLabel(todayTs, base + todayDelay!)).toBe("昨天 09:30");

    const oldTs = new Date(2026, 5, 8, 9, 30, 0).getTime();
    expect(nextDayLabelDelayMs(oldTs, base)).toBeNull();
  });

  it("TurnFooter 跨越 1 小时与多小时边界按需更新且暂停时不回跳", () => {
    vi.useFakeTimers();
    const base = new Date(2026, 5, 10, 12, 0, 0).getTime();
    vi.setSystemTime(base);

    const turn = foldEvents(
      [
        testEnvelope(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }, base - 1000),
        testEnvelope(2, "s1", { type: "text_delta", text: "完成" }, base - 500),
        testEnvelope(3, "s1", testTurnFinished("t1", true, { duration_ms: 11_000 }), base),
      ],
      EMPTY_TIMELINE,
    ).entries[0] as TurnEntry;

    const { container, rerender } = render(<TurnFooter sessionId="s1" turn={turn} isLast active />);
    const timeEl = () => container.querySelector("[data-turn-time]") as HTMLElement;
    const timeParts = () => Array.from(timeEl().children).map((el) => el.textContent);
    expect(timeParts()).toEqual(["<1m", "11s"]);
    expect(timeEl().textContent).not.toContain("·");
    expect(timeEl().querySelector("svg")).not.toBeNull();
    expect(timeEl().getAttribute("title")).toBe(format.fullTime(base));
    expect(timeEl().getAttribute("aria-label")).toContain(format.fullTime(base));

    act(() => {
      vi.advanceTimersByTime(61_000);
    });
    expect(timeParts()).toEqual(["1m", "11s"]);

    act(() => {
      vi.advanceTimersByTime(60 * 60_000);
    });
    expect(timeParts()).toEqual(["1h", "11s"]);

    act(() => {
      vi.advanceTimersByTime(3 * 60 * 60_000);
    });
    expect(timeParts()).toEqual(["4h", "11s"]);

    // 切离屏 active=false 时冻结当前文案，绝不回跳到挂载时的「<1m」
    rerender(<TurnFooter sessionId="s1" turn={turn} isLast active={false} />);
    expect(timeParts()).toEqual(["4h", "11s"]);

    // 切回前台且时间已推进 1 小时时立刻校准为「5h」
    act(() => {
      vi.setSystemTime(base + 5 * 60 * 60_000 + 5_000);
    });
    rerender(<TurnFooter sessionId="s1" turn={turn} isLast active />);
    expect(timeParts()).toEqual(["5h", "11s"]);
  });

  it("时间跳变与无关会话元数据变更不触发 Flow 整条消息流重绘", () => {
    vi.useFakeTimers();
    const base = new Date(2026, 5, 10, 12, 0, 0).getTime();
    vi.setSystemTime(base);

    const session = makeSession({
      id: "s1",
      title: "测试会话",
      provider: "codex",
      model: "gpt-5",
      updated_at: base,
    });
    const tl = foldEvents(
      [
        testEnvelope(1, "s1", { type: "user_message", text: "你好", images: [] }, base - 2000),
        testEnvelope(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }, base - 1500),
        testEnvelope(3, "s1", { type: "text_delta", text: "收到" }, base - 500),
        testEnvelope(4, "s1", testTurnFinished("t1", true, { duration_ms: 11_000 }), base),
      ],
      EMPTY_TIMELINE,
    );
    const topSpacerRef = createRef<HTMLDivElement>();
    const bottomSpacerRef = createRef<HTMLDivElement>();
    const range = { start: 0, end: tl.entries.length - 1, topPx: 0, bottomPx: 0 };
    const compactSpy = vi.spyOn(format, "compactDuration");
    const replySpy = vi.spyOn(timelineHelpers, "assistantReplyText");
    const sliceSpy = vi.spyOn(tl.entries, "slice");

    const { container, rerender } = render(
      <Flow
        session={session}
        entries={tl.entries}
        loaded
        loadingMore={false}
        range={range}
        topSpacerRef={topSpacerRef}
        bottomSpacerRef={bottomSpacerRef}
        active
      />,
    );

    const initialCompactCalls = compactSpy.mock.calls.length;
    const initialReplyCalls = replySpy.mock.calls.length;
    const initialSliceCalls = sliceSpy.mock.calls.length;
    const timeEl = () => container.querySelector("[data-turn-time]") as HTMLElement;
    const timeParts = () => Array.from(timeEl().children).map((el) => el.textContent);
    expect(timeParts()).toEqual(["<1m", "11s"]);

    // 推进 4 小时：相对时间从「<1m」逐级跳变到「4h」，仅叶节点文本更新，Flow / TurnView / TurnFooter 全程零重绘
    for (const stepMs of [61_000, 60_000, 60 * 60_000, 3 * 60 * 60_000]) {
      act(() => {
        vi.advanceTimersByTime(stepMs);
      });
    }
    expect(timeParts()).toEqual(["4h", "11s"]);
    expect(sliceSpy).toHaveBeenCalledTimes(initialSliceCalls);
    expect(replySpy).toHaveBeenCalledTimes(initialReplyCalls);
    expect(compactSpy).toHaveBeenCalledTimes(initialCompactCalls);

    // 仅 updated_at / context_used / process_alive 变化时 Flow 同样零重绘
    rerender(
      <Flow
        session={{
          ...session,
          updated_at: base + 9999,
          context_used: 5000,
          process_alive: false,
        }}
        entries={tl.entries}
        loaded
        loadingMore={false}
        range={range}
        topSpacerRef={topSpacerRef}
        bottomSpacerRef={bottomSpacerRef}
        active
      />,
    );
    expect(sliceSpy).toHaveBeenCalledTimes(initialSliceCalls);
    expect(replySpy).toHaveBeenCalledTimes(initialReplyCalls);
    expect(compactSpy).toHaveBeenCalledTimes(initialCompactCalls);
  });

  it("多步回合再次进入思考时按当前思考段独立计时，页脚同步展示整轮累计耗时", () => {
    vi.useFakeTimers();
    const base = new Date("2026-06-01T10:00:00Z").getTime();
    vi.setSystemTime(base + 12 * 60_000 + 41_000);

    const session = makeSession({
      id: "s-think-timer",
      title: "思考分段计时测试",
      provider: "agy",
      model: "gemini-4-neon",
      thinking: true,
      status: "running",
      created_at: base,
      updated_at: base,
    });

    // 1) 首段独立思考：只展示本段思考耗时，不渲染重复页脚计时
    const singleThinkTl = foldEvents(
      [
        testEnvelope(1, session.id, { type: "turn_started", turn_id: "t1", kind: "chat" }, base),
        testEnvelope(
          2,
          session.id,
          { type: "thinking_delta", text: "第一步思考" },
          base + 12 * 60_000 + 11_000,
        ),
      ],
      EMPTY_TIMELINE,
    );
    const singleView = render(
      <Flow
        session={session}
        entries={singleThinkTl.entries}
        loaded
        loadingMore={false}
        range={{ start: 0, end: singleThinkTl.entries.length - 1, topPx: 0, bottomPx: 0 }}
        topSpacerRef={createRef<HTMLDivElement>()}
        bottomSpacerRef={createRef<HTMLDivElement>()}
        active
      />,
    );
    expect(singleView.container.textContent).toContain("思考中");
    expect(singleView.container.textContent).toContain("0:30");
    expect(singleView.container.textContent).not.toContain("本轮");
    singleView.unmount();

    // 2) 多步回合在工具之后再次思考：思考头显示当前段 2:52，页脚显示整轮 12:41
    const multiStepTl = foldEvents(
      [
        testEnvelope(1, session.id, { type: "turn_started", turn_id: "t2", kind: "chat" }, base),
        testEnvelope(2, session.id, { type: "thinking_delta", text: "首步分析" }, base + 5_000),
        testEnvelope(
          3,
          session.id,
          { type: "tool_started", call_id: "c1", name: "read_file", input_summary: "a.ts" },
          base + 60_000,
        ),
        testEnvelope(
          4,
          session.id,
          { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" },
          base + 65_000,
        ),
        testEnvelope(
          5,
          session.id,
          { type: "thinking_delta", text: "二次思考开头" },
          base + 9 * 60_000 + 49_000,
        ),
        testEnvelope(
          6,
          session.id,
          { type: "thinking_delta", text: "继续思考" },
          base + 11 * 60_000,
        ),
        testEnvelope(
          7,
          session.id,
          { type: "stream_rollback", channel: "thinking", chars: 2 },
          base + 11 * 60_000 + 1_000,
        ),
      ],
      EMPTY_TIMELINE,
    );
    const multiView = render(
      <Flow
        session={session}
        entries={multiStepTl.entries}
        loaded
        loadingMore={false}
        range={{ start: 0, end: multiStepTl.entries.length - 1, topPx: 0, bottomPx: 0 }}
        topSpacerRef={createRef<HTMLDivElement>()}
        bottomSpacerRef={createRef<HTMLDivElement>()}
        active
      />,
    );
    expect(multiView.container.textContent).toContain("· 2:52");
    expect(multiView.container.textContent).toContain("本轮 12:41");
  });
});
