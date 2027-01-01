import { expect, it } from "vitest";
import type { Event } from "../src/protocol";
import { foldEvents, prependOlderEvents } from "../src/state/timeline";
it("同轮流式重试跨插话和分页撤回旧稿", () => {
  const events: Event[] = [
    { type: "turn_started", kind: "chat", turn_id: "t" },
    { type: "text_delta", text: "旧🚀" },
    { type: "user_steered", turn_id: "t", text: "补充", images: [] },
    { type: "stream_rollback", channel: "text", chars: 2 },
    { type: "text_delta", text: "新回复" },
  ];
  const history = events.map((event, i) => ({ seq: i + 1, ts: i + 1, session_id: "s", event }));
  for (const tl of [
    foldEvents(history),
    prependOlderEvents(history.slice(0, 2), false, foldEvents(history.slice(2))),
  ]) {
    const turn = tl.entries[0];
    if (turn?.kind !== "turn") throw new Error("缺少回合");
    expect(turn.parts).toMatchObject([
      { kind: "steer", text: "补充" },
      { kind: "text", text: "新回复" },
    ]);
  }
});
