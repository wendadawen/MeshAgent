// views/chat 缺陷修复批次回归测试：覆盖滚动/搜索、回合与变更栏、协作面板、DecisionDock、TopBar、NewChat 与 SessionInfo。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import type { CollabChild, DirEntryInfo } from "../src/protocol";
import * as actions from "../src/state/actions";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Part, TurnEntry } from "../src/state/types";
import { writeClipboard } from "../src/state/ui";
import {
  ChatSearchBar,
  entrySearchText,
  findMatchingEntries,
} from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import {
  clearCollabViewMemory,
  Collaboration,
  CollaborationTab,
} from "../src/views/chat/Collaboration";
import { ReadOnlyEntry } from "../src/views/chat/CollabTurnBody";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { NewChat } from "../src/views/chat/NewChat";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { contextPercent, contextText, TopBar } from "../src/views/chat/TopBar";
import { collectTurnFileChanges } from "../src/views/chat/TurnChangesBar";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnMetricsInline } from "../src/views/chat/TurnTiming";
import { TurnView } from "../src/views/chat/TurnView";
import { UserMessage } from "../src/views/chat/UserMessage";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession, testTurn } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

vi.mock("../src/state/ui", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../src/state/ui")>();
  return { ...mod, writeClipboard: vi.fn().mockResolvedValue(true) };
});

beforeEach(() => {
  stubMatchMedia(false);
  clearCollabViewMemory();
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    connection: testConnectedState("h1", "Hub 1"),
    narrowView: "chat",
    providers: PROVIDERS,
    idleMinutes: 30,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("TurnChangesBar 路径与 ReDoS 防护", () => {
  it("BUG-300/301: 超长输出与候选路径在毫秒级完成，不触发回溯卡死", () => {
    const evilOutput = `in ${"a/".repeat(5000)}foo.ts` + " ".repeat(10_000) + "done";
    const start = performance.now();
    collectTurnFileChanges(
      [
        {
          kind: "tool",
          id: "t-redos",
          name: "edit_file",
          input: "x".repeat(45_000) + " (note)",
          output: evilOutput,
          ok: true,
          startedAt: 1,
          durationMs: 1,
        },
      ],
      "/repo",
    );
    expect(performance.now() - start).toBeLessThan(200);
  });

  it("BUG-482/483/484/785/786: 收录 write_to_file/filechange、路由组、$、空格与根文件，并拒绝 Done.", () => {
    const parts: Part[] = [
      {
        kind: "tool",
        id: "t1",
        name: "write_to_file",
        input: "Write app/(auth)/login/page.tsx",
        output: "Done.\n\nSuccess.",
        ok: true,
        startedAt: 1,
        durationMs: 2,
      },
      {
        kind: "tool",
        id: "t2",
        name: "filechange",
        input: "Edit src/routes/$types.ts",
        output: "Dockerfile",
        ok: true,
        startedAt: 2,
        durationMs: 2,
      },
      {
        kind: "tool",
        id: "t3",
        name: "edit_file",
        input: "Edit docs/My Notes.md starting at line 10",
        output: "",
        ok: true,
        startedAt: 3,
        durationMs: 2,
      },
    ];
    const summary = collectTurnFileChanges(parts, "/repo");
    const paths = summary.files.map((f) => f.path);
    expect(paths).toContain("app/(auth)/login/page.tsx");
    expect(paths).toContain("src/routes/$types.ts");
    expect(paths).toContain("Dockerfile");
    expect(paths).toContain("docs/My Notes.md");
    expect(paths).not.toContain("Done.");
    expect(paths).not.toContain("Success.");
    expect(paths).not.toContain("docs/My");
  });
});

describe("TurnView / UserMessage / TurnTiming / TurnFooter 修复", () => {
  it("BUG-026: searching 展开态下点击收起立即折叠且退搜后不锁死展开", () => {
    const longText = "甲".repeat(700);
    const view = render(<UserMessage entry={{ text: longText, images: [], ts: 1000 }} searching />);
    const collapseBtn = screen.getByRole("button", { name: "收起" });
    fireEvent.click(collapseBtn);
    expect(screen.getByRole("button", { name: "展开全部" })).toBeTruthy();
    view.rerender(
      <UserMessage entry={{ text: longText, images: [], ts: 1000 }} searching={false} />,
    );
    expect(screen.getByRole("button", { name: "展开全部" })).toBeTruthy();
  });

  it("BUG-485: 带 steer 插话的已定稿回合不把插话后的工具抽提到插话上方", () => {
    const turn: TurnEntry = testTurn({
      key: "t-steer",
      state: "done",
      finishedAt: 2000,
      parts: [
        {
          kind: "tool",
          id: "tool-1",
          name: "read",
          input: "a",
          output: "ok",
          ok: true,
          startedAt: 1,
          durationMs: 1,
        },
        { kind: "steer", id: "st-1", text: "补充要求", images: [], ts: 1200 },
        {
          kind: "tool",
          id: "tool-2",
          name: "edit",
          input: "POST_STEER_CMD",
          output: "ok",
          ok: true,
          startedAt: 2,
          durationMs: 1,
        },
        { kind: "text", id: "txt-1", text: "最终答复" },
      ],
    });
    const { container } = render(<TurnView sessionId="s1" turn={turn} isLast isChild={false} />);
    const text = container.textContent ?? "";
    expect(text.indexOf("补充要求")).toBeGreaterThanOrEqual(0);
    expect(text.indexOf("POST_STEER_CMD")).toBeGreaterThan(text.indexOf("补充要求"));
    expect(text.indexOf("最终答复")).toBeGreaterThan(text.indexOf("POST_STEER_CMD"));
  });

  it("BUG-488: 流式长思考块被搜索命中时渲染完整前段文本", () => {
    const early = "KEY_EARLY_MARKER ";
    const tail = "末".repeat(400);
    const turn = testTurn({
      key: "t-think",
      state: "live",
      parts: [{ kind: "think", id: "th-1", text: early + tail, ts: 1000 }],
    });
    render(
      <TurnView sessionId="s1" turn={turn} isLast isChild={false} activeSearchPartId="th-1" />,
    );
    expect(screen.getByText(/KEY_EARLY_MARKER/)).toBeTruthy();
  });

  it("BUG-775/776: 非有限数值防御、极低缓存命中显示 <1%、零输入缓存加前缀", () => {
    const badTurn = testTurn({
      key: "t-bad",
      state: "done",
      finishedAt: 5000,
      parts: [],
      usage: {
        input_tokens: Number.NaN,
        output_tokens: Number.POSITIVE_INFINITY,
        total_tokens: 0,
        cache_read_tokens: Number.NaN,
        cache_creation_tokens: 0,
      },
    });
    const { container } = render(
      <TurnMetricsInline
        turn={badTurn}
        finishedAt={5000}
        durationText="1s"
        stepsOpen={false}
        onToggleSteps={() => {}}
      />,
    );
    expect(container.textContent).not.toContain("NaN");
    expect(container.textContent).not.toContain("Infinity");

    const tinyHitTurn = testTurn({
      key: "t-tiny",
      state: "done",
      finishedAt: 5000,
      parts: [],
      usage: {
        input_tokens: 1000,
        output_tokens: 10,
        total_tokens: 1010,
        cache_read_tokens: 1,
        cache_creation_tokens: 0,
      },
    });
    render(
      <TurnMetricsInline
        turn={tinyHitTurn}
        finishedAt={5000}
        durationText="1s"
        stepsOpen={false}
        onToggleSteps={() => {}}
      />,
    );
    expect(screen.getByText("<1%")).toBeTruthy();
  });

  it("BUG-322/777: LiveTurnFooter 合并重叠等待区间、排除 deferred 提问并钳制负差值", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    const live = testTurn({
      key: "t-live",
      state: "live",
      ts: 0,
      parts: [
        {
          kind: "approval",
          id: "a1",
          ts: 1000,
          tool: "bash",
          command: "x",
          reason: null,
          decision: "allow",
          by: "human",
          resolvedAt: 5000,
          cancelled: false,
        },
        {
          kind: "approval",
          id: "a2",
          ts: 2000,
          tool: "bash",
          command: "y",
          reason: null,
          decision: "allow",
          by: "human",
          resolvedAt: 6000,
          cancelled: false,
        },
        {
          kind: "question",
          id: "q1",
          ts: 3000,
          items: [],
          deferred: true,
          answer: "ok",
          by: "human",
          resolvedAt: 9000,
          cancelled: false,
        },
        {
          kind: "approval",
          id: "a3",
          ts: 8000,
          tool: "bash",
          command: "z",
          reason: null,
          decision: "allow",
          by: "human",
          resolvedAt: 2000,
          cancelled: false,
        },
        { kind: "text", id: "txt", text: "hi" },
      ],
    });
    const { container } = render(<TurnFooter sessionId="s1" turn={live} isLast />);
    // 合并后等待区间为 [1000, 6000] = 5s，总耗时 10s - 5s = 5s（显示 0:05）。
    expect(container.textContent).toContain("0:05");
  });
});

describe("Collaboration / CollabTurnBody 修复", () => {
  it("BUG-790: ReadOnlyEntry 的 ToolCard 透传 onCopy={writeClipboard}", () => {
    const turn = testTurn({
      key: "rt1",
      parts: [
        {
          kind: "tool",
          id: "t1",
          name: "bash",
          input: "echo hi",
          output: "hello",
          ok: true,
          startedAt: 1,
          durationMs: 2,
        },
      ],
    });
    render(<ReadOnlyEntry parentId="p1" entry={turn} />);
    fireEvent.click(screen.getByRole("button", { name: /echo hi/i }));
    const copyBtn = screen.getByTitle("复制输出");
    fireEvent.click(copyBtn);
    expect(writeClipboard).toHaveBeenCalledWith("hello");
  });

  it("BUG-490: CollaborationTab 元数据兜底将已归档出错子会话归入历史而非活跃批次", () => {
    const parent = testSession({ id: "p1", title: "父会话" });
    const archivedErr = testSession({
      id: "c1",
      parent_id: "p1",
      title: "旧失败子会话",
      status: "error",
      archived: true,
    });
    const activeRun = testSession({
      id: "c2",
      parent_id: "p1",
      title: "活跃子会话",
      status: "running",
      archived: false,
    });
    useMesh.setState({ sessions: [parent, archivedErr, activeRun], collabs: {} });
    render(<CollaborationTab session={parent} />);
    expect(screen.getByText("活跃子会话")).toBeTruthy();
    expect(screen.getByRole("button", { name: /历史协作（1）/ })).toBeTruthy();
    expect(screen.queryByText("旧失败子会话")).toBeNull();
  });

  it("BUG-091/782: CollaborationPanel 记住展开子轮次并在收起后重置滚动坐标", () => {
    const parent = testSession({ id: "p2", title: "父" });
    const child: CollabChild = {
      child_id: "c-mem",
      title: "子任务",
      provider: "codex",
      model: "m1",
      status: "running",
      archived: false,
      turns: [
        {
          parent_id: "p2",
          child_id: "c-mem",
          turn_id: "ct1",
          round: 1,
          status: "done",
          start_seq: 1,
          end_seq: 2,
          summary: "ok",
          error: null,
          created_at: 1000,
          finished_at: 2000,
          handled_at: null,
        },
      ],
    };
    useMesh.setState({ sessions: [parent], collabs: { p2: [child] } });
    const view = render(<Collaboration session={parent} />);
    fireEvent.click(screen.getByRole("button", { name: /协作/ }));
    fireEvent.click(screen.getByText("子任务").closest("button")!);
    fireEvent.click(screen.getByRole("button", { name: /第 1 轮/ }));
    view.unmount();

    render(<Collaboration session={parent} />);
    expect(screen.getByRole("button", { name: /第 1 轮/ }).getAttribute("aria-expanded")).toBe(
      "true",
    );
  });
});

describe("DecisionDock 修复", () => {
  it("BUG-093/317/952: 跨 Hub 切换重置折叠态，异步旧时间戳子项不劫持当前卡片，过期报错静默", async () => {
    const pendingGate1 = deferred<never>();
    const pendingGate2 = deferred<never>();
    vi.spyOn(hubActions, "loadPending")
      .mockReturnValueOnce(pendingGate1.promise)
      .mockReturnValueOnce(pendingGate2.promise);
    const parent = testSession({ id: "p1", status: "waiting_approval" });
    const child = testSession({ id: "c1", parent_id: "p1", status: "waiting_approval" });
    const ownTurn = testTurn({
      key: "ot1",
      parts: [
        {
          kind: "approval",
          id: "req-1",
          ts: 5000,
          tool: "bash",
          command: "ls",
          reason: null,
          decision: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
        },
      ],
    });
    useMesh.setState({
      hubId: "h1",
      sessions: [parent, child],
      timelines: { p1: { ...EMPTY_TIMELINE, entries: [ownTurn], loaded: true } },
    });
    const view = render(<DecisionDock session={parent} />);
    fireEvent.click(screen.getByRole("button", { name: "收起待处理卡片" }));
    expect(screen.getByRole("button", { name: /展开/ })).toBeTruthy();

    // 切 Hub 且同 sessionId+requestId：折叠态应重置，旧 Hub loadPending 报错应被吞掉。
    act(() => {
      useMesh.setState({ hubId: "h2", connection: testConnectedState("h2", "Hub 2") });
    });
    view.rerender(<DecisionDock session={parent} />);
    expect(screen.queryByRole("button", { name: /展开/ })).toBeNull();

    await act(async () => {
      pendingGate1.reject(new Error("boom"));
      await Promise.resolve();
    });
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("BUG-326: 断网态禁用热键并拦截提交动作", () => {
    const decideSpy = vi.spyOn(actions, "decide").mockResolvedValue(true);
    const s1 = testSession({ id: "s1", status: "waiting_approval" });
    const turn = testTurn({
      key: "dt1",
      parts: [
        {
          kind: "approval",
          id: "ap-off",
          ts: 1000,
          tool: "bash",
          command: "pwd",
          reason: null,
          decision: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
        },
      ],
    });
    useMesh.setState({
      sessions: [s1],
      timelines: { s1: { ...EMPTY_TIMELINE, entries: [turn], loaded: true } },
      connection: { state: "disconnected", reason: null },
    });
    render(<DecisionDock session={s1} />);
    fireEvent.click(screen.getByRole("button", { name: "允许执行" }));
    expect(decideSpy).not.toHaveBeenCalled();
  });
});

describe("ChatView / ChatSearchBar / TopBar / NewChat / SessionInfo 修复", () => {
  it("BUG-865: 零 Hub 或离线空态主区禁用「新建会话」按钮", () => {
    useMesh.setState({ hubId: null, sessions: [], activeId: null, newChat: null });
    render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const btn = screen.getByRole("button", { name: "新建会话" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
  });

  it("BUG-495/784: 搜索文本包含本地化错误标题，且同回合 part 与 error 同时命中时都计数", () => {
    const errTurn = testTurn({
      key: "et1",
      state: "error",
      error: { code: "unknown", detail: "boom" },
      parts: [{ kind: "text", id: "p1", text: "boom happened" }],
    });
    expect(entrySearchText(errTurn)).toContain("boom");
    const hits = findMatchingEntries([errTurn], "boom");
    expect(hits).toHaveLength(2);
    expect(hits.map((h) => h.partId)).toEqual(["p1", "__turn_error__"]);
    render(
      <ChatSearchBar
        query="boom"
        matchCount={2}
        activeIndex={0}
        onChange={() => {}}
        onPrev={() => {}}
        onNext={() => {}}
        onClose={() => {}}
      />,
    );
    expect(screen.getByText("1 / 2")).toBeTruthy();
  });

  it("BUG-411/779: TopBar 钳制负数与 NaN 上下文数值", () => {
    const neg = testSession({ id: "neg", context_used: -5000, context_limit: 100_000 });
    expect(contextText(neg)).toBe("0 / 100k");
    expect(contextPercent(neg)).toBe(0);
    const nan = testSession({ id: "nan", context_used: Number.NaN, context_limit: 100_000 });
    expect(contextText(nan)).toBe("— / 100k");
    expect(contextPercent(nan)).toBeNull();
  });

  it("BUG-376: TopBar 标题编辑态切换 session.id 立即退出编辑且不误改新会话", () => {
    const s1 = testSession({ id: "s1", title: "旧会话" });
    const s2 = testSession({ id: "s2", title: "新会话" });
    const renameSpy = vi.spyOn(actions, "rename").mockResolvedValue(undefined);
    useMesh.setState({ sessions: [s1, s2] });
    const view = render(
      <TopBar session={s1} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "旧会话" }));
    expect(screen.getByDisplayValue("旧会话")).toBeTruthy();
    view.rerender(<TopBar session={s2} narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(renameSpy).not.toHaveBeenCalled();
  });

  it("BUG-218/324: 点击最近项目芯片校验期间锁住发送；宽窄屏切换不卸载重挂 Composer", async () => {
    const gate = deferred<{
      type: "dirs";
      current: string;
      parent: string | null;
      entries: DirEntryInfo[];
      selection_error?: string;
    }>();
    vi.spyOn(hubActions, "listDirs").mockReturnValue(gate.promise);
    const s1 = testSession({ id: "s1", cwd: "/repo/alpha" });
    useMesh.setState({ sessions: [s1], activeId: null });
    const draft = {
      key: "nc-1",
      dir: null,
      noDir: true,
      permission: "ask" as const,
      selected: undefined,
    };
    const view = render(
      <NewChat draft={draft} narrow={false} collapsed={false} onExpand={() => {}} />,
    );
    const textareaBefore = screen.getByRole("textbox");
    view.rerender(<NewChat draft={draft} narrow={true} collapsed={false} onExpand={() => {}} />);
    expect(screen.getByRole("textbox")).toBe(textareaBefore);

    fireEvent.click(screen.getByRole("button", { name: "alpha" }));
    await waitFor(() => expect(screen.getByText("正在校验项目目录…")).toBeTruthy());
    act(() => {
      gate.resolve({ type: "dirs", current: "/repo/alpha", parent: "/repo", entries: [] });
    });
    await waitFor(() =>
      expect(screen.getByText("将在「alpha」中使用", { exact: false })).toBeTruthy(),
    );
  });

  it("BUG-492/256: 已归档会话禁用 SessionInfo 进程启动按钮；后台隐藏跳过轮询", async () => {
    vi.useFakeTimers();
    const refreshSpy = vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue(undefined);
    const archived = testSession({
      id: "ar-1",
      archived: true,
      process_alive: false,
      status: "idle",
    });
    useMesh.setState({ sessions: [archived], processes: [] });
    render(<SessionInfo session={archived} />);
    const startBtn = screen.getByRole("button", { name: "启动" }) as HTMLButtonElement;
    expect(startBtn.disabled).toBe(true);

    refreshSpy.mockClear();
    const hiddenSpy = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    await act(async () => {
      vi.advanceTimersByTime(10_000);
    });
    expect(refreshSpy).not.toHaveBeenCalled();
    hiddenSpy.mockRestore();
  });
});
