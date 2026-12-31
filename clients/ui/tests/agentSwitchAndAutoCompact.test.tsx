// Agent 切换、断流续接与自动压缩百分比设置单测。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Event, EventEnvelope } from "../src/protocol";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { ProviderInfo } from "../src/state/types";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testTurnFinished } from "./fixtures/domain";

const actions = vi.hoisted(() => ({
  switchSessionAgent: vi.fn(),
  setModel: vi.fn(),
  send: vi.fn(),
}));

const hubActions = vi.hoisted(() => ({
  setProviderAutoCompact: vi.fn(async () => {}),
}));

vi.mock("../src/state/actions", async (original) => ({
  ...(await original<typeof import("../src/state/actions")>()),
  ...actions,
}));

vi.mock("../src/state/hubActions", async (original) => ({
  ...(await original<typeof import("../src/state/hubActions")>()),
  ...hubActions,
}));

const session = makeSession({
  id: "switch-test",
  title: "切换测试",
  provider: "codex",
  model: "gpt-5",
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

const codexWithPercent: ProviderInfo = {
  ...PROVIDERS.find((p) => p.kind === "codex")!,
  auto_compact: {
    mode: "configurable",
    supports_off: true,
    supports_percent: true,
    presets: ["off", "85%", "95%"],
  },
};

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.restoreAllMocks();
});

describe("Agent 切换和断流续接", () => {
  beforeEach(() => {
    actions.switchSessionAgent.mockResolvedValue(true);
    useMesh.setState({
      connection: testConnectedState("hub-1", "Hub"),
      providers: PROVIDERS,
      sessions: [session],
    });
  });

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
      testTurnFinished("t1", false, {
        error: { code: "agent_connection", detail: "unexpected EOF during chunk size line" },
        duration_ms: 100,
        model: "sonnet",
        provider: "claude",
      }),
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

describe("自动压缩百分比设置", () => {
  beforeEach(() => {
    hubActions.setProviderAutoCompact.mockClear();
    resetMeshState({
      hubId: "h1",
      idleMinutes: 30,
      providers: PROVIDERS.map((p) => (p.kind === "codex" ? codexWithPercent : p)),
      connection: testConnectedState("h1", "测试 Hub", {
        server: {
          node_id: "h1",
          name: "测试 Hub",
          version: "0.5.31",
          platform: "macos",
          data_dir: "/tmp",
          log_path: "/tmp/hub.log",
        },
        latencyMs: 5,
      }),
    });
  });

  it("Codex 支持百分比预设、说明收进提示气泡，并保留关闭与旧绝对值输入", async () => {
    useMesh.setState({ autoCompact: { codex: "900000" } });
    render(<AgentDetail kind="codex" onBack={() => {}} />);

    expect(screen.queryByText(/按当前模型上下文窗口换算为 token 阈值/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "查看说明" }));
    expect(screen.getByText(/按当前模型上下文窗口换算为 token 阈值/)).toBeTruthy();

    const input = screen.getByPlaceholderText("如 off / 85% / 900K") as HTMLInputElement;
    expect(input.value).toBe("900000");

    fireEvent.click(screen.getByRole("button", { name: "85%" }));
    await waitFor(() =>
      expect(hubActions.setProviderAutoCompact).toHaveBeenCalledWith("codex", "85%"),
    );

    fireEvent.click(screen.getByRole("button", { name: "关闭" }));
    await waitFor(() =>
      expect(hubActions.setProviderAutoCompact).toHaveBeenCalledWith("codex", "off"),
    );

    fireEvent.change(input, { target: { value: "800K" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() =>
      expect(hubActions.setProviderAutoCompact).toHaveBeenCalledWith("codex", "800K"),
    );
  });

  it("Claude 原生透传百分比，Agy 不提供虚假输入框或开关", async () => {
    const { rerender } = render(<AgentDetail kind="claude" onBack={() => {}} />);
    expect(screen.queryByText(/按当前模型上下文窗口换算为 token 阈值/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "85%" }));
    await waitFor(() =>
      expect(hubActions.setProviderAutoCompact).toHaveBeenCalledWith("claude", "85%"),
    );

    rerender(<AgentDetail kind="agy" onBack={() => {}} />);
    expect(screen.getByText("默认 · ~512K")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "保存" })).toBeNull();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});
