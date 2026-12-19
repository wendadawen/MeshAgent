import { describe, expect, it } from "vitest";
import type { Event, EventEnvelope } from "../src/protocol";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { trimTrailingChars } from "../src/state/timelineHelpers";
import type { TurnEntry } from "../src/state/types";
import { testEnvelope } from "./fixtures/domain";

const env = (seq: number, ts: number, event: Event) => testEnvelope(seq, "s1", event, ts);

function firstTurn(entries: ReturnType<typeof foldEvents>["entries"]): TurnEntry {
  const found = entries.find((e): e is TurnEntry => e.kind === "turn");
  if (!found) throw new Error("expected turn entry");
  return found;
}

describe("流式草稿回滚与跨页缝合", () => {
  it("trimTrailingChars 精确按 Unicode 标量值裁切中文与代理对 emoji", () => {
    expect(trimTrailingChars("A⭐🚀B", 1)).toEqual({ text: "A⭐🚀", trimmed: 1 });
    expect(trimTrailingChars("A⭐🚀B", 2)).toEqual({ text: "A⭐", trimmed: 2 });
    expect(trimTrailingChars("A⭐🚀B", 3)).toEqual({ text: "A", trimmed: 3 });
    expect(trimTrailingChars("A⭐🚀B", 9)).toEqual({ text: "", trimmed: 4 });
  });

  it("复现多轮断流重试：撤回前 3 稿废稿，完整保留已提交播报、工具与第 4 稿", () => {
    const draft1 = "# SGLang 动态\n## 1. KV Sizing ⭐⭐⭐⭐⭐\n🚀半截断";
    const draft2 = "# SGLang 动态（二稿）\n## 1. 重写半截";
    const draft3 = "# SGLang 动态（三稿）\n- **#566";
    const finalDraft = "# SGLang 社区周末技术动态\n\n正式完整汇总。";
    const codePoints = (s: string) => Array.from(s).length;

    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "text_delta", text: "我先核对三天提交。" }),
      env(3, 1200, {
        type: "tool_started",
        call_id: "c1",
        name: "search",
        input_summary: "sglang",
      }),
      env(4, 1300, {
        type: "tool_finished",
        call_id: "c1",
        ok: true,
        output_summary: "249 commits",
      }),
      env(5, 2000, { type: "text_delta", text: draft1 }),
      env(6, 2500, { type: "stream_rollback", channel: "text", chars: codePoints(draft1) }),
      env(7, 3000, { type: "text_delta", text: draft2 }),
      env(8, 3500, { type: "stream_rollback", channel: "text", chars: codePoints(draft2) }),
      env(9, 4000, { type: "text_delta", text: draft3 }),
      env(10, 4500, { type: "stream_rollback", channel: "text", chars: codePoints(draft3) }),
      env(11, 5000, { type: "text_delta", text: finalDraft }),
      env(12, 5500, {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 4500,
        wait_ms: 0,
        model: "gpt-5",
        provider: "codex",
        usage: null,
      }),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts.map((p) => p.kind)).toEqual(["text", "tool", "text"]);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("我先核对三天提交。");
    expect(turn.parts[2]?.kind === "text" && turn.parts[2].text).toBe(finalDraft);
  });

  it("同时撤回正文与思考且不留空分片，且绝不越过工具边界误删工具前正文", () => {
    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "thinking_delta", text: "废思考" }),
      env(3, 1200, { type: "text_delta", text: "废正文🚀" }),
      env(4, 1300, { type: "stream_rollback", channel: "text", chars: 4 }),
      env(5, 1301, { type: "stream_rollback", channel: "thinking", chars: 3 }),
      env(6, 1400, { type: "text_delta", text: "工具前正文" }),
      env(7, 1500, { type: "tool_started", call_id: "c1", name: "shell", input_summary: "ls" }),
      env(8, 1600, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" }),
      env(9, 1700, { type: "text_delta", text: "工具后草稿" }),
      // 即使回滚字数超界，也必须在 tool 卡片处停住，绝不误删工具前正文。
      env(10, 1800, { type: "stream_rollback", channel: "text", chars: 999 }),
      env(11, 1900, { type: "text_delta", text: "工具后正式" }),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts.map((p) => p.kind)).toEqual(["text", "tool", "text"]);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("工具前正文");
    expect(turn.parts[2]?.kind === "text" && turn.parts[2].text).toBe("工具后正式");
    expect(turn.pendingRollback).toBeUndefined();
  });

  it("跨页切分在废稿正中间时，向上翻页缝合仍精确抹除较早页残留废稿", () => {
    const olderEvents: EventEnvelope[] = [
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "text_delta", text: "已提交前言。" }),
      env(3, 1200, { type: "thinking_delta", text: "废思" }),
      env(4, 1300, { type: "text_delta", text: "废稿前半🚀" }),
    ];
    const newerEvents: EventEnvelope[] = [
      env(5, 1400, { type: "text_delta", text: "后半" }),
      // 总正文废稿 = 5 + 2 = 7 字；总思考废稿 = 2 字。
      env(6, 1500, { type: "stream_rollback", channel: "text", chars: 7 }),
      env(7, 1501, { type: "stream_rollback", channel: "thinking", chars: 2 }),
      env(8, 1600, { type: "text_delta", text: "最终正式回复" }),
      env(9, 1700, {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 700,
        wait_ms: 0,
        model: null,
        provider: null,
        usage: null,
      }),
    ];

    const newer = foldEvents(newerEvents, EMPTY_TIMELINE);
    expect(firstTurn(newer.entries).pendingRollback).toEqual({ text: 5, think: 2 });

    const stitched = prependOlderEvents(olderEvents, false, newer);
    const turn = firstTurn(stitched.entries);
    expect(turn.pendingRollback).toBeUndefined();
    expect(turn.parts).toHaveLength(1);
    expect(turn.parts[0]?.kind === "text" && turn.parts[0].text).toBe("已提交前言。最终正式回复");
  });

  it("重复推送同一 call_id 的 tool_started 原地更新而不产生重复工具卡片", () => {
    const tl = foldEvents([
      env(1, 1000, { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(2, 1100, { type: "tool_started", call_id: "c1", name: "shell", input_summary: "" }),
      env(3, 1200, {
        type: "tool_started",
        call_id: "c1",
        name: "shell",
        input_summary: "git status",
      }),
      env(4, 1300, { type: "tool_finished", call_id: "c1", ok: true, output_summary: "clean" }),
    ]);

    const turn = firstTurn(tl.entries);
    expect(turn.parts).toHaveLength(1);
    expect(turn.parts[0]?.kind === "tool" && turn.parts[0].input).toBe("git status");
    expect(turn.parts[0]?.kind === "tool" && turn.parts[0].ok).toBe(true);
  });
});
