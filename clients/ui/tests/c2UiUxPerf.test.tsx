// 第 2/3 轮交互体验、渲染性能与边界态回归测试（覆盖 P0/P1/P2 核心修复）。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { QuestionCard } from "../src/components/DecisionCards";
import { EditableText } from "../src/components/EditableText";
import { Dialog, Popover } from "../src/components/overlays";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { ToolCard } from "../src/components/ToolCard";
import * as actions from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { TurnEntry } from "../src/state/types";
import { ChatSearchBar, findMatchingEntryKeys } from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { TurnView } from "../src/views/chat/TurnView";
import { Composer } from "../src/views/composer/Composer";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { useDismiss, useSmoothText } from "../src/views/hooks";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { McpPage } from "../src/views/settings/MorePages";
import { SessionList } from "../src/views/sidebar/SessionList";
import { InboxMenu } from "../src/views/sidebar/SidebarMenus";
import { testConnectedState } from "./fixtures/bridge";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function baseTurn(overrides: Partial<TurnEntry> = {}): TurnEntry {
  return {
    kind: "turn",
    key: "turn-1",
    ts: 1000,
    parts: [],
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 0,
    waitMs: 0,
    provider: "codex",
    model: "gpt-5.6-sol",
    usage: null,
    retry: null,
    compactFrom: null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    ...overrides,
  };
}

beforeEach(() => {
  useMesh.setState({
    hubId: "h1",
    hubName: "Hub 1",
    connection: testConnectedState("h1", "Hub 1"),
    sessions: [],
    activeId: null,
    mode: "chat",
    narrowView: "chat",
    providers: PROVIDERS,
    autoCompact: {},
    idleMinutes: 30,
    processes: [],
    externalMcps: [],
    queues: {},
    drafts: {},
    timelines: {},
    sessionLoadErrors: {},
    pendingVersion: 0,
    toasts: [],
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("P0/P1 对话与浮层核心修复", () => {
  it("TurnView 审批与提问透传 Promise，请求在途时真正禁用按钮防双击", async () => {
    const decideGate = deferred<boolean>();
    const answerGate = deferred<boolean>();
    const decideSpy = vi.spyOn(actions, "decide").mockImplementation(() => decideGate.promise);
    const answerSpy = vi.spyOn(actions, "answer").mockImplementation(() => answerGate.promise);

    const turn = baseTurn({
      parts: [
        {
          kind: "approval",
          id: "ap-1",
          ts: 1000,
          tool: "bash",
          command: "rm -rf /tmp/x",
          reason: null,
          decision: null,
          by: "human",
          cancelled: false,
          resolvedAt: null,
        },
        {
          kind: "question",
          id: "q-1",
          ts: 1001,
          items: [
            {
              id: "i1",
              prompt: "请选择方案",
              options: [{ id: "o1", label: "方案A" }],
              multi_select: false,
            },
          ],
          answer: null,
          by: "human",
          awaitingParent: false,
          cancelled: false,
          deferred: false,
          resolvedAt: null,
        },
      ],
    });

    const s1 = makeSession({ id: "s1", title: "s1", provider: "codex", model: "m1", status: "waiting_approval" });
    useMesh.setState({ sessions: [s1], timelines: { s1: { ...EMPTY_TIMELINE, entries: [turn], loaded: true } } });
    render(<><TurnView sessionId="s1" turn={turn} isLast isChild={false} sessionProvider="codex" /><DecisionDock session={s1} /></>);

    const allowBtn = screen.getByRole("button", { name: "允许执行" }) as HTMLButtonElement;
    fireEvent.click(allowBtn);
    fireEvent.click(allowBtn);
    expect(decideSpy).toHaveBeenCalledTimes(1);
    expect(allowBtn.disabled).toBe(true);
    fireEvent.click(screen.getByRole("tab", { name: /提问 2/ }));
    const optBtn = screen.getByRole("button", { name: "方案A" }) as HTMLButtonElement;
    fireEvent.click(optBtn);
    fireEvent.click(optBtn);
    expect(answerSpy).toHaveBeenCalledTimes(1);
    expect(optBtn.disabled).toBe(true);
    await act(async () => { decideGate.resolve(true); answerGate.resolve(true); await Promise.resolve(); });
    await waitFor(() => expect(optBtn.disabled).toBe(false));
  });

  it("TurnFooter 忽略已取消的审批/提问，并在离线时禁用错误重试", () => {
    const cancelledWait = baseTurn({
      state: "live",
      parts: [
        {
          kind: "approval",
          id: "ap-c",
          ts: 1000,
          tool: "bash",
          command: "echo hi",
          reason: null,
          decision: null,
          by: "human",
          cancelled: true,
          resolvedAt: null,
        },
      ],
    });
    const { rerender } = render(
      <TurnFooter sessionId="s1" sessionProvider="codex" turn={cancelledWait} isLast />,
    );
    expect(screen.queryByText(/等待审批/)).toBeNull();

    useMesh.setState({ connection: { state: "disconnected", reason: null } });
    const errTurn = baseTurn({
      state: "error",
      finishedAt: 2000,
      durationMs: 1000,
      error: { code: "unknown", detail: "err" },
      retry: { text: "重发", images: [] },
    });
    rerender(<TurnFooter sessionId="s1" sessionProvider="codex" turn={errTurn} isLast />);
    const retryBtn = screen.getByRole("button", { name: "重试" }) as HTMLButtonElement;
    expect(retryBtn.disabled).toBe(true);
  });

  it("Dialog 与 Popover 按 LIFO 分发 Escape，一次按键仅关顶层 Popover；ChatSearchBar 存在 Popover 时放行 Escape", () => {
    const closeDialog = vi.fn();
    const closePop = vi.fn();
    const closeSearch = vi.fn();

    function Harness() {
      const ref = { current: null as HTMLDivElement | null };
      useDismiss(ref, true, closePop);
      return (
        <div
          ref={(el) => {
            ref.current = el;
          }}
        >
          <Popover placement="below-start">菜单内容</Popover>
        </div>
      );
    }

    const view = render(
      <Dialog title="外层弹窗" onClose={closeDialog}>
        <Harness />
      </Dialog>,
    );
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closePop).toHaveBeenCalledTimes(1);
    expect(closeDialog).not.toHaveBeenCalled();

    view.rerender(
      <>
        <Popover placement="below-start">顶层菜单</Popover>
        <ChatSearchBar
          query="abc"
          matchCount={1}
          activeIndex={0}
          onChange={() => {}}
          onPrev={() => {}}
          onNext={() => {}}
          onClose={closeSearch}
        />
      </>,
    );
    const input = screen.getByLabelText("搜索当前会话");
    fireEvent.keyDown(input, { key: "Escape" });
    expect(closeSearch).not.toHaveBeenCalled();
  });

  it("ChatView 窄屏下切到 panel 后系统返回不吞掉隐藏搜索栏", () => {
    const session = makeSession({
      id: "s1",
      title: "窄屏会话",
      provider: "codex",
      model: "gpt-5.6-sol",
    });
    useMesh.setState({
      sessions: [session],
      activeId: session.id,
      narrowView: "chat",
      timelines: {
        [session.id]: { ...EMPTY_TIMELINE, loaded: true },
      },
    });
    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    fireEvent.click(screen.getByTitle("搜索当前会话"));
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();

    act(() => {
      useMesh.setState({ narrowView: "panel" });
    });
    // 返回 false 表示 ChatView 未吞掉，交由 AppShell 处理 panel -> chat。
    expect(dispatchBack()).toBe(false);
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();
  });

  it("ToolCard 折叠头含 aria-expanded 且超长输出采用增量展开与纯文本回退", () => {
    const hugeOut = `+ok error\n`.repeat(8_000); // 80,000 chars > COLORIZE_MAX_CHARS
    render(<ToolCard name="shell" input="echo hi" output={hugeOut} ok duration="1s" />);
    const head = screen.getByRole("button", { name: /终端/ });
    expect(head.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(head);
    expect(head.getAttribute("aria-expanded")).toBe("true");
    const moreBtn = screen.getByRole("button", { name: /继续展开 · 已显示 2000/ });
    fireEvent.click(moreBtn);
    expect(screen.getByRole("button", { name: /继续展开 · 已显示 22000/ })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /继续展开 · 已显示 22000/ }));
    fireEvent.click(screen.getByRole("button", { name: /继续展开 · 已显示 42000/ }));
    // 超过 50,000 字符后不再生成着色 span 节点。
    const pre = document.querySelector("pre");
    expect(pre?.querySelectorAll("span").length ?? 0).toBe(0);
  });

  it("findMatchingEntryKeys 缓存结果准确且 remarkSafeMath 单行双 $$ 不互相吞并", () => {
    const entry = {
      kind: "user" as const,
      key: "u1",
      ts: 1,
      text: "Hello World",
      images: [],
    };
    expect(findMatchingEntryKeys([entry], "hello")).toEqual(["u1"]);
    expect(findMatchingEntryKeys([entry], "missing")).toEqual([]);
    const normalized = normalizeMathDelimiters("$$a$$ + $$b$$");
    expect(normalized).toBe("$$a$$ + $$b$$");
  });

  it("useSmoothText 在连续高频流式更新下不取消在途 rAF 且不截断 Emoji 代理对", () => {
    vi.useFakeTimers();
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    try {
      const { result, rerender } = renderHook(({ text, live }) => useSmoothText(text, live), {
        initialProps: { text: "", live: true },
      });
      rerender({ text: "你好😀世界abcdef", live: true });
      rerender({ text: "你好😀世界abcdefghijkl", live: true });
      expect(rafQueue.length).toBe(1);
      act(() => {
        rafQueue.shift()?.(16);
      });
      expect(result.current.length).toBeGreaterThan(0);
      expect(result.current.includes("\uFFFD")).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("P1/P2 离线保护、防重入、表单与键盘边界", () => {
  it("InboxMenu 离线时不调用 loadPending", () => {
    const loadSpy = vi.spyOn(hubActions, "loadPending").mockResolvedValue([]);
    useMesh.setState({
      connection: { state: "disconnected", reason: null },
      sessions: [
        makeSession({
          id: "s1",
          title: "待审批",
          provider: "codex",
          model: "gpt-5.6-sol",
          status: "waiting_approval",
        }),
      ],
    });
    render(<InboxMenu />);
    expect(loadSpy).not.toHaveBeenCalled();
  });

  it("SessionInfo 唤醒进程返回前不闪成「休眠中…」", async () => {
    const gate = deferred<void>();
    const wakeSpy = vi.spyOn(hubActions, "wakeSession").mockImplementation(() => gate.promise);
    vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue(undefined);
    const session = makeSession({
      id: "s-proc",
      title: "进程会话",
      provider: "codex",
      model: "gpt-5.6-sol",
      process_alive: false,
    });
    useMesh.setState({ sessions: [session], processes: [] });

    render(<SessionInfo session={session} />);
    const btn = screen.getByRole("button", { name: "启动" }) as HTMLButtonElement;
    fireEvent.click(btn);
    fireEvent.click(btn);
    expect(wakeSpy).toHaveBeenCalledTimes(1);
    expect(btn.textContent).toBe("启动中…");

    // 模拟 wakeSession 内部先 refreshProcesses 把 proc 置活。
    act(() => {
      useMesh.setState({
        processes: [
          {
            session_id: "s-proc",
            session_title: "s",
            provider: "codex",
            model: "gpt-5.6-sol",
            status: "idle",
            pid: 123,
            memory_bytes: 1024,
            started_at: Date.now() - 10_000,
            last_active_at: Date.now(),
          },
        ],
      });
    });
    expect(btn.textContent).toBe("启动中…");

    await act(async () => {
      gate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(btn.textContent).toBe("休眠"));
  });

  it("DirPicker 离线点击不清空已选目录并禁用导航按钮", () => {
    const onChange = vi.fn();
    useMesh.setState({
      connection: { state: "disconnected", reason: null },
      sessions: [
        makeSession({
          id: "s1",
          title: "目录会话",
          provider: "codex",
          model: "gpt-5.6-sol",
          cwd: "/tmp/proj",
        }),
      ],
    });
    render(<DirPicker initial={null} selected="/tmp/proj" onChange={onChange} />);
    // 挂载时未校验的新作用域会先清空一次缓存选择，随后离线点击导航不应再次清空或触发请求。
    onChange.mockClear();
    const chip = screen.getByRole("button", { name: "proj" }) as HTMLButtonElement;
    expect(chip.disabled).toBe(true);
    fireEvent.click(chip);
    expect(onChange).not.toHaveBeenCalled();
  });

  it("SessionList 切 Hub 复位分组归档确认态", () => {
    useMesh.setState({
      hubId: "h1",
      sessions: [
        makeSession({
          id: "s1",
          title: "会话1",
          provider: "codex",
          model: "gpt-5.6-sol",
          cwd: "/tmp/same",
        }),
      ],
    });
    render(<SessionList query="" narrow={false} />);
    fireEvent.click(screen.getByTitle("归档「same」全部 1 个会话"));
    expect(screen.getByRole("button", { name: "归档 1" })).toBeTruthy();

    act(() => {
      useMesh.setState({
        hubId: "h2",
        connection: testConnectedState("h2", "Hub 2"),
        sessions: [
          makeSession({
            id: "s2",
            title: "会话2",
            provider: "codex",
            model: "gpt-5.6-sol",
            cwd: "/tmp/same",
          }),
        ],
      });
    });
    expect(screen.queryByRole("button", { name: "归档 1" })).toBeNull();
  });

  it("McpPage 删除正在编辑的项后清空表单；AutoCompactSection 不被远端回写冲掉草稿", async () => {
    vi.spyOn(hubActions, "loadExternalMcps").mockResolvedValue(undefined);
    vi.spyOn(hubActions, "deleteExternalMcp").mockResolvedValue(true);
    useMesh.setState({
      externalMcps: [{ name: "fs", command: "npx", args: [], env: [] }],
    });
    const mcp = render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByPlaceholderText("名称")).toHaveProperty("value", "fs");
    fireEvent.click(screen.getByRole("button", { name: "删除" }));
    fireEvent.click(screen.getByRole("button", { name: "确认删除" }));
    await waitFor(() => {
      expect((screen.getByPlaceholderText("名称") as HTMLInputElement).value).toBe("");
    });
    mcp.unmount();

    useMesh.setState({ autoCompact: { codex: "900K" } });
    render(<AgentDetail kind="codex" onBack={() => {}} />);
    const input = screen.getByPlaceholderText(/900K/) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "80%" } });
    act(() => {
      useMesh.setState({ autoCompact: { codex: "700K" } });
    });
    expect(input.value).toBe("80%");
  });

  it("Composer.recallQueued 连点仅撤回并回填一次；ModelMenu 离线禁用写入按钮", async () => {
    const queuedItem = { id: "q1", text: "排队文本", images: [], queued_at: 100 };
    const cancelGate = deferred<typeof queuedItem | null>();
    const cancelSpy = vi
      .spyOn(actions, "cancelQueued")
      .mockImplementation(() => cancelGate.promise);
    const session = makeSession({
      id: "s-q",
      title: "排队会话",
      provider: "codex",
      model: "gpt-5.6-sol",
    });
    useMesh.setState({
      sessions: [session],
      queues: {
        [session.id]: [queuedItem],
      },
      drafts: { [session.id]: { text: "", images: [] } },
    });
    const comp = render(<Composer session={session} />);
    const recallBtn = comp.container.querySelector('button[title="撤回并编辑"]')!;
    fireEvent.click(recallBtn);
    fireEvent.click(recallBtn);
    expect(cancelSpy).toHaveBeenCalledTimes(1);
    await act(async () => {
      cancelGate.resolve(queuedItem);
      await Promise.resolve();
    });
    comp.unmount();

    useMesh.setState({ connection: { state: "disconnected", reason: null } });
    render(<ModelMenu session={session} busy={false} />);
    fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
    expect(
      (screen.getByRole("button", { name: "离线不可切换" }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("DecisionCards 重名选项按 id 区分且带 aria-pressed；SearchableSelect 禁用收起且 Tab 关闭", () => {
    const onAnswer = vi.fn();
    render(
      <QuestionCard
        items={[
          {
            id: "q1",
            prompt: "选一项",
            multi_select: true,
            options: [
              { id: "a1", label: "同名项" },
              { id: "a2", label: "同名项" },
            ],
          },
        ]}
        answer={null}
        by="human"
        cancelled={false}
        onAnswer={onAnswer}
      />,
    );
    const opts = screen.getAllByRole("button", { name: "同名项" });
    fireEvent.click(opts[0]!);
    expect(opts[0]!.getAttribute("aria-pressed")).toBe("true");
    expect(opts[1]!.getAttribute("aria-pressed")).toBe("false");

    const { rerender } = render(
      <SearchableSelect value="a" groups={[{ options: [{ value: "a", label: "甲" }] }]} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "甲" }));
    expect(document.querySelector("[data-ss-pop]")).not.toBeNull();
    fireEvent.keyDown(screen.getByPlaceholderText("搜索…"), { key: "Tab" });
    expect(document.querySelector("[data-ss-pop]")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "甲" }));
    expect(document.querySelector("[data-ss-pop]")).not.toBeNull();
    rerender(
      <SearchableSelect value="a" disabled groups={[{ options: [{ value: "a", label: "甲" }] }]} />,
    );
    expect(document.querySelector("[data-ss-pop]")).toBeNull();
  });

  it("EditableText 支持 Enter 进入编辑与 cancelTick 取消；AddHubDialog 提交中禁用取消", async () => {
    const onCommit = vi.fn();
    const { rerender } = render(<EditableText value="旧标题" onCommit={onCommit} cancelTick={0} />);
    const trigger = screen.getByRole("button", { name: "旧标题" });
    fireEvent.keyDown(trigger, { key: "Enter" });
    expect(screen.getByDisplayValue("旧标题")).toBeTruthy();
    rerender(<EditableText value="旧标题" onCommit={onCommit} cancelTick={1} />);
    expect(screen.queryByDisplayValue("旧标题")).toBeNull();

    const addGate = deferred<boolean>();
    vi.spyOn(hubActions, "addHub").mockImplementation(() => addGate.promise);
    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-test" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect((screen.getByRole("button", { name: "取消" }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => {
      addGate.resolve(false);
      await Promise.resolve();
    });
  });
});
