// R1-1C-ChatSidebarShell 专项回归测试：覆盖 P0-2/P0-3/P0-4、P1-1/P1-2/P1-3 与 P2-1/P2-2 全部修复项。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { PROVIDERS } from "../src/bridge/mockData";
import { dispatchBack } from "../src/state/back";
import { setBridge } from "../src/state/rpc";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { ingest, useMesh } from "../src/state/store";
import type { Session, TurnEntry } from "../src/state/types";
import * as ui from "../src/state/ui";
import { AppShell } from "../src/views/AppShell";
import { ChatView } from "../src/views/chat/ChatView";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { NewChat } from "../src/views/chat/NewChat";
import { TopBar } from "../src/views/chat/TopBar";
import { TurnView } from "../src/views/chat/TurnView";
import { Composer } from "../src/views/composer/Composer";
import { ProcessCard } from "../src/views/settings/ProcessCard";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import {
  resetMeshState,
  testApprovalEvent,
  testEnvelope,
  testSession,
  testTimeline as makeTimeline,
  testTurn,
} from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";
import { stubInvoke } from "./fixtures/invoke";

const makeSession = (overrides: Partial<Session> = {}) =>
  testSession({ title: "主会话", model: "m1", ...overrides });

function mockCaps(overrides: Partial<ReturnType<typeof connection.capabilities>> = {}) {
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps(overrides));
}

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  mockCaps();
  usePrefs.setState({ sideCollapsed: false, panelExpanded: false, panelMaximized: false });
  resetMeshState({
    hubId: "hub-1",
    connection: testConnectedState("hub-1", "测试 Hub", { latestSeq: 0, latencyMs: 1 }),
    providers: PROVIDERS,
  });
});

afterEach(() => {
  cleanup();
  setBridge(null);
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("P0-2: DecisionDock 子会话待决冒泡单一真源与订阅收缩", () => {
  it("已加载子会话在后台产生非控制事件后触发二次审批与升级提问，仍经 loadPending 冒泡并原地提交", async () => {
    const parent = makeSession({ id: "parent", title: "主会话" });
    const child = makeSession({
      id: "child-1",
      parent_id: "parent",
      title: "重构子会话",
      status: "waiting_approval",
    });
    let stage: 1 | 2 | 3 = 1;
    const invokeSpy = stubInvoke().mockImplementation(async (req) => {
      if (req.type === "list_pending") {
        if (stage === 1) {
          return {
            type: "pending",
            approvals: [
              {
                id: "ap-1",
                session_id: child.id,
                tool_name: "bash",
                summary: "cargo check",
                detail: null,
                created_at: 1001,
              },
            ],
            questions: [],
          };
        }
        if (stage === 2) {
          return {
            type: "pending",
            approvals: [
              {
                id: "ap-2",
                session_id: child.id,
                tool_name: "bash",
                summary: "cargo test --lib",
                detail: "二次审批",
                created_at: 2001,
              },
            ],
            questions: [],
          };
        }
        return {
          type: "pending",
          approvals: [],
          questions: [
            {
              id: "q-esc",
              session_id: child.id,
              items: [
                {
                  id: "qi-1",
                  prompt: "是否覆盖迁移脚本？",
                  options: [{ id: "o1", label: "覆盖" }],
                  multi_select: false,
                  required: false,
                  allow_text: true,
                },
              ],
              deferred: false,
              awaiting_parent: false,
              created_at: 3001,
            },
          ],
        };
      }
      return { type: "ok" };
    });

    useMesh.setState({
      sessions: [parent, child],
      activeId: parent.id,
      timelines: {
        [parent.id]: makeTimeline([]),
        // 子会话此前已加载过时间线，后台流式输出会进入 pending 缓冲而不折叠进 timelines[child.id]。
        [child.id]: makeTimeline([]),
      },
    });

    render(<DecisionDock session={parent} />);
    expect(await screen.findByText("cargo check")).toBeTruthy();

    // 模拟已加载子会话在后台先产生非控制流式事件，再触发二次审批。
    stage = 2;
    act(() => {
      ingest([
        testEnvelope(10, child.id, { type: "text_delta", text: "后台处理中…" }, 1990),
        testEnvelope(
          11,
          child.id,
          testApprovalEvent("ap-2", child.id, {
            tool_name: "bash",
            summary: "cargo test --lib",
            detail: "二次审批",
            created_at: 2001,
          }),
          2001,
        ),
      ]);
    });

    expect(await screen.findByText("cargo test --lib")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "允许执行" }));
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith({
        type: "respond_approval",
        session_id: child.id,
        approval_id: "ap-2",
        decision: "allow",
        idempotency_key: expect.any(String),
      }),
    );

    // 子会话直接向用户提问（question_requested 推进 pendingVersion）。
    stage = 3;
    act(() => {
      ingest([
        {
          seq: 12,
          ts: 3001,
          session_id: child.id,
          event: {
            type: "question_requested",
            request: {
              id: "q-esc",
              session_id: child.id,
              items: [],
              deferred: false,
              awaiting_parent: false,
              created_at: 3001,
            },
          },
        },
      ]);
    });
    expect(await screen.findByText("是否覆盖迁移脚本？")).toBeTruthy();
    // 确认全程未盲目对子会话发起 get_session。
    expect(invokeSpy).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "get_session", session_id: child.id }),
    );
  });

  it("无关会话的时间线流式更新不会触发 DecisionDock 重复拉取 list_pending", async () => {
    const parent = makeSession({ id: "parent" });
    const other = makeSession({ id: "other", title: "其他会话", status: "running" });
    const invokeSpy = stubInvoke().mockResolvedValue({
      type: "pending",
      approvals: [],
      questions: [],
    });

    useMesh.setState({
      sessions: [parent, other],
      activeId: parent.id,
      timelines: {
        [parent.id]: makeTimeline([]),
        [other.id]: makeTimeline([]),
      },
    });
    render(<DecisionDock session={parent} />);
    act(() => {
      useMesh.setState((s) => ({
        timelines: { ...s.timelines, [other.id]: makeTimeline([]) },
      }));
    });
    expect(invokeSpy).not.toHaveBeenCalledWith(expect.objectContaining({ type: "list_pending" }));
  });
});

describe("P0-3 & P1-1: macOS 原生融顶栏零空白与移除旧 Tauri 拖拽条", () => {
  it("macOS 窗口缩窄至 <=959px 时保持 data-platform/data-narrow 标记且不再挂载遗留 data-tauri-drag-region", () => {
    stubMatchMedia(true);
    mockCaps({ platform: "macos" });
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, narrowView: "chat" });

    const { container } = render(<AppShell />);
    const root = container.firstElementChild as HTMLElement;
    expect(root.getAttribute("data-platform")).toBe("macos");
    expect(root.getAttribute("data-narrow")).toBe("true");
    expect(container.querySelector("[data-tauri-drag-region]")).toBeNull();
  });

  it("Android 端仅挂载 android 平台标识且无全屏标记", () => {
    stubMatchMedia(true);
    mockCaps({ platform: "android", hasHardwareKeyboard: false });
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, narrowView: "list" });

    const { container } = render(<AppShell />);
    const root = container.firstElementChild as HTMLElement;
    expect(root.getAttribute("data-platform")).toBe("android");
    expect(root.getAttribute("data-fullscreen")).toBeNull();
    expect(container.querySelector("[data-tauri-drag-region]")).toBeNull();
  });
});

describe("P0-4: ChatView Cmd/Ctrl+F 按工作区焦点归属放行", () => {
  it("焦点位于 data-workspace-panel 内时放行 Cmd+F 不打开对话搜索，焦点在对话区内则正常接管", () => {
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      timelines: { [s1.id]: makeTimeline([]) },
    });

    const { container } = render(
      <div>
        <ChatView narrow={false} collapsed={false} onExpand={() => {}} />
        <div data-workspace-panel="true">
          <button type="button">工作区预览</button>
        </div>
      </div>,
    );

    const panelBtn = screen.getByRole("button", { name: "工作区预览" });
    panelBtn.focus();
    const panelEv = new KeyboardEvent("keydown", {
      key: "f",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    panelBtn.dispatchEvent(panelEv);
    expect(panelEv.defaultPrevented).toBe(false);
    expect(screen.queryByLabelText("搜索当前会话")).toBeNull();

    // 焦点移回对话区后，Cmd+F 正常打开对话内搜索栏。
    const chatSection = container.querySelector("section") as HTMLElement;
    panelBtn.blur();
    const chatEv = new KeyboardEvent("keydown", {
      key: "f",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      chatSection.dispatchEvent(chatEv);
    });
    expect(chatEv.defaultPrevented).toBe(true);
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();
  });
});

describe("P1-2: 窄屏单新建入口、@提及门控与点击、NewChat Portal 目录选择器", () => {
  it("窄屏 Sidebar 在顶栏右侧保留唯一「新建会话」入口，不再渲染悬浮 FAB 或重复主按钮", () => {
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id });

    const { container } = render(<Sidebar narrow active onCollapse={() => {}} />);
    expect(container.querySelector('button[class*="newBtn"]')).toBeNull();
    expect(container.querySelector('button[class*="fab"]')).toBeNull();
    const topNewBtns = container.querySelectorAll('[class*="top"] button[aria-label="新建会话"]');
    expect(topNewBtns).toHaveLength(1);
    fireEvent.click(topNewBtns[0]!);
    expect(useMesh.getState().activeId).toBeNull();
    expect(useMesh.getState().newChat).not.toBeNull();
    expect(useMesh.getState().narrowView).toBe("chat");
  });

  it("无项目会话（cwd=null）输 @ 不打空 RPC；有项目会话点击候选项支持 onClick 插入路径", async () => {
    vi.useFakeTimers();
    const invokeSpy = stubInvoke().mockResolvedValue({
      type: "workspace_search",
      truncated: false,
      matches: [{ path: "src/app.ts", line: null, preview: null }],
    });

    const noProject = makeSession({ id: "s-no-cwd", cwd: null });
    const withProject = makeSession({ id: "s-cwd", cwd: "/repo" });
    useMesh.setState({ sessions: [noProject, withProject], activeId: noProject.id });

    const view = render(<Composer session={noProject} />);
    const input = screen.getByRole("textbox") as HTMLTextAreaElement;
    input.setSelectionRange(0, 0);
    fireEvent.change(input, { target: { value: "@app", selectionStart: 4 } });
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(screen.queryByRole("listbox", { name: "提及工作区文件" })).toBeNull();
    expect(invokeSpy).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "workspace_search_files" }),
    );

    view.rerender(<Composer session={withProject} />);
    const input2 = screen.getByRole("textbox") as HTMLTextAreaElement;
    fireEvent.change(input2, { target: { value: "@app", selectionStart: 4 } });
    await act(async () => {
      vi.advanceTimersByTime(150);
      await Promise.resolve();
    });
    const option = screen.getByRole("option", { name: /app\.ts/ });
    fireEvent.click(option);
    expect(input2.value).toBe("@src/app.ts ");
  });

  it("NewChat 目录选择器经 Portal 挂到 body 且响应 Android 返回键关闭", () => {
    stubInvoke().mockResolvedValue({
      type: "dirs",
      current: "/repo",
      parent: "/",
      entries: [],
    });
    const { container } = render(
      <NewChat
        draft={{ key: "new-chat", id: "new-1", dir: "/repo", noDir: false }}
        narrow
        collapsed={false}
        onExpand={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^项目目录/ }));
    fireEvent.click(screen.getByRole("menuitem", { name: "其他目录…" }));
    const dialog = screen.getByRole("dialog", { name: "选择项目目录" });
    expect(container.contains(dialog)).toBe(false);
    expect(document.body.contains(dialog)).toBe(true);

    let handled = false;
    act(() => {
      handled = dispatchBack();
    });
    expect(handled).toBe(true);
    expect(screen.queryByRole("dialog", { name: "选择项目目录" })).toBeNull();
  });
});

describe("P1-3 & P2-1/P2-2: SessionInfo 实时同步、原生剪贴板、非 Mac 快捷键与 ProcessCard 档位", () => {
  it("打开 TopBar 的 SessionInfo 后，store 中会话进入运行态立即收起压缩按钮", () => {
    stubInvoke().mockResolvedValue({ type: "processes", processes: [] });
    const s1 = makeSession({
      id: "s-live",
      status: "idle",
      effort: "medium",
      context_tier: null,
    });
    useMesh.setState({ sessions: [s1], activeId: s1.id });

    render(<TopBar session={s1} narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: /会话信息/ }));
    const compactBtn = screen.getByRole("button", { name: "压缩上下文" }) as HTMLButtonElement;
    expect(compactBtn.disabled).toBe(false);

    // 即使 TopBar 收到未变引用，SessionInfo 也通过 useSession(id) 直读最新状态。
    act(() => {
      useMesh.setState({
        sessions: [{ ...s1, status: "running", process_alive: true, effort: "high" }],
      });
    });
    expect(screen.queryByRole("button", { name: "压缩上下文" })).toBeNull();
    expect(screen.getAllByText("运行中")).toHaveLength(1);
  });

  it("TurnView 向 ToolCard 与 ToolGroup 透传统一 writeClipboard 原生剪贴板", async () => {
    const copySpy = vi.spyOn(ui, "writeClipboard").mockResolvedValue(true);
    const turn: TurnEntry = testTurn({
      key: "t-copy",
      state: "done",
      finishedAt: 2000,
      durationMs: 1000,
      model: "m1",
      parts: [
        {
          kind: "tool",
          id: "tool-1",
          name: "bash",
          input: "echo hello",
          output: "hello-world",
          ok: true,
          startedAt: 1000,
          durationMs: 50,
        },
      ],
    });

    render(<TurnView sessionId="s1" turn={turn} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /终端/ }));
    fireEvent.click(screen.getByRole("button", { name: "复制输出" }));
    expect(copySpy).toHaveBeenCalledWith("hello-world");
  });

  it("ProcessCard 休眠行展示 context_tier", () => {
    const sleeping = makeSession({
      id: "s-sleep",
      title: "百万上下文会话",
      provider: "claude",
      model: "claude-opus-4-6",
      context_tier: "1m",
      process_alive: false,
    });
    useMesh.setState({
      sessions: [sleeping],
      processes: [],
      providers: [
        {
          ...PROVIDERS[0]!,
          kind: "claude",
          label: "Claude Code",
          models: [
            {
              id: "claude-opus-4-6",
              label: "Opus 4.6",
              context_tiers: ["200k", "1m"],
              default_effort: null,
              default_thinking: false,
              default_context_tier: "200k",
              efforts: [],
              supports_fast: false,
              supports_thinking: false,
              supports_image: true,
            },
          ],
        },
      ],
    });
    render(<ProcessCard online />);
    fireEvent.click(screen.getByRole("button", { name: /^已休眠会话/ }));
    expect(screen.getByText(/Opus 4\.6.*1M/)).toBeTruthy();
  });

  it("AppShell 先于通信桥挂载时，桥接就绪后仍能自动同步初始全屏态与后续全屏切换", async () => {
    let emitFs: ((v: boolean) => void) | null = null;
    const base = createMockBridge();
    const macBridge = {
      ...base,
      capabilities: {
        ...base.capabilities,
        platform: "macos" as const,
      },
      isFullScreen: async () => true,
      onFullScreenChange: (listener: (v: boolean) => void) => {
        emitFs = listener;
        return () => {
          emitFs = null;
        };
      },
    };
    const { container } = render(<AppShell />);
    const root = container.firstElementChild as HTMLElement;
    expect(root.getAttribute("data-fullscreen")).toBeNull();

    const stop = connection.startConnection(macBridge);
    try {
      await waitFor(() => expect(root.getAttribute("data-fullscreen")).toBe("true"));
      expect(root.getAttribute("data-platform")).toBe("macos");
      act(() => {
        emitFs?.(false);
      });
      expect(root.getAttribute("data-fullscreen")).toBeNull();
      act(() => {
        emitFs?.(true);
      });
      expect(root.getAttribute("data-fullscreen")).toBe("true");
    } finally {
      stop();
    }
  });
});
