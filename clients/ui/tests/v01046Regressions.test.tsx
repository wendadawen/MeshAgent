// v0.10.46 专项回归测试：热更 Hub 版本误报、活跃计数、额度条随列表滚动、移动通知去重音、Claude 缓存 TTL 与用户发消息排序。

import { cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import type { ClientBridge } from "../src/bridge/interface";
import type { Command, Reply, Session } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { announceAlerts, bindNotifyPrefs } from "../src/state/notify";
import { usePrefs } from "../src/state/prefs";
import { useHubStatus } from "../src/state/selectors";
import { SessionBatch, mergeRestoredSessions } from "../src/state/sessionIndex";
import { DEFAULT_CLAUDE_CACHE_TTL, useMesh } from "../src/state/store";
import { useUpdater } from "../src/state/updater";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { resolveLocalActiveWork } from "../src/views/useUpdateAction";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testHubSettings,
  testServerInfo,
} from "./fixtures/bridge";
import { resetMeshState, testSession, testTimeline, testTurn } from "./fixtures/domain";

let stopConn: (() => void) | null = null;

afterEach(() => {
  stopConn?.();
  stopConn = null;
  cleanup();
  vi.restoreAllMocks();
});

beforeEach(() => {
  resetMeshState();
  useUpdater.setState({
    supported: false,
    checking: false,
    installing: false,
    actionPhase: null,
    dismissedVersion: null,
    state: { status: "idle", current: "" },
  });
});

describe("v0.10.46 专项回归", () => {
  it("纯前端热更后不因 UI 版本高于原生 Hub 版本而误报 Hub 旧版", () => {
    const { bridge } = createTestBridge({
      capabilities: { canStartLocalHub: true },
      listHubs: async () => [testHub("h1", "Mac")],
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "h1",
        embedded: true,
        appVersion: "0.10.43",
        autoUpgradePending: false,
      }),
    });
    stopConn = startConnection(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
      connection: testConnectedState("h1", "Mac", {
        server: testServerInfo("h1", "Mac", { version: "0.10.43" }),
      }),
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "h1",
        embedded: true,
        appVersion: "0.10.43",
        autoUpgradePending: false,
      },
    });
    useUpdater.setState((s) => ({ state: { ...s.state, current: "0.10.45" } }));
    const { result, rerender } = renderHook(() => useHubStatus());
    expect(result.current.localOutdated).toBeNull();

    // 当原生二进制确实升至 0.10.46 而运行中 Hub 仍为 0.10.43 时才提示旧版重启。
    useMesh.setState((s) => ({
      localHub: { ...s.localHub, appVersion: "0.10.46", autoUpgradePending: true },
    }));
    rerender();
    expect(result.current.localOutdated).toEqual({
      appVersion: "0.10.46",
      serverVersion: "0.10.43",
    });
  });

  it("resolveLocalActiveWork 本机在线信任实时会话且绝不混入远端 Hub 会话，正确累加后台命令任务", () => {
    // 本机 Hub 在线且会话已加载：stale localHub.activeSessions=3 不得虚报，仅统计实时 1 会话 + 2 后台命令。
    expect(
      resolveLocalActiveWork({
        isLocalHubActive: true,
        online: true,
        hasLoadedSessions: true,
        liveActiveSessions: 1,
        localHub: { supported: true, running: true, activeSessions: 3, activeBgTasks: 2 },
      }),
    ).toEqual({ sessionWork: 1, bgTasks: 2, activeWork: 3, localSessionsBusy: 1 });

    // 本机在线但所有会话刚结束，stale localHub.activeSessions=1 立即归零。
    expect(
      resolveLocalActiveWork({
        isLocalHubActive: true,
        online: true,
        hasLoadedSessions: true,
        liveActiveSessions: 0,
        localHub: { supported: true, running: true, activeSessions: 1, activeBgTasks: 0 },
      }),
    ).toEqual({ sessionWork: 0, bgTasks: 0, activeWork: 0, localSessionsBusy: 0 });

    // 当前在看远端 Hub（3 个远端活跃会话）：本机仅 0 个活跃会话，不得误把远端会话算到本机更新确认里。
    expect(
      resolveLocalActiveWork({
        isLocalHubActive: false,
        online: true,
        hasLoadedSessions: true,
        liveActiveSessions: 3,
        localHub: { supported: true, running: true, activeSessions: 0, activeBgTasks: 1 },
      }),
    ).toEqual({ sessionWork: 0, bgTasks: 1, activeWork: 1, localSessionsBusy: 0 });
  });

  it("QuotaStrip 渲染在侧栏可滚动列表容器内部，随会话列表一起滚动", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub")],
      connection: testConnectedState("h1", "Hub"),
      sessions: [testSession({ id: "s1", title: "会话 A" })],
      quotas: [
        {
          provider: "codex",
          logged_in: true,
          plan_label: "Plus",
          buckets: [{ label: "5 小时", remaining_percent: 88, resets_at: null }],
        },
      ],
    });
    const { container } = render(<Sidebar narrow={false} onCollapse={() => undefined} />);
    const quotaBtn = screen.getByTitle("查看三家厂商官方剩余额度明细");
    const sessionEl = container.querySelector('[data-session-id="s1"]');
    expect(sessionEl).not.toBeNull();
    // QuotaStrip 与 SessionList 共享同一个可滚动列表容器祖先。
    expect(quotaBtn.closest('[class*="list"]')).toBe(sessionEl?.closest('[class*="list"]'));
  });

  it("移动端原生后台通知已开启时不额外播放 Web Audio 提示音，避免单条通知响两声", () => {
    const audioCtor = vi.fn();
    vi.stubGlobal("AudioContext", audioCtor);
    usePrefs.setState((s) => ({ notify: { ...s.notify, done: true, sound: true } }));

    const { bridge: mobileBridge } = createTestBridge({
      capabilities: {
        canNativeNotify: true,
        nativeBackgroundNotify: true,
      },
      notify: vi.fn().mockResolvedValue(undefined),
    });

    announceAlerts(mobileBridge as ClientBridge, [
      {
        kind: "done",
        title: "测试",
        error: null,
        away: true,
        target: { hubId: "h1", sessionId: "s1", kind: "done" },
      },
    ]);
    expect(mobileBridge.notify).not.toHaveBeenCalled();
    const prefs = vi.fn().mockResolvedValue(undefined);
    mobileBridge.syncNotifyPrefs = prefs;
    const stop = bindNotifyPrefs(mobileBridge);
    usePrefs.getState().setNotify({ sound: false });
    expect(prefs.mock.calls[0]?.[0].sound).toBe(true);
    expect(prefs.mock.calls[1]?.[0].sound).toBe(false);
    stop();
    usePrefs.getState().setNotify({ sound: true });
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const notify = vi.fn().mockResolvedValue(undefined);
    const { bridge } = createTestBridge({
      capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
      notify,
    });
    announceAlerts(bridge, [{ kind: "done", title: "完成", away: true, error: null }]);
    expect(notify).toHaveBeenCalledTimes(1);
    expect(audioCtor).not.toHaveBeenCalled();
  });

  it("Claude 设置页可分别配置主会话与子代理 Prompt 缓存 TTL，会话信息只展示实际缓存用量", async () => {
    const claudeProvider = PROVIDERS.find((p) => p.kind === "claude")!;
    const updates: Array<Extract<Command, { type: "update_hub_settings" }>> = [];
    let settings = testHubSettings("Mac", {
      claude_cache_ttl: { main: "1h", subagent: "5m" },
    });
    const { bridge } = createTestBridge({
      listHubs: async () => [testHub("h1", "Mac")],
      getHubState: async () => testConnectedState("h1", "Mac"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_hub_settings") return { type: "hub_settings", ...settings };
        if (cmd.type === "update_hub_settings") {
          updates.push(cmd);
          settings = {
            ...settings,
            claude_cache_ttl: cmd.claude_cache_ttl ?? settings.claude_cache_ttl,
          };
          return { type: "hub_settings", ...settings };
        }
        return defaultHubReply(cmd, { name: "Mac", providers: [claudeProvider], settings });
      },
    });
    stopConn = startConnection(bridge);
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Mac")],
      connection: testConnectedState("h1", "Mac"),
      idleMinutes: 15,
      claudeCacheTtl: DEFAULT_CLAUDE_CACHE_TTL,
      providers: [claudeProvider],
    });

    render(<AgentDetail kind="claude" onBack={() => undefined} />);
    expect(screen.getByText("Prompt 缓存 TTL")).toBeTruthy();

    // 点击「主会话」行的 5m 按钮，提交主会话 5m、子代理保持 5m。
    const fiveMinBtns = screen.getAllByRole("button", { name: "5m" });
    expect(fiveMinBtns).toHaveLength(2);
    fireEvent.click(fiveMinBtns[0]!);
    await waitFor(() => {
      expect(updates).toHaveLength(1);
    });
    expect(updates[0]?.claude_cache_ttl).toEqual({ main: "5m", subagent: "5m" });

    cleanup();

    const tenMinAgo = Date.now() - 10 * 60_000;
    const mainSession = testSession({ id: "m1", provider: "claude", parent_id: null });
    const childSession = testSession({ id: "c1", provider: "claude", parent_id: "m1" });
    const cacheUsage = {
      input_tokens: 100,
      output_tokens: 20,
      total_tokens: 620,
      cache_read_tokens: 500,
      cache_creation_tokens: 0,
    };
    const cacheTurn = testTurn({
      key: "t1",
      ts: tenMinAgo - 1000,
      state: "done",
      finishedAt: tenMinAgo,
      durationMs: 1000,
      model: "claude-opus-4-6",
      provider: "claude",
      usage: cacheUsage,
      parts: [],
    });
    useMesh.setState({
      claudeCacheTtl: { main: "1h", subagent: "5m" },
      sessions: [mainSession, childSession],
      timelines: {
        m1: testTimeline([cacheTurn], { hasUsage: true, totalUsage: cacheUsage, turnCount: 1 }),
        c1: testTimeline([cacheTurn], { hasUsage: true, totalUsage: cacheUsage, turnCount: 1 }),
      },
    });

    const { rerender } = render(<SessionInfo session={mainSession} />);
    expect(screen.getByText("命中 500")).toBeTruthy();
    expect(screen.queryByText("缓存保鲜")).toBeNull();

    rerender(<SessionInfo session={childSession} />);
    expect(screen.queryByText("缓存保鲜")).toBeNull();
  });

  it("首页仅在 last_user_message_at 推进时上浮会话与项目分组，定时唤醒或工具更新 updated_at 不触发重排", () => {
    const sA: Session = testSession({
      id: "s-a",
      title: "项目A会话",
      cwd: "/work/proj-a",
      created_at: 100,
      updated_at: 200,
      last_user_message_at: 200,
    });
    const sB: Session = testSession({
      id: "s-b",
      title: "项目B会话",
      cwd: "/work/proj-b",
      created_at: 100,
      updated_at: 150,
      last_user_message_at: 150,
    });

    // 1. 初始按 last_user_message_at 降序：sA (200) 在前，sB (150) 在后。
    const merged = mergeRestoredSessions([], [sB, sA]);
    expect(merged.sessions.map((s) => s.id)).toEqual(["s-a", "s-b"]);

    // 2. 定时任务唤醒 sB 仅推进 updated_at=900，不改 last_user_message_at=150：排序必须纹丝不动！
    const batch1 = new SessionBatch(merged.sessions);
    batch1.upsert({ ...sB, updated_at: 900, status: "running" });
    const afterTimer = batch1.finish();
    expect(afterTimer.map((s) => s.id)).toEqual(["s-a", "s-b"]);

    // 3. 用户主动向 sB 发消息推进 last_user_message_at=1000：sB 立刻上浮到首位！
    const batch2 = new SessionBatch(afterTimer);
    batch2.upsert({ ...sB, updated_at: 1000, last_user_message_at: 1000 });
    const afterUserMsg = batch2.finish();
    expect(afterUserMsg.map((s) => s.id)).toEqual(["s-b", "s-a"]);
  });
});
