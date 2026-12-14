import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Event, EventEnvelope } from "../src/protocol";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { testConnectedState } from "./fixtures/bridge";

const actions = vi.hoisted(() => ({
  switchSessionAgent: vi.fn(),
  setModel: vi.fn(),
  send: vi.fn(),
}));

vi.mock("../src/state/actions", async (original) => ({
  ...(await original<typeof import("../src/state/actions")>()),
  ...actions,
}));

const session = makeSession({
  id: "switch-test",
  title: "切换测试",
  provider: "codex",
  model: "gpt-5.6-sol",
  agent_models: {
    claude: {
      model: "sonnet",
      effort: "high",
      fast: false,
      thinking: false,
      context_tier: "1m",
    },
  },
});

beforeEach(() => {
  actions.switchSessionAgent.mockResolvedValue(true);
  useMesh.setState({
    connection: testConnectedState("hub-1", "Hub"),
    providers: PROVIDERS,
    enabledModels: {},
    sessions: [session],
  });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("Agent 切换和断流续接", () => {
  it("先编辑目标模型配置，确认时才发出一次切换", async () => {
    render(<ModelMenu session={session} busy={false} />);
    fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
    expect(actions.switchSessionAgent).not.toHaveBeenCalled();
    expect(screen.getByRole("radio", { name: "1M" }).getAttribute("aria-checked")).toBe("true");
    fireEvent.click(screen.getByRole("radio", { name: "200K" }));
    expect(actions.setModel).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "确认切换" }));
    await waitFor(() => expect(actions.switchSessionAgent).toHaveBeenCalledTimes(1));
    expect(actions.switchSessionAgent).toHaveBeenCalledWith(
      expect.objectContaining({
        sessionId: session.id,
        provider: "claude",
        model: "sonnet",
        contextTier: "200k",
      }),
    );
  });

  it("断流前已有工具操作时从上轮继续，原始错误可展开", () => {
    const events: Event[] = [
      { type: "user_message", text: "发版原始命令", images: [] },
      { type: "turn_started", turn_id: "t1", kind: "chat" },
      { type: "tool_started", call_id: "c1", name: "Bash", input_summary: "git tag v1" },
      { type: "tool_finished", call_id: "c1", ok: true, output_summary: "" },
      {
        type: "turn_finished",
        turn_id: "t1",
        ok: false,
        interrupted: false,
        error: { code: "agent_connection", detail: "unexpected EOF during chunk size line" },
        duration_ms: 100,
        wait_ms: 0,
        model: "sonnet",
        provider: "claude",
        usage: null,
      },
    ];
    const envelopes: EventEnvelope[] = events.map((event, seq) => ({
      event,
      seq: seq + 1,
      ts: Date.now(),
      session_id: session.id,
    }));
    const turn = foldEvents(envelopes).entries.find((entry) => entry.kind === "turn");
    if (!turn) throw new Error("缺少失败回合");
    render(<TurnFooter sessionId={session.id} turn={turn} isLast />);
    expect(screen.getByText("Agent 的 API 连接中断")).toBeTruthy();
    expect(screen.getByText("连接详情").closest("details")?.open).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "继续上轮" }));
    expect(actions.send).toHaveBeenCalledWith(
      session.id,
      expect.stringContaining("先核对已经执行的操作"),
      [],
    );
    expect(actions.send).toHaveBeenCalledTimes(1);
    expect(actions.send).not.toHaveBeenCalledWith(session.id, "发版原始命令", []);
  });
});
