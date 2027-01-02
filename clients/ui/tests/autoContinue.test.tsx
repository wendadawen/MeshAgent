import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, test, vi } from "vitest";
import type { Event, EventEnvelope, ServerInfo } from "../src/protocol";
import * as sessionOps from "../src/state/sessionOps";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import { TurnFooter } from "../src/views/chat/TurnFooter";

const envelopes = (events: Event[]): EventEnvelope[] =>
  events.map((event, i) => ({ seq: i + 1, ts: 1_000 + i, session_id: "s", event }));

const open = (events: Event[]) => {
  const turn = foldEvents(envelopes(events)).entries.findLast((e) => e.kind === "turn");
  return turn?.kind === "turn" ? turn : undefined;
};

describe("自动继续", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  const waiting: Event[] = [
    { type: "turn_started", turn_id: "t1", kind: "chat" },
    { type: "auto_continue", turn_id: "t1", resume_at: 31_000 },
  ];

  test("等待期间回合保持进行中且没有错误", () => {
    expect(open(waiting)).toMatchObject({ state: "live", error: null, resumeAt: 31_000 });
  });

  test("开始继续和回合结束后不再显示等待", () => {
    const resumed: Event[] = [
      ...waiting,
      { type: "auto_continue", turn_id: "t1", resume_at: null },
    ];
    expect(open(resumed)?.resumeAt).toBeNull();
    const done = open([
      ...waiting,
      {
        type: "turn_finished",
        turn_id: "t1",
        ok: false,
        interrupted: true,
        error: null,
        duration_ms: 1,
        wait_ms: 0,
        model: null,
        provider: null,
        usage: null,
      },
    ]);
    expect(done).toMatchObject({ state: "stopped", resumeAt: null });
  });

  test("回合处显示倒计时，点击立即继续", () => {
    const resume = vi.spyOn(sessionOps, "resumeQueue").mockResolvedValue(true);
    useMesh.setState({
      connection: {
        state: "connected",
        server: {} as ServerInfo,
        link: null,
        latestSeq: 0,
        latencyMs: null,
        via: "lan",
      },
    });
    const turn = open([
      { type: "turn_started", turn_id: "t1", kind: "chat" },
      { type: "auto_continue", turn_id: "t1", resume_at: Date.now() + 30_000 },
    ]);
    render(<TurnFooter sessionId="s" turn={turn!} isLast />);
    expect(screen.getByText("上游繁忙，30 秒后自动继续")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "立即继续" }));
    expect(resume).toHaveBeenCalledWith("s");
  });
});
