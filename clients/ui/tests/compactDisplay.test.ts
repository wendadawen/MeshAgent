// 手动压缩回合回放测试：防膨胀水位显示（如 agy 上报摘要调用总量 510.8k -> 516.7k）与正常降幅展示。

import { describe, expect, it } from "vitest";
import type { Event } from "../src/protocol";
import { foldEvents } from "../src/state/timeline";
import { testEnvelope } from "./fixtures/domain";

const env = (seq: number, event: Event) => testEnvelope(seq, "s-1", event, 1000 + seq);

const done = (turn_id: string): Event => ({
  type: "turn_finished",
  turn_id,
  ok: true,
  interrupted: false,
  error: null,
  duration_ms: 1000,
  wait_ms: 0,
  model: null,
  provider: null,
  usage: null,
});

describe("foldEvents 压缩回合注记展示", () => {
  it("压缩后水位真正下降时展示精确降幅", () => {
    const tl = foldEvents([
      env(1, { type: "context_updated", used: 510_800, limit: 1_048_576, measured: true }),
      env(2, { type: "turn_started", turn_id: "c1", kind: "compact" }),
      env(3, { type: "context_updated", used: 18_500, limit: 1_048_576, measured: true }),
      env(4, done("c1")),
    ]);
    expect(tl.entries).toHaveLength(1);
    expect(tl.entries[0]).toMatchObject({
      kind: "note",
      text: "上下文已压缩 · 510.8k → 18.5k",
    });
  });

  it("压缩轮仅收到大于等于原水位的摘要调用消耗时，退化为简洁「上下文已压缩」而不显示反向变大", () => {
    const tl = foldEvents([
      env(1, { type: "context_updated", used: 510_849, limit: 1_048_576, measured: true }),
      env(2, { type: "turn_started", turn_id: "c2", kind: "compact" }),
      env(3, { type: "context_updated", used: 516_730, limit: 1_048_576, measured: true }),
      env(4, done("c2")),
    ]);
    expect(tl.entries).toHaveLength(1);
    expect(tl.entries[0]).toMatchObject({
      kind: "note",
      text: "上下文已压缩",
    });
  });
});
