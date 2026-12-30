// refreshProcesses 只采纳最后一次请求的进程列表，慢回包不能覆盖新快照。

import { afterEach, describe, expect, it, vi } from "vitest";
import type { Command, Reply, SessionProcessInfo } from "../src/protocol";
import * as connection from "../src/state/connection";
import {
  loadExternalMcps,
  refreshProcesses,
  setHubNetwork,
  togglePinnedModel,
} from "../src/state/hubActions";
import {
  claimReadSyncSeq,
  claimSyncSeq,
  markMcpsScopeSynced,
  nextSyncSeq,
} from "../src/state/hubSync";
import { clearHubState } from "../src/state/connectionRecovery";
import { currentHubEpoch } from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import { testConnectedState } from "./fixtures/bridge";

function proc(id: string): SessionProcessInfo {
  return {
    session_id: id,
    session_title: id,
    provider: "codex",
    model: "gpt",
    status: "idle",
    pid: 1,
    memory_bytes: 10,
    last_active_at: 1,
    started_at: 1,
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("refreshProcesses", () => {
  it("慢回包不覆盖后发出的进程列表", async () => {
    let releaseSlow: (reply: Reply) => void = () => undefined;
    const slow = new Promise<Reply>((resolve) => {
      releaseSlow = resolve;
    });
    const fresh: Reply = { type: "processes", processes: [proc("new")] };
    const stale: Reply = { type: "processes", processes: [proc("old")] };
    vi.spyOn(connection, "invoke")
      .mockImplementationOnce(() => slow)
      .mockImplementationOnce(async () => fresh);

    useMesh.setState({ processes: [proc("initial")] });
    const first = refreshProcesses();
    const second = refreshProcesses();
    await second;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);

    releaseSlow(stale);
    await first;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);
  });

  it("editSettings 在并发 modelPrefs SyncScope 推进后仍基于 get_hub_settings 最新回包提交，不覆写他端置顶/隐藏模型", async () => {
    let releaseGet!: (reply: Reply) => void;
    const getGate = new Promise<Reply>((resolve) => {
      releaseGet = resolve;
    });
    let submitted: Extract<Command, { type: "update_hub_settings" }> | null = null;
    vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") return getGate;
      if (cmd.type === "update_hub_settings") {
        submitted = cmd;
        return {
          type: "hub_settings",
          name: "Hub",
          idle_minutes: 0,
          delegated_models: {},
          max_running_children: 32,
          auto_compact: {},
          browser_mcp_enabled: true,
          relay_url: null,
          model_prefs: {
            by_provider: {},
            hidden_models: { codex: ["legacy-model"] },
            pinned_models: cmd.pinned_models ?? {},
          },
        };
      }
      return { type: "ok" };
    });

    useMesh.setState({
      hubId: "hub-a",
      idleMinutes: 0,
      connection: testConnectedState("hub-a", "Hub"),
      modelPrefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });

    const task = togglePinnedModel("codex", "gpt-5");
    // 模拟并发 setModel / startChat 在 get_hub_settings 在途期间抢占更高 modelPrefs SyncScope 序号。
    claimSyncSeq("modelPrefs", nextSyncSeq());
    releaseGet({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: null,
      model_prefs: {
        by_provider: {},
        hidden_models: { codex: ["legacy-model"] },
        pinned_models: { codex: ["other-pinned"] },
      },
    });
    expect(await task).toBe(true);
    expect(submitted).not.toBeNull();
    expect(submitted!.pinned_models).toEqual({ codex: ["other-pinned", "gpt-5"] });

    // 若并发读请求已推进 settings 读序号，editSettings 中止提交旧快照
    let releaseStaleGet: ((reply: Reply) => void) | undefined;
    const invokeSpy = vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") {
        return new Promise<Reply>((resolve) => {
          releaseStaleGet = resolve;
        });
      }
      return { type: "ok" };
    });
    invokeSpy.mockClear();
    const staleTask = togglePinnedModel("codex", "gpt-6");
    await vi.waitFor(() => expect(releaseStaleGet).toBeTypeOf("function"));
    claimReadSyncSeq("settings", nextSyncSeq());
    releaseStaleGet!({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: null,
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });
    expect(await staleTask).toBe(false);
    expect(invokeSpy.mock.calls.some((c) => c[0].type === "update_hub_settings")).toBe(false);

    // editSettings 同步执行 syncHubRelay；远端 relay_url 非空但归一化失败时不盲目清空本机配置
    const netSpy = vi.spyOn(connection, "updateHubNetwork").mockResolvedValue({
      hubId: "hub-a",
      name: "Hub",
      lanUrls: [],
      relayUrl: "wss://saved.example.com",
      networkMode: "auto",
    });
    useMesh.setState({
      hubs: [
        {
          hubId: "hub-a",
          name: "Hub",
          lanUrls: [],
          relayUrl: "wss://saved.example.com",
          networkMode: "auto",
        },
      ],
    });
    invokeSpy.mockImplementation(async (cmd) => ({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: cmd.type === "get_hub_settings" ? "wss://中文.bad/ws" : "wss://saved.example.com",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    }));
    await togglePinnedModel("codex", "gpt-7");
    expect(netSpy).not.toHaveBeenCalled();

    // 纯 \uFEFF 不可被 JS .trim() 误判为空串清空本机中继；并发 setHubNetwork 推进 netSeq 后在途 editSettings 不得覆盖本机 relayUrl
    invokeSpy.mockImplementation(async () => ({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: "\ufeff",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    }));
    await togglePinnedModel("codex", "gpt-8");
    expect(netSpy).not.toHaveBeenCalled();

    let releaseRaceGet: ((reply: Reply) => void) | undefined;
    invokeSpy.mockClear();
    invokeSpy.mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") {
        return new Promise<Reply>((resolve) => {
          releaseRaceGet = resolve;
        });
      }
      return {
        type: "hub_settings",
        name: "Hub",
        idle_minutes: 0,
        delegated_models: {},
        max_running_children: 32,
        auto_compact: {},
        browser_mcp_enabled: true,
        relay_url: "wss://old.example.com",
        model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
      };
    });
    const raceTask = togglePinnedModel("codex", "gpt-9");
    await vi.waitFor(() => expect(releaseRaceGet).toBeTypeOf("function"));
    await setHubNetwork({ relayUrl: "wss://new.example.com" });
    netSpy.mockClear();
    releaseRaceGet!({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: "wss://old.example.com",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });
    expect(await raceTask).toBe(true);
    expect(netSpy).not.toHaveBeenCalled();
  });

  it("setHubNetwork 不再在 updateHubNetwork 后冗余触发 connectHub", async () => {
    const updateSpy = vi.spyOn(connection, "updateHubNetwork").mockResolvedValue({
      hubId: "hub-a",
      name: "Hub",
      lanUrls: ["ws://127.0.0.1:4000/ws"],
      relayUrl: "wss://relay.example.com",
      networkMode: "auto",
    });
    const connectSpy = vi.spyOn(connection, "connectHub").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub"),
    });
    expect(
      await setHubNetwork({ networkMode: "relay_only", relayUrl: "wss://relay.example.com" }),
    ).toBe(true);
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(connectSpy).not.toHaveBeenCalled();
  });

  it("loadExternalMcps 返回布尔成功状态、推进 mcpsSyncedRev，并发让出序号与切 Hub 均单调递增", async () => {
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub"),
      mcpsSyncedRev: 0,
    });
    vi.spyOn(connection, "invoke").mockResolvedValueOnce({
      type: "external_mcps",
      servers: [{ name: "demo", command: "npx", args: [], env: [] }],
    });
    expect(await loadExternalMcps()).toBe(true);
    expect(useMesh.getState().externalMcps.map((s) => s.name)).toEqual(["demo"]);
    expect(useMesh.getState().mcpsSyncedRev).toBe(1);

    // 模拟并发 refreshHub 抢占更高读序号且已完成同步：loadExternalMcps 返回 false，不再重复虚增 mcpsSyncedRev
    let releaseSlow!: (reply: Reply) => void;
    vi.spyOn(connection, "invoke").mockImplementationOnce(
      () =>
        new Promise<Reply>((resolve) => {
          releaseSlow = resolve;
        }),
    );
    const revBefore = useMesh.getState().mcpsSyncedRev;
    const slowLoad = loadExternalMcps();
    claimReadSyncSeq("mcps", nextSyncSeq());
    markMcpsScopeSynced(currentHubEpoch());
    releaseSlow({ type: "external_mcps", servers: [] });
    expect(await slowLoad).toBe(false);
    expect(useMesh.getState().mcpsSyncedRev).toBe(revBefore);

    const revBeforeReset = useMesh.getState().mcpsSyncedRev;
    clearHubState("hub-a", null);
    expect(useMesh.getState().mcpsSyncedRev).toBe(revBeforeReset + 1);

    useMesh.setState({ hubId: "hub-a", connection: testConnectedState("hub-a", "Hub") });
    vi.spyOn(connection, "invoke").mockRejectedValueOnce({ code: "timeout", detail: "超时" });
    expect(await loadExternalMcps()).toBe(false);
  });
});
