// 模型切换即时乐观响应、快速连点合并、中间事件防回闪与失败回滚测试。

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, ProviderInfo, Reply, Session } from "../src/protocol";
import { setModel, switchSessionAgent } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { clearAllPendingModels } from "../src/state/modelSwitch";
import { ingest, useMesh } from "../src/state/store";
import { Composer } from "../src/views/composer/Composer";
import { testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testEnvelope } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const HUB_A = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:4132/ws"] });

const TEST_PROVIDERS: ProviderInfo[] = PROVIDERS.map((p) =>
  p.kind !== "agy"
    ? p
    : {
        ...p,
        models: [
          ...p.models,
          {
            id: "gemini-2.5-flash",
            label: "Gemini 2.5 Flash",
            efforts: [],
            default_effort: null,
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
            context_tiers: [],
            default_context_tier: null,
          },
        ],
      },
);

function makeAgySession(overrides: Partial<Session> = {}): Session {
  return makeSession({
    id: "s1",
    provider: "agy",
    model: "gemini-2.5-pro",
    title: "测试会话",
    effort: "high",
    updated_at: 1000,
    ...overrides,
  });
}

let stopConn: (() => void) | null = null;

beforeEach(() => {
  resetMeshState();
  clearAllPendingModels();
});

afterEach(() => {
  stopConn?.();
  stopConn = null;
  clearAllPendingModels();
  cleanup();
});

describe("模型切换乐观响应与连点合并", () => {
  it("点击模型与推理强度后立即更新界面，并在快速连点时仅合并发送最新目标", async () => {
    const initial = makeAgySession();
    const sent: Array<Extract<Command, { type: "set_session_model" }>> = [];
    const gates: Array<ReturnType<typeof deferred<Reply>>> = [];
    const h = createMultiHubHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [initial] },
      providers: TEST_PROVIDERS,
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "set_session_model") {
          sent.push(cmd);
          const d = deferred<Reply>();
          gates.push(d);
          return d.promise;
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    const { container, rerender } = render(<Composer session={useMesh.getState().sessions[0]!} />);
    const composer = within(container);

    // 打开模型菜单并点击切换模型：在 RPC 未返回前，底部胶囊与菜单应立刻切换，不卡顿。
    fireEvent.click(composer.getByRole("button", { name: /Gemini 2\.5 Pro/ }));
    const panel = within(screen.getByRole("tabpanel"));
    fireEvent.click(panel.getByRole("button", { name: /Gemini 2\.5 Flash/ }));
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Flash/ })).toBeTruthy();
    expect(screen.getByText("gemini-2.5-flash")).toBeTruthy();
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ model: "gemini-2.5-flash" });

    // 首条 RPC 仍在途时继续点击切换回 Pro 再改 low：中间态仅更新本地并合并为最终一发。
    fireEvent.click(panel.getByRole("button", { name: /Gemini 2\.5 Pro/ }));
    fireEvent.click(panel.getByRole("radio", { name: "low" }));
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();
    expect(screen.getByText("gemini-2.5-pro · low")).toBeTruthy();
    expect(sent).toHaveLength(1);

    // 在途期间收到其他字段的 SessionUpdated 事件（仍携带旧模型）：标题应更新，模型绝不回闪。
    ingest([
      testEnvelope(10, "s1", {
        type: "session_updated",
        session: { ...initial, title: "新标题", updated_at: 1500 },
      }),
    ]);
    rerender(<Composer session={useMesh.getState().sessions[0]!} />);
    expect(useMesh.getState().sessions[0]?.title).toBe("新标题");
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();

    // 放行第 1 条已过期 RPC：不得覆盖本地最新意图，且立即只补发 1 条最终合并请求。
    gates[0]!.resolve({
      type: "session",
      ...initial,
      model: "gemini-2.5-flash",
      effort: null,
      updated_at: 1600,
    });
    await waitFor(() => expect(sent).toHaveLength(2));
    expect(sent[1]).toMatchObject({ model: "gemini-2.5-pro", effort: "low" });
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();

    // 放行最终 RPC：正式落盘到 store 并无缝清掉乐观覆盖。
    gates[1]!.resolve({
      type: "session",
      ...initial,
      title: "新标题",
      model: "gemini-2.5-pro",
      effort: "low",
      updated_at: 1700,
    });
    await waitFor(() => expect(useMesh.getState().sessions[0]?.effort).toBe("low"));
    rerender(<Composer session={useMesh.getState().sessions[0]!} />);
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();
  });

  it("末次切换失败时自动回退显示并弹出错误提示", async () => {
    const initial = makeAgySession();
    const d = deferred<Reply>();
    const h = createMultiHubHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [initial] },
      providers: TEST_PROVIDERS,
      onInvoke: (_hubId, cmd) => (cmd.type === "set_session_model" ? d.promise : undefined),
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    const { container } = render(<Composer session={useMesh.getState().sessions[0]!} />);
    const composer = within(container);
    fireEvent.click(composer.getByRole("button", { name: /Gemini 2\.5 Pro/ }));
    const panel = within(screen.getByRole("tabpanel"));
    fireEvent.click(panel.getByRole("button", { name: /Gemini 2\.5 Flash/ }));
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Flash/ })).toBeTruthy();

    d.reject({ code: "invalid_input", detail: "模型不可用" });
    await waitFor(() =>
      expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · high/ })).toBeTruthy(),
    );
    expect(useMesh.getState().toasts.some((t) => t.detail?.includes("模型不可用"))).toBe(true);
  });

  it("跨 Agent 切换成功后作废在途同 Agent 模型切换，迟到回包不得覆写新 Agent", async () => {
    const initial = makeAgySession();
    const slowModel = deferred<Reply>();
    const h = createMultiHubHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [initial] },
      providers: TEST_PROVIDERS,
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "set_session_model") return slowModel.promise;
        if (cmd.type === "switch_session_agent") {
          return {
            type: "session",
            ...initial,
            provider: "claude",
            model: "sonnet",
            effort: "high",
            updated_at: 2000,
          };
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    const pModel = setModel("s1", "gemini-2.5-flash", null, false, false, null);
    const ok = await switchSessionAgent({
      sessionId: "s1",
      provider: "claude",
      model: "sonnet",
      effort: "high",
      fast: false,
      thinking: false,
    });
    expect(ok).toBe(true);
    expect(useMesh.getState().sessions[0]).toMatchObject({ provider: "claude", model: "sonnet" });

    // 即使迟到的 set_session_model 回包带更新的时间戳，因已被跨 Agent 切换作废，绝不可覆写。
    slowModel.resolve({
      type: "session",
      ...initial,
      provider: "agy",
      model: "gemini-2.5-flash",
      updated_at: 2500,
    });
    await pModel;
    expect(useMesh.getState().sessions[0]).toMatchObject({ provider: "claude", model: "sonnet" });
  });
});
