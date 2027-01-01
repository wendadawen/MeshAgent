import { expect, it } from "vitest";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { inspectTimelineDecisions } from "../src/views/chat/decisionDockModel";
import { testQuestionEvent } from "./fixtures/domain";
import type { Event } from "../src/protocol";

it("回答排队时收起原题，取消后两端都能重新回答", () => {
  const events: Event[] = [testQuestionEvent("q", "s", { deferred: true })];
  for (const pending of [true, false]) {
    events.push({ type: "answer_pending", question_id: "q", pending });
    const tl = foldEvents(
      events.map((event, i) => ({ event, session_id: "s", seq: i + 1, ts: i + 1 })),
      EMPTY_TIMELINE,
    );
    expect(inspectTimelineDecisions(tl).pendingParts.length).toBe(pending ? 0 : 1);
  }
});
