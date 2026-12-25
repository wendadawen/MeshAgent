// refreshProcesses 只采纳最后一次请求的进程列表，慢回包不能覆盖新快照。

import { afterEach, describe, expect, it, vi } from "vitest";
import type { Command, Reply, SessionProcessInfo } from "../src/protocol";
import * as connection from "../src/state/connection";
import { refreshProcesses, togglePinnedModel } from "../src/state/hubActions";
import { claimSyncSeq, nextSyncSeq } from "../src/state/hubSync";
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
  });
});
