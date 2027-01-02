// 新建空白会话幂等/草稿隔离与模型切换乐观响应/连点合并/跨 Agent 作废综合回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, ProviderInfo, Reply, Session } from "../src/protocol";
import {
  openNewChat,
  selectSession,
  setModel,
  startChat,
  switchSessionAgent,
} from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { clearAllPendingModels } from "../src/state/modelSwitch";
import { usePrefs } from "../src/state/prefs";
import { ingest, restoreSessionList, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";
import { NewChat } from "../src/views/chat/NewChat";
import { Composer } from "../src/views/composer/Composer";
import { defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testEnvelope } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";
import { invokeMock, stubInvoke } from "./fixtures/invoke";

describe("新建空白会话幂等、草稿隔离与目录选择", () => {
  const previous = makeSession({
    id: "old",
    title: "另一个任务",
    provider: "agy",
    model: "gemini-2.5-pro",
  });
  const created = { ...previous, id: "new", title: "" };
  const input = {
    provider: previous.provider,
    model: previous.model,
    effort: null,
    fast: false,
    thinking: false,
    permission: previous.permission,
    dir: null,
  };
  const draft = { text: "这是第一条消息", images: [] };

  beforeEach(() => {
    resetMeshState({
      hubId: "hub",
      sessions: [previous],
      providers: PROVIDERS,
      activeId: previous.id,
      timelines: { new: { ...EMPTY_TIMELINE, loaded: true } },
      connection: testConnectedState("hub", "test", { latestSeq: 0, latencyMs: 0 }),
    });
    usePrefs.setState({ last: { permission: "auto", dir: null }, lastByHub: {} });
    stubInvoke().mockImplementation(async (c) => defaultHubReply(c));
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("空白聊天只在首次发送时创建；双击不会重复创建，重连列表不抢草稿", async () => {
    openNewChat({ noDir: true });
    const start = useMesh.getState().newChat!;
    restoreSessionList([previous]);
    expect(useMesh.getState().activeId).toBeNull();
    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: draft.text } });
    expect(invokeMock).not.toHaveBeenCalled();
    invokeMock.mockResolvedValueOnce({ type: "session", ...created });
    const send = screen.getByTitle("发送");
    fireEvent.click(send);
    fireEvent.click(send);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    expect(invokeMock).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({ type: "create_session", cwd: null, idempotency_key: start.id }),
    );
    expect(invokeMock.mock.calls[0]?.[0]).not.toHaveProperty("roster");
    expect(invokeMock).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({ type: "send_message", session_id: created.id, text: draft.text }),
    );
    expect(useMesh.getState().drafts[start.key]).toBeUndefined();
    expect(useMesh.getState().activeId).toBe(created.id);
    expect(useMesh.getState().modelPrefs.last_provider).toBe(created.provider);
    expect(usePrefs.getState().lastByHub["hub"]).toEqual({ permission: "auto", dir: null });
  });

  it("首发等待期间切换会话不串台；发送失败把原文留在新会话", async () => {
    openNewChat({ noDir: true });
    const { id } = useMesh.getState().newChat!;
    let resolve: (value: Reply) => void = () => undefined;
    invokeMock
      .mockImplementationOnce(
        () =>
          new Promise<Reply>((r) => {
            resolve = r;
          }),
      )
      .mockRejectedValueOnce(new Error("离线"));
    const pending = startChat(id, input, draft);
    useMesh.setState({ activeId: previous.id, newChat: null });
    resolve({ type: "session", ...created });
    expect(await pending).toBe(false);
    expect(invokeMock).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({ session_id: created.id, text: draft.text }),
    );
    expect(useMesh.getState().activeId).toBe(previous.id);
    expect(useMesh.getState().drafts[previous.id]).toBeUndefined();
    expect(useMesh.getState().drafts[created.id]).toMatchObject(draft);
  });

  it("新建暂离切回沿用原幂等键；建会话失败留稿可重发，成功发出后不再复活", async () => {
    openNewChat({ noDir: true });
    const { key, id } = useMesh.getState().newChat!;
    useMesh.setState({ drafts: { [key]: draft } });
    selectSession(previous.id);
    expect(useMesh.getState().newChat).toBeNull();

    openNewChat();
    expect(useMesh.getState().newChat?.id).toBe(id);

    invokeMock.mockRejectedValueOnce(new Error("临时失败"));
    expect(await startChat(id, input, draft)).toBe(false);
    expect(useMesh.getState().newChat?.id).toBe(id);
    expect(useMesh.getState().drafts[key]).toEqual(draft);

    invokeMock.mockResolvedValueOnce({ type: "session", ...created });
    expect(await startChat(id, input, draft)).toBe(true);
    expect(invokeMock).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({ type: "create_session", idempotency_key: id }),
    );
    openNewChat();
    expect(useMesh.getState().newChat?.id).not.toBe(id);
    expect(useMesh.getState().drafts[key]).toBeUndefined();
  });

  it("无项目会话不暴露内部沙箱路径，且无 currentLink 时仍允许自由切换需审批与全自动", () => {
    const noProject = makeSession({
      id: "no-proj",
      title: "闲聊",
      provider: "codex",
      model: "gpt-5.4",
      cwd: null,
      permission: "ask",
    });
    useMesh.setState({
      currentLink: null,
      sessions: [noProject],
      activeId: noProject.id,
      newChat: null,
      timelines: { [noProject.id]: { ...EMPTY_TIMELINE, loaded: true } },
    });
    const { container } = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(container.textContent).not.toContain(".meshagent/sessions");
    expect(container.textContent).not.toContain("/workspace");
    expect(container.textContent).toContain("无项目");
    const permBtn = screen.getByRole("button", { name: "当前权限：需审批，点击切换全自动" });
    expect((permBtn as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(permBtn);
    expect(invokeMock).toHaveBeenCalledWith({
      type: "set_session_permission",
      session_id: noProject.id,
      permission: "auto",
    });
  });

  it("新建会话页只有一行目录，点开菜单选最近项目", async () => {
    const projSession = makeSession({
      id: "s-proj",
      title: "DemoApp开发",
      provider: "agy",
      model: "gemini-2.5-pro",
      cwd: "/repo/DemoApp",
    });
    useMesh.setState({ sessions: [projSession] });
    openNewChat({ noDir: true });
    invokeMock.mockResolvedValueOnce({
      type: "dirs",
      current: "/repo/DemoApp",
      parent: "/repo",
      entries: [],
    });

    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);

    fireEvent.click(screen.getByRole("button", { name: "项目目录：无项目" }));
    const items = screen.getByRole("menu").querySelectorAll("button");
    expect([...items].map((el) => el.textContent)).toEqual([
      "DemoApp/repo/DemoApp",
      "无项目",
      "其他目录…",
    ]);
    fireEvent.click(screen.getByText("DemoApp"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith({ type: "list_dirs", path: "/repo/DemoApp" }),
    );
    expect(screen.queryByRole("dialog")).toBeNull();
    await waitFor(() => expect(useMesh.getState().newChat?.dir).toBe("/repo/DemoApp"));
    expect(useMesh.getState().newChat?.noDir).toBe(false);
  });

  it("没有可用 Agent 时说明原因并给去设置的按钮，点开即到 Agents 页", () => {
    useMesh.setState({ providers: PROVIDERS.map((p) => ({ ...p, available: false })) });
    openNewChat({ noDir: true });
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "去设置" }));
    expect(useMesh.getState()).toMatchObject({ mode: "settings", settingsPage: "agents" });
  });

  it("显式以无目录创建会话时清空 lastByHub.dir，不回写旧目录", async () => {
    usePrefs.getState().setLastForHub("hub", { permission: "auto", dir: "/repo/old" });
    openNewChat({ noDir: true });
    const { id } = useMesh.getState().newChat!;
    invokeMock.mockResolvedValueOnce({ type: "session", ...created, cwd: null });
    expect(await startChat(id, { ...input, dir: null }, draft)).toBe(true);
    expect(usePrefs.getState().lastByHub["hub"]).toEqual({ permission: "auto", dir: null });
  });
});

describe("模型切换乐观响应与连点合并", () => {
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

    fireEvent.click(composer.getByRole("button", { name: /Gemini 2\.5 Pro/ }));
    const panel = within(screen.getByRole("tabpanel"));
    fireEvent.click(panel.getByRole("button", { name: /Gemini 2\.5 Flash/ }));
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Flash/ })).toBeTruthy();
    expect(screen.getByText("gemini-2.5-flash")).toBeTruthy();
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ model: "gemini-2.5-flash" });

    fireEvent.click(panel.getByRole("button", { name: /Gemini 2\.5 Pro/ }));
    fireEvent.click(panel.getByRole("radio", { name: "low" }));
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();
    expect(screen.getByText("gemini-2.5-pro · low")).toBeTruthy();
    expect(sent).toHaveLength(1);

    ingest([
      testEnvelope(10, "s1", {
        type: "session_updated",
        session: { ...initial, title: "新标题", updated_at: 1500 },
      }),
    ]);
    rerender(<Composer session={useMesh.getState().sessions[0]!} />);
    expect(useMesh.getState().sessions[0]?.title).toBe("新标题");
    expect(composer.getByRole("button", { name: /Gemini 2\.5 Pro · low/ })).toBeTruthy();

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

describe("新建会话的目录行", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("目录写短路径，所选 Agent 额度低于 20% 时才显示剩余与重置时间", () => {
    const quota = (remaining_percent: number) => [
      {
        provider: "codex" as const,
        logged_in: true,
        plan_label: null,
        buckets: [
          {
            window_duration_mins: 300,
            label: "5 小时",
            remaining_percent,
            resets_at: Date.now() + 7_300_000,
          },
        ],
      },
    ];
    stubInvoke().mockReturnValue(new Promise(() => undefined));
    useMesh.setState({
      connection: testConnectedState("h1", "Hub 1"),
      providers: PROVIDERS.filter((p) => p.kind === "codex"),
      quotas: quota(4),
    });
    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-1", dir: "/home/u/code/mesh", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    expect(screen.getByRole("button", { name: "项目目录：~/code/mesh" })).toBeTruthy();
    expect(screen.getByText("4% · 5小时 · 2h后")).toBeTruthy();
    act(() => useMesh.setState({ quotas: quota(41) }));
    expect(screen.queryByText(/41%/)).toBeNull();
  });
});
