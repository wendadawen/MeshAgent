// R1-1C-ChatSidebarShell 专项回归测试：覆盖 P0-2/P0-3/P0-4、P1-1/P1-2/P1-3 与 P2-1/P2-2 全部修复项。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession as baseMakeSession, PROVIDERS } from "../src/bridge/mockData";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { createEmptyHubState, ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { ProviderQuota, Session, Timeline, TurnEntry } from "../src/state/types";
import * as ui from "../src/state/ui";
import { AppShell } from "../src/views/AppShell";
import { ChatView } from "../src/views/chat/ChatView";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { NewChat } from "../src/views/chat/NewChat";
import { resolveSessionQuota } from "../src/views/chat/QuotaPopover";
import { TopBar } from "../src/views/chat/TopBar";
import { TurnView } from "../src/views/chat/TurnView";
import { Composer } from "../src/views/composer/Composer";
import { formatModeToggleHint } from "../src/views/composer/ComposerActions";
import { ProcessCard } from "../src/views/settings/ProcessCard";
import { Sidebar } from "../src/views/sidebar/Sidebar";

function makeSession(overrides: Partial<Session> = {}): Session {
  return baseMakeSession({
    id: "p1",
    title: "主会话",
    cwd: "/repo",
    provider: "codex",
    model: "m1",
    permission: "ask",
    status: "idle",
    ...overrides,
  });
}

function makeTimeline(entries: TurnEntry[] = []): Timeline {
  return {
    ...EMPTY_TIMELINE,
    entries,
    loaded: true,
    firstSeq: 1,
    lastSeq: 1,
  };
}

function stubMatchMedia(narrow: boolean) {
  vi.stubGlobal("matchMedia", () => ({
    matches: narrow,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }));
}

function mockCaps(overrides: Partial<ReturnType<typeof connection.capabilities>> = {}) {
  vi.spyOn(connection, "capabilities").mockReturnValue({
    platform: "macos",
    canStartLocalHub: false,
    canNativeNotify: false,
    nativeBackgroundNotify: false,
    canManageBatteryOptimization: false,
    canAutoUpdate: false,
    canScanQr: false,
    hasHardwareKeyboard: true,
    ...overrides,
  });
}

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  mockCaps();
  usePrefs.setState({ sideCollapsed: false, panelExpanded: false, panelMaximized: false });
  useMesh.setState({
    ...createEmptyHubState(),
    hubId: "hub-1",
    connection: {
      state: "connected",
      server: {
        node_id: "hub-1",
        name: "测试 Hub",
        version: "1",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "",
      },
      latestSeq: 0,
      latencyMs: 1,
      via: "lan",
      link: null,
    },
    providers: PROVIDERS,
    drafts: {},
    hubDrafts: {},
    toasts: [],
  });
});

afterEach(() => {
  cleanup();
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
    const invokeSpy = vi.spyOn(connection, "invoke").mockImplementation(async (req) => {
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
        {
          seq: 10,
          ts: 1990,
          session_id: child.id,
          event: { type: "text_delta", text: "后台处理中…" },
        },
        {
          seq: 11,
          ts: 2001,
          session_id: child.id,
          event: {
            type: "approval_requested",
            request: {
              id: "ap-2",
              session_id: child.id,
              tool_name: "bash",
              summary: "cargo test --lib",
              detail: "二次审批",
              created_at: 2001,
            },
          },
        },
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
      }),
    );

    // 模拟子会话提问升级给人工（request_escalated 推进 pendingVersion）。
    stage = 3;
    act(() => {
      ingest([
        {
          seq: 12,
          ts: 3001,
          session_id: child.id,
          event: { type: "request_escalated", request_id: "q-esc" },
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
    const invokeSpy = vi
      .spyOn(connection, "invoke")
      .mockResolvedValue({ type: "pending", approvals: [], questions: [] });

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

describe("P0-3 & P1-1: macOS 窄屏融顶栏与移除悬浮还原按钮", () => {
  it("macOS 窗口缩窄至 <=959px 时仍挂载 data-tauri-drag-region 拖拽区", () => {
    stubMatchMedia(true);
    mockCaps({ platform: "macos" });
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, narrowView: "chat" });

    const { container } = render(<AppShell />);
    const root = container.firstElementChild as HTMLElement;
    expect(root.getAttribute("data-platform")).toBe("macos");
    expect(root.getAttribute("data-narrow")).toBe("true");
    expect(container.querySelector("[data-tauri-drag-region]")).not.toBeNull();
  });

  it("Android 端不挂载 macOS 顶部拖拽区", () => {
    stubMatchMedia(true);
    mockCaps({ platform: "android", hasHardwareKeyboard: false });
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id, narrowView: "list" });

    const { container } = render(<AppShell />);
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
  it("窄屏 Sidebar 仅保留底部 SidebarFab，不再渲染顶部重复的「新建会话」主按钮", () => {
    const s1 = makeSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], activeId: s1.id });

    const { container } = render(<Sidebar narrow active onCollapse={() => {}} />);
    expect(container.querySelector('button[class*="newBtn"]')).toBeNull();
    const fabs = container.querySelectorAll('button[class*="fab"]');
    expect(fabs).toHaveLength(1);
    expect(fabs[0]?.getAttribute("aria-label")).toBe("新建会话");
  });

  it("无项目会话（cwd=null）输 @ 不打空 RPC；有项目会话点击候选项支持 onClick 插入路径", async () => {
    vi.useFakeTimers();
    const invokeSpy = vi.spyOn(connection, "invoke").mockResolvedValue({
      type: "workspace_search",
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
    vi.spyOn(connection, "invoke").mockResolvedValue({
      type: "dirs",
      current: "/repo",
      parent: "/",
      entries: [],
    });
    const { container } = render(
      <NewChat
        draft={{ key: "new-1", dir: "/repo", noDir: false }}
        narrow
        collapsed={false}
        onExpand={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /选择项目|repo/ }));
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
  it("打开 TopBar 的 SessionInfo 后，store 中会话进入运行态立即同步禁用压缩按钮", () => {
    vi.spyOn(connection, "invoke").mockResolvedValue({ type: "processes", processes: [] });
    const s1 = makeSession({
      id: "s-live",
      status: "idle",
      effort: "medium",
      context_tier: null,
    });
    useMesh.setState({ sessions: [s1], activeId: s1.id });

    render(<TopBar session={s1} narrow={false} collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: /会话与额度/ }));
    const compactBtn = screen.getByRole("button", { name: "压缩上下文" }) as HTMLButtonElement;
    expect(compactBtn.disabled).toBe(false);

    // 即使 TopBar 收到未变引用，SessionInfo 也通过 useSession(id) 直读最新状态。
    act(() => {
      useMesh.setState({
        sessions: [{ ...s1, status: "running", process_alive: true, effort: "high" }],
      });
    });
    expect(compactBtn.disabled).toBe(true);
    expect(screen.getByText("运行中")).toBeTruthy();
  });

  it("TurnView 向 ToolCard 与 ToolGroup 透传统一 writeClipboard 原生剪贴板", async () => {
    const copySpy = vi.spyOn(ui, "writeClipboard").mockResolvedValue(true);
    const turn: TurnEntry = {
      kind: "turn",
      key: "t-copy",
      ts: 1000,
      state: "done",
      error: null,
      finishedAt: 2000,
      durationMs: 1000,
      waitMs: 0,
      provider: "codex",
      model: "m1",
      usage: null,
      retry: null,
      compactFrom: null,
      genMs: 0,
      genEstTokens: 0,
      lastStreamAt: null,
      streamSamples: [],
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
    };

    render(<TurnView sessionId="s1" turn={turn} isLast />);
    fireEvent.click(screen.getByRole("button", { name: /终端/ }));
    fireEvent.click(screen.getByRole("button", { name: "复制输出" }));
    expect(copySpy).toHaveBeenCalledWith("hello-world");
  });

  it("QuotaPopover 仅认结构化 scope，不再靠旧 Hub 文案正则兜底", () => {
    const legacyQuotas: ProviderQuota[] = [
      {
        provider: "agy",
        logged_in: true,
        plan_label: "Antigravity",
        buckets: [
          { label: "Gemini · 5 小时", remaining_percent: 80, resets_at: null },
          { label: "Claude / GPT · 5 小时", remaining_percent: 10, resets_at: null },
        ],
      },
    ];
    // 无 scope 时按最小剩余回退（不再走字符串正则匹配 Gemini），验证旧正则兜底已移除。
    const summary = resolveSessionQuota(legacyQuotas, "agy", "gemini-4-neon");
    expect(summary?.remaining).toBe(10);
  });

  it("快捷键提示按平台展示 ⌘ / Ctrl 不暴露 Mod；ProcessCard 休眠行展示 context_tier", () => {
    expect(formatModeToggleHint("enter", "macos")).toBe("⌘Enter");
    expect(formatModeToggleHint("mod", "macos")).toBe("⇧⌘Enter");
    expect(formatModeToggleHint("enter", "windows")).toBe("Ctrl+Enter");
    expect(formatModeToggleHint("mod", "linux")).toBe("Ctrl+Shift+Enter");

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
    fireEvent.click(screen.getByRole("button", { name: "展开" }));
    expect(screen.getByText(/Opus 4\.6.*1M/)).toBeTruthy();
  });
});
