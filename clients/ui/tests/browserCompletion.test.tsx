import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Event } from "../src/protocol";
import { foldEvents } from "../src/state/timeline";
import { assistantReplyText } from "../src/state/timelineHelpers";
import * as ui from "../src/state/ui";
import { entrySearchText } from "../src/views/chat/ChatSearchBar";
import { TurnView } from "../src/views/chat/TurnView";

function turnFor(events: Event[]) {
  const [turn] = foldEvents(
    [{ type: "turn_started", turn_id: "t1", kind: "chat" } as const, ...events].map(
      (event, index) => ({
        seq: index + 1,
        ts: index + 1,
        session_id: "s1",
        event,
      }),
    ),
  ).entries;
  if (turn?.kind !== "turn") throw new Error("缺少测试回合");
  return turn;
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("浏览收尾标记", () => {
  it("流式和重读历史时都只显示正文，复制与搜索采用同一内容", () => {
    const chunks: Event[] = [
      { type: "text_delta", text: "::browser-com" },
      { type: "text_delta", text: 'plete{title="Found no visible' },
      { type: "text_delta", text: ' window"}' },
    ];
    const view = render(<TurnView sessionId="s1" turn={turnFor(chunks.slice(0, 1))} isLast />);
    expect(view.container.textContent).not.toContain("::browser-com");
    view.rerender(<TurnView sessionId="s1" turn={turnFor(chunks.slice(0, 2))} isLast />);
    expect(view.container.textContent).not.toContain("Found no visible");
    view.rerender(<TurnView sessionId="s1" turn={turnFor(chunks)} isLast />);
    expect(view.container.textContent).not.toContain("window");
    const turn = turnFor([
      ...chunks,
      { type: "text_delta", text: "可以。正文从这里开始。" },
      {
        type: "turn_finished",
        turn_id: "t1",
        ok: true,
        interrupted: false,
        error: null,
        duration_ms: 10,
        wait_ms: 0,
        model: null,
        provider: "codex",
        usage: null,
      },
    ]);
    view.rerender(<TurnView sessionId="s1" turn={turn} isLast />);
    expect(view.getByText("可以。正文从这里开始。")).toBeTruthy();
    expect(view.container.textContent).not.toContain("browser-complete");
    expect(entrySearchText(turn)).toBe("可以。正文从这里开始。");
    const copy = vi.spyOn(ui, "copyText").mockResolvedValue(true);
    fireEvent.click(view.getByTitle("复制回答"));
    expect(copy).toHaveBeenCalledWith("可以。正文从这里开始。");
  });

  it("保留引用中的标记和原本就以冒号开头的正文", () => {
    const quoted = '`::browser-complete{title="日志记录"}`';
    expect(assistantReplyText(quoted, false)).toBe(quoted);
    expect(assistantReplyText("::这里是正文", true)).toBe("::这里是正文");
  });
});
