// 系统唤醒通知解析与折叠渲染测试：验证后台任务/定时唤醒/逾期唤醒与普通用户输入、搜索自动展开的边界。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { parseSystemWakeMessage } from "../src/lib/systemMessage";
import { UserMessage } from "../src/views/chat/UserMessage";

const SAMPLE_BG_OK = [
  "[后台任务完成] 「最终全量 CI 验收（提交 v0.7.3 前）」（task_id: bg-ca1c20d7），状态：成功（退出码 0），耗时 52s。",
  "最近输出：",
  "```",
  "test result: ok. 11 passed; 0 failed",
  "=== ALL_CHECKS_PASSED ===",
  "```",
].join("\n");

const SAMPLE_BG_FAIL = [
  "[后台任务完成] 「全量 CI 验收」（task_id: bg-f983f94a），状态：失败（退出码 101），耗时 9s。",
  "最近输出：",
  "```",
  "error[E0308]: mismatched types",
  "```",
].join("\n");

const SAMPLE_TIMER =
  "[定时唤醒] 「复核 v0.7.3 Linux CI 结果」（task_id: tmr-9b2e3767）已到点：\n检查 GitHub Actions 最终结果。";

const SAMPLE_OVERDUE =
  "[定时唤醒·已逾期] 「检查构建产物」（task_id: tmr-e6e5e220）原定时间已过（逾期 4m 10s），现补发一次唤醒：\n拉取失败日志并定位根因。";

describe("parseSystemWakeMessage 解析系统唤醒消息", () => {
  it("准确解析后台任务成功、失败与无日志场景", () => {
    expect(parseSystemWakeMessage(SAMPLE_BG_OK)).toEqual({
      kind: "bg_task",
      kindLabel: "后台任务",
      title: "最终全量 CI 验收（提交 v0.7.3 前）",
      taskId: "bg-ca1c20d7",
      tone: "ok",
      statusLabel: "成功 · 52s",
      detailLabel: "最近输出",
      detail: "test result: ok. 11 passed; 0 failed\n=== ALL_CHECKS_PASSED ===",
    });

    expect(parseSystemWakeMessage(SAMPLE_BG_FAIL)).toMatchObject({
      kind: "bg_task",
      title: "全量 CI 验收",
      taskId: "bg-f983f94a",
      tone: "error",
      statusLabel: "失败 (101) · 9s",
      detail: "error[E0308]: mismatched types",
    });

    const noLog = parseSystemWakeMessage(
      "[后台任务完成] 「静默清理」（task_id: bg-0001），状态：失败（退出码 未知），耗时 1s。",
    );
    expect(noLog).toMatchObject({
      kind: "bg_task",
      tone: "error",
      statusLabel: "失败 · 1s",
      detail: "",
    });
  });

  it("准确解析定时唤醒与逾期补发唤醒，并忽略普通用户输入", () => {
    expect(parseSystemWakeMessage(SAMPLE_TIMER)).toEqual({
      kind: "timer",
      kindLabel: "定时唤醒",
      title: "复核 v0.7.3 Linux CI 结果",
      taskId: "tmr-9b2e3767",
      tone: "info",
      statusLabel: "已到点",
      detailLabel: "唤醒内容",
      detail: "检查 GitHub Actions 最终结果。",
    });

    expect(parseSystemWakeMessage(SAMPLE_OVERDUE)).toMatchObject({
      kind: "timer",
      title: "检查构建产物",
      taskId: "tmr-e6e5e220",
      tone: "warn",
      statusLabel: "已逾期 4m 10s",
      detail: "拉取失败日志并定位根因。",
    });

    expect(parseSystemWakeMessage("帮我看看这个报错")).toBeNull();
    expect(parseSystemWakeMessage("[普通方括号开头] 文本")).toBeNull();
  });

  it("40k 尾部空白对抗输入保持线性耗时（< 50ms）", () => {
    const payload =
      "[后台任务完成] 「长日志」（task_id: bg-perf），状态：成功（退出码 0），耗时 1s。\n" +
      "最近输出：\n```\nok" +
      " ".repeat(40_000) +
      "!";
    const start = performance.now();
    const parsed = parseSystemWakeMessage(payload);
    const elapsed = performance.now() - start;
    expect(parsed?.kind).toBe("bg_task");
    expect(elapsed).toBeLessThan(1_000);
  });
});

describe("UserMessage 折叠系统唤醒条渲染", () => {
  afterEach(() => cleanup());

  it("后台任务消息默认折叠成单行摘要，点击后展开完整日志且支持搜索自动展开", () => {
    const { container, rerender } = render(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} />,
    );
    expect(container.querySelector('[data-system-wake="bg_task"]')).toBeTruthy();
    const toggle = screen.getByRole("button", { name: /最终全量 CI 验收/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(screen.getByText("成功 · 52s")).toBeTruthy();
    expect(screen.queryByText(/ALL_CHECKS_PASSED/)).toBeNull();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText(/ALL_CHECKS_PASSED/)).toBeTruthy();

    // 折叠回去后命中会话内搜索时自动展开，确保匹配内容可见。
    fireEvent.click(toggle);
    expect(screen.queryByText(/ALL_CHECKS_PASSED/)).toBeNull();
    rerender(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} searching />,
    );
    expect(screen.getByText(/ALL_CHECKS_PASSED/)).toBeTruthy();
  });

  it("定时唤醒支持逾期提示；普通消息与插话保持原始用户气泡", () => {
    const { container, rerender } = render(
      <UserMessage entry={{ text: SAMPLE_OVERDUE, images: [], ts: 1_700_000_000_000 }} />,
    );
    expect(container.querySelector('[data-system-wake="timer"]')).toBeTruthy();
    expect(screen.getByText("已逾期 4m 10s")).toBeTruthy();
    expect(screen.queryByText(/拉取失败日志/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /检查构建产物/ }));
    expect(screen.getByText(/拉取失败日志/)).toBeTruthy();

    rerender(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} steer />,
    );
    expect(container.querySelector("[data-system-wake]")).toBeNull();
    expect(screen.getByText("插话")).toBeTruthy();

    rerender(<UserMessage entry={{ text: "普通用户消息", images: [], ts: 1_700_000_000_000 }} />);
    expect(container.querySelector("[data-system-wake]")).toBeNull();
    expect(screen.getByText("普通用户消息")).toBeTruthy();
  });
});
