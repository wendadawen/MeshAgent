import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import type { ProviderInfo } from "../src/state/types";
import { AgentDetail } from "../src/views/settings/AgentPages";

const hubActions = vi.hoisted(() => ({
  setProviderAutoCompact: vi.fn(async () => {}),
}));

vi.mock("../src/state/hubActions", async (original) => ({
  ...(await original<typeof import("../src/state/hubActions")>()),
  ...hubActions,
}));

const codexWithPercent: ProviderInfo = {
  ...PROVIDERS.find((p) => p.kind === "codex")!,
  auto_compact: {
    mode: "configurable",
    supports_off: true,
    supports_percent: true,
    presets: ["off", "85%", "95%"],
  },
};

beforeEach(() => {
  hubActions.setProviderAutoCompact.mockClear();
  useMesh.setState({
    hubId: "h1",
    idleMinutes: 30,
    providers: PROVIDERS.map((p) => (p.kind === "codex" ? codexWithPercent : p)),
    enabledModels: {},
    autoCompact: {},
    connection: {
      state: "connected",
      server: {
        node_id: "h1",
        name: "测试 Hub",
        version: "0.5.31",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "/tmp/hub.log",
      },
      latestSeq: 1,
      latencyMs: 5,
      via: "lan",
    },
    currentLink: null,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("自动压缩百分比设置", () => {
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

  it("Claude 原生透传百分比，Cursor 与 Agy 不提供虚假输入框或开关", async () => {
    const { rerender } = render(<AgentDetail kind="claude" onBack={() => {}} />);
    expect(screen.queryByText(/按当前模型上下文窗口换算为 token 阈值/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "85%" }));
    await waitFor(() =>
      expect(hubActions.setProviderAutoCompact).toHaveBeenCalledWith("claude", "85%"),
    );

    rerender(<AgentDetail kind="cursor" onBack={() => {}} />);
    expect(screen.getByText("云端托管")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "保存" })).toBeNull();
    expect(screen.queryByRole("textbox")).toBeNull();

    rerender(<AgentDetail kind="agy" onBack={() => {}} />);
    expect(screen.getByText("默认 · ~512K")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "保存" })).toBeNull();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});
