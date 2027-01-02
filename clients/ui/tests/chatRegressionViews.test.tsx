// 对话流视图回归测试：虚拟窗口与锚点数学、变更栏、回合与指标页脚、协作面板与 DecisionDock。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { CollabChild } from "../src/protocol";
import * as actions from "../src/state/actions";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Entry, Part, TurnEntry } from "../src/state/types";
import { writeClipboard } from "../src/state/ui";
import {
  alignToViewportAnchor,
  captureViewportAnchor,
  findSearchHitRect,
} from "../src/views/chat/chatViewportAnchor";
import { computeChatWindow, resolveChatWindow } from "../src/views/chat/chatWindow";
import { ChildRow } from "../src/views/chat/CollabRows";
import {
  clearCollabViewMemory,
  Collaboration,
  CollaborationTab,
} from "../src/views/chat/Collaboration";
import { ReadOnlyEntry } from "../src/views/chat/CollabTurnBody";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { encodeChildDigest, parseChildDigest } from "../src/views/chat/decisionDockModel";
import { collectTurnFileChanges, TurnChangesBar } from "../src/views/chat/TurnChangesBar";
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

const toolPart = (
  id: string,
  name: string,
  input: string,
  output = "ok",
  durationMs = 2,
): Part => ({ kind: "tool", id, name, input, output, ok: true, startedAt: 1, durationMs });

const approvalPart = (
  id: string,
  ts: number,
  command: string,
  decision: "allow" | null = "allow",
  resolvedAt: number | null = null,
): Part => ({
  kind: "approval",
  id,
  ts,
  tool: "bash",
  command,
  reason: null,
  decision,
  by: "human",
  resolvedAt,
  cancelled: false,
});

const makeEntries = (count: number): Entry[] =>
  Array.from({ length: count }, (_, i) =>
    testTurn({
      key: `e-${i}`,
      turnId: `t-${i}`,
      ts: 1000 + i * 1000,
      hasStart: true,
      state: "done",
      parts: [{ kind: "text", id: `p-${i}`, text: `msg-${i}` }],
      durationMs: 1000,
      finishedAt: 2000 + i * 1000,
    }),
  );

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
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("chatWindow 与视口锚点数学回归", () => {
  it("computeChatWindow 兜底 NaN/Infinity；resolveChatWindow 失效锚点与大幅跳滚不锁死旧窗", () => {
    const entries = makeEntries(80);
    const heights = new Map<string, number>();
    const rNaN = computeChatWindow(entries, heights, Number.NaN, 700, false, null);
    expect(rNaN.end).toBeGreaterThan(rNaN.start);
    const rInf = computeChatWindow(entries, heights, Number.POSITIVE_INFINITY, 700, false, null);
    expect(rInf.end).toBeGreaterThan(rInf.start);

    const base = {
      entries,
      heights,
      viewHeight: 700,
      narrow: false,
      anchorTail: false,
      windowFocus: null,
      freeReading: true,
      prevRange: { start: 0, end: 15, topPx: 0, bottomPx: 10_000 },
      prevVirtualized: true,
      prevLen: 80,
    };
    expect(
      resolveChatWindow({
        ...base,
        winTop: 0,
        winChanged: false,
        liveScrollTop: 18_000,
        anchorIndex: -1,
      }).start,
    ).toBeGreaterThan(15);
    expect(
      resolveChatWindow({
        ...base,
        winTop: 20_000,
        winChanged: true,
        liveScrollTop: 20_000,
        anchorIndex: 2,
      }).start,
    ).toBeGreaterThan(20);
  });

  it("同条目上方子块增高时子锚点精确回补 scrollTop；findSearchHitRect 无 mark 仍定位匹配区间", () => {
    const box = document.createElement("div");
    const flow = document.createElement("div");
    const entry = document.createElement("div");
    entry.dataset.entryKey = "e-1";
    const mermaid = document.createElement("div");
    const para = document.createElement("p");
    entry.append(mermaid, para);
    flow.append(entry);
    box.append(flow);

    Object.defineProperty(box, "scrollTop", { value: 500, writable: true, configurable: true });
    Object.defineProperty(box, "scrollHeight", { value: 3000, configurable: true });
    Object.defineProperty(box, "clientHeight", { value: 400, configurable: true });
    vi.spyOn(box, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 400, 400));
    vi.spyOn(entry, "getBoundingClientRect").mockReturnValue(new DOMRect(0, -200, 400, 800));
    vi.spyOn(mermaid, "getBoundingClientRect").mockReturnValue(new DOMRect(0, -200, 400, 150));
    vi.spyOn(para, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 20, 400, 120));

    const anchor = captureViewportAnchor(box, flow);
    expect(anchor?.sub).toBeTruthy();
    vi.spyOn(para, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 620, 400, 120));
    expect(alignToViewportAnchor(box, flow, anchor)).toBe(true);
    expect(box.scrollTop).toBe(1100);

    const host = document.createElement("div");
    host.textContent = "prefix target keyword suffix";
    const origCreateRange = document.createRange;
    const mockRange = {
      setStart: vi.fn(),
      setEnd: vi.fn(),
      getBoundingClientRect: () => new DOMRect(10, 420, 80, 18),
    };
    document.createRange = () => mockRange as unknown as Range;
    try {
      expect(findSearchHitRect(host, "keyword")?.top).toBe(420);
      expect(mockRange.setStart).toHaveBeenCalled();
    } finally {
      document.createRange = origCreateRange;
    }
  });
});

describe("TurnChangesBar 路径提取、ReDoS、BiDi 与大数钳制", () => {
  it("超长候选路径安全拒绝，精准收录特殊路径并过滤伪路径、BiDi 与超大变更计数", () => {
    const oversized = collectTurnFileChanges(
      [
        toolPart(
          "t-redos",
          "edit_file",
          "x".repeat(45_000) + " (note)",
          `in ${"a/".repeat(5000)}foo.ts` + " ".repeat(10_000) + "done",
          1,
        ),
      ],
      "/repo",
    );
    expect(oversized.files).toEqual([]);

    const parts: Part[] = [
      toolPart("t1", "write_to_file", "Write app/(auth)/login/page.tsx", "Done.\n\nSuccess."),
      toolPart("t2", "filechange", "Edit src/routes/$types.ts", "Dockerfile"),
      toolPart("t3", "edit_file", "Edit docs/My Notes.md starting at line 10", ""),
      toolPart(
        "t4",
        "edit_file",
        "Edit src/a.ts\nsrc/b.ts\nsrc/\u202eevil.ts",
        "Updated src/c.ts\n\npass/fail\n\nOK 1/2\nin src/huge.ts (+999999999999999999999/-0)",
      ),
    ];
    const paths = collectTurnFileChanges(parts, "/repo").files.map((f) => f.path);
    for (const expected of [
      "app/(auth)/login/page.tsx",
      "src/routes/$types.ts",
      "Dockerfile",
      "docs/My Notes.md",
      "src/a.ts",
      "src/b.ts",
    ]) {
      expect(paths).toContain(expected);
    }
    for (const forbidden of ["Done.", "Success.", "docs/My", "pass/fail", "OK 1/2"]) {
      expect(paths).not.toContain(forbidden);
    }

    render(<TurnChangesBar sessionId="s1" parts={parts} open onToggle={() => undefined} />);
    expect(screen.queryByText(/e\+21/i)).toBeNull();
    expect(screen.getAllByText("+999M+").length).toBeGreaterThanOrEqual(1);
    expect(document.body.textContent?.includes("\u202e")).toBe(false);
  });
});

describe("TurnView / UserMessage / TurnTiming / TurnFooter 回归", () => {
  it("UserMessage searching 展开收起不锁死；TurnView 保留 steer 顺序、搜索命中思考块与过滤负耗时", () => {
    const longText = "甲".repeat(700);
    const msgView = render(
      <UserMessage entry={{ text: longText, images: [], ts: 1000 }} searching />,
    );
    fireEvent.click(screen.getByRole("button", { name: "收起" }));
    expect(screen.getByRole("button", { name: "展开全部" })).toBeTruthy();
    msgView.rerender(
      <UserMessage entry={{ text: longText, images: [], ts: 1000 }} searching={false} />,
    );
    expect(screen.getByRole("button", { name: "展开全部" })).toBeTruthy();
    msgView.unmount();

    const steerTurn: TurnEntry = testTurn({
      key: "t-steer",
      state: "done",
      finishedAt: 2000,
      parts: [
        toolPart("tool-1", "read", "a", "ok", 1),
        { kind: "steer", id: "st-1", text: "补充要求", images: [], ts: 1200 },
        toolPart("tool-2", "edit", "POST_STEER_CMD", "ok", 1),
        { kind: "text", id: "txt-1", text: "最终答复" },
      ],
    });
    const steerView = render(<TurnView sessionId="s1" turn={steerTurn} isLast isChild={false} />);
    // 插话前后各收成一条，互不影响。
    const folds = screen.getAllByRole("button", { name: /查看执行过程 · 1 项操作/ });
    expect(folds).toHaveLength(2);
    expect(steerView.container.textContent).not.toContain("POST_STEER_CMD");
    fireEvent.click(folds[1]!);
    const text = steerView.container.textContent ?? "";
    expect(screen.getAllByRole("button", { name: /查看执行过程/ })).toHaveLength(1);
    expect(text.indexOf("补充要求")).toBeGreaterThanOrEqual(0);
    expect(text.indexOf("POST_STEER_CMD")).toBeGreaterThan(text.indexOf("补充要求"));
    expect(text.indexOf("最终答复")).toBeGreaterThan(text.indexOf("POST_STEER_CMD"));
    steerView.unmount();

    const thinkTurn = testTurn({
      key: "t-think",
      state: "live",
      parts: [
        { kind: "think", id: "th-1", text: "KEY_EARLY_MARKER " + "末".repeat(400), ts: 1000 },
      ],
    });
    const thinkView = render(
      <TurnView sessionId="s1" turn={thinkTurn} isLast isChild={false} activeSearchPartId="th-1" />,
    );
    expect(screen.getByText(/KEY_EARLY_MARKER/)).toBeTruthy();
    thinkView.unmount();

    const groupTurn = testTurn({
      key: "t-grp",
      state: "done",
      finishedAt: 5000,
      parts: [
        toolPart("tl-1", "read", "a.ts", "ok", 2000),
        toolPart("tl-2", "read", "b.ts", "ok", -5000),
      ],
    });
    render(<TurnView sessionId="s1" turn={groupTurn} isLast />);
    expect(screen.getByText(/2\.0s/)).toBeTruthy();
  });

  it("TurnMetricsInline 防御 NaN/Infinity、极低缓存显示 <1% 且准确展示 Anthropic 缓存命中率", () => {
    const renderMetrics = (input: number, output: number, cacheRead: number) =>
      render(
        <TurnMetricsInline
          turn={testTurn({
            key: `t-${input}-${cacheRead}`,
            state: "done",
            finishedAt: 5000,
            parts: [],
            usage: {
              input_tokens: input,
              output_tokens: output,
              total_tokens: input + output,
              cache_read_tokens: cacheRead,
              cache_creation_tokens: 0,
            },
          })}
          finishedAt={5000}
          durationText="1s"
          stepsOpen={false}
          onToggleSteps={() => undefined}
        />,
      );

    const bad = renderMetrics(Number.NaN, Number.POSITIVE_INFINITY, Number.NaN);
    expect(bad.container.textContent).not.toContain("NaN");
    expect(bad.container.textContent).not.toContain("Infinity");
    bad.unmount();

    const tiny = renderMetrics(1000, 10, 1);
    expect(screen.getByText("<1%")).toBeTruthy();
    tiny.unmount();

    renderMetrics(100, 50, 900);
    expect(screen.getByText("90%")).toBeTruthy();
  });

  it("TurnFooter 合并重叠等待区间、忽略 deferred 提问、捕获重试拒绝且报错展开随回合重置", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    const live = testTurn({
      key: "t-live",
      state: "live",
      ts: 0,
      parts: [
        approvalPart("a1", 1000, "x", "allow", 5000),
        approvalPart("a2", 2000, "y", "allow", 6000),
        {
          kind: "question",
          id: "q1",
          ts: 3000,
          items: [
            {
              id: "qi",
              prompt: "异步",
              options: [{ id: "o1", label: "A" }],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          deferred: true,
          answer: null,
          by: "human",
          awaitingParent: false,
          resolvedAt: null,
          cancelled: false,
        },
        approvalPart("a3", 8000, "z", "allow", 2000),
        { kind: "text", id: "txt", text: "hi" },
      ],
    });
    const liveView = render(<TurnFooter sessionId="s1" turn={live} isLast />);
    expect(liveView.container.textContent).toContain("0:05");
    expect(screen.queryByText(/等待回答/)).toBeNull();
    liveView.unmount();
    vi.useRealTimers();

    const longErr = "上游模型接口返回限流错误：当前组织配额已耗尽，请稍后重试。";
    const turnA = testTurn({
      key: "turn-err-1",
      parts: [],
      state: "error",
      finishedAt: 2_000,
      durationMs: 1_200,
      error: { code: "unknown", detail: longErr },
      retry: { text: "重发", images: [] },
    });
    const turnB = testTurn({
      key: "turn-err-2",
      parts: [],
      state: "error",
      finishedAt: 3_000,
      durationMs: 800,
      error: { code: "unknown", detail: "另一条错误" },
    });

    const rej = vi.spyOn(connection, "invoke").mockRejectedValue(new Error("boom"));
    const unhandled: unknown[] = [];
    const onUnhandled = (e: PromiseRejectionEvent) => unhandled.push(e.reason);
    window.addEventListener("unhandledrejection", onUnhandled);
    try {
      const errView = render(
        <TurnFooter sessionId="s1" sessionProvider="codex" turn={turnA} isLast />,
      );
      const errBtn = screen.getByRole("button", { name: new RegExp(longErr) });
      expect(errBtn.getAttribute("aria-expanded")).toBe("false");
      fireEvent.click(errBtn);
      expect(errBtn.getAttribute("aria-expanded")).toBe("true");
      expect(errBtn.className).toContain("errOpen");

      fireEvent.click(screen.getByRole("button", { name: "重试" }));
      await waitFor(() => expect(rej).toHaveBeenCalled());
      expect(unhandled).toHaveLength(0);

      errView.rerender(<TurnFooter sessionId="s1" sessionProvider="codex" turn={turnB} isLast />);
      expect(screen.getByRole("button", { name: /另一条错误/ }).getAttribute("aria-expanded")).toBe(
        "false",
      );
    } finally {
      window.removeEventListener("unhandledrejection", onUnhandled);
    }
  });
});

describe("Collaboration / CollabRows / DecisionDock 回归", () => {
  it("ReadOnlyEntry 透传复制、归档出错子会话入历史、协作记忆展开态且 ChildRow 容错未知状态与 Infinity", () => {
    const roView = render(
      <ReadOnlyEntry
        parentId="p1"
        entry={testTurn({ key: "rt1", parts: [toolPart("t1", "bash", "echo hi", "hello")] })}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /echo hi/i }));
    fireEvent.click(screen.getByTitle("复制输出"));
    expect(writeClipboard).toHaveBeenCalledWith("hello");
    roView.unmount();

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
    });
    useMesh.setState({ sessions: [parent, archivedErr, activeRun], collabs: {} });
    const tabView = render(<CollaborationTab session={parent} />);
    expect(screen.getByText("活跃子会话")).toBeTruthy();
    expect(screen.getByRole("button", { name: /历史协作（1）/ })).toBeTruthy();
    expect(screen.queryByText("旧失败子会话")).toBeNull();
    tabView.unmount();

    const parent2 = testSession({ id: "p2", title: "父" });
    const child: CollabChild = {
      child_id: "c-mem",
      title: "子任务",
      provider: "codex",
      model: "m1",
      status: "running",
      archived: false,
      active_bg_tasks: 0,
      turns: [
        {
          parent_id: "p2",
          child_id: "c-mem",
          turn_id: "ct1",
          round: 1,
          status: "done",
          start_seq: 1,
          end_seq: 2,
          error: null,
          created_at: 1000,
          finished_at: 2000,
          handled_at: null,
        },
      ],
    };
    useMesh.setState({ sessions: [parent2], collabs: { p2: [child] } });
    const memView = render(<Collaboration session={parent2} />);
    fireEvent.click(screen.getByRole("button", { name: /协作/ }));
    fireEvent.click(screen.getByText("子任务").closest("button")!);
    fireEvent.click(screen.getByRole("button", { name: /第 1 轮/ }));
    memView.unmount();

    const remount = render(<Collaboration session={parent2} />);
    expect(screen.getByRole("button", { name: /第 1 轮/ }).getAttribute("aria-expanded")).toBe(
      "true",
    );
    remount.unmount();

    const pRow = makeSession({ id: "p-row", title: "主会话", provider: "codex", model: "mock" });
    useMesh.setState({ sessions: [pRow] });
    render(
      <ul>
        <ChildRow
          hubId="h1"
          parent={pRow}
          child={{
            ...child,
            turns: [
              {
                ...child.turns[0]!,
                status: "future_unknown_state" as "done",
                created_at: Number.POSITIVE_INFINITY,
                finished_at: null,
              },
            ],
          }}
          open
          openTurns={{}}
          connected
          stopping={false}
          canOpen
          pageActive
          onToggleChild={() => undefined}
          onToggleTurn={() => undefined}
          onStopChild={() => undefined}
          onOpenChild={() => undefined}
        />
      </ul>,
    );
    expect(screen.getByText("未知")).toBeTruthy();
    expect(screen.queryByText("0ms")).toBeNull();
  });

  it("DecisionDock 跨 Hub 重置折叠态并静默过期报错、断网禁用审批，childDigest 防换行/NUL 注入", async () => {
    const parsed = parseChildDigest(
      encodeChildDigest([
        { id: "real-child", waiting: false, title: "正常\ninjected-id\x001\x00伪造审批" },
      ]),
    );
    expect(parsed.waitingChildIds).toBe("");
    expect(parsed.childTitleMap.has("injected-id")).toBe(false);
    expect(parsed.childTitleMap.get("real-child")).toBe("正常\ninjected-id\x001\x00伪造审批");

    const pendingGate1 = deferred<never>();
    const pendingGate2 = deferred<never>();
    vi.spyOn(hubActions, "loadPending")
      .mockReturnValueOnce(pendingGate1.promise)
      .mockReturnValueOnce(pendingGate2.promise);
    const parent = testSession({ id: "p1", status: "waiting_approval" });
    const child = testSession({ id: "c1", parent_id: "p1", status: "waiting_approval" });
    const ownTurn = testTurn({
      key: "ot1",
      parts: [approvalPart("req-1", 5000, "ls", null, null)],
    });
    useMesh.setState({
      hubId: "h1",
      sessions: [parent, child],
      timelines: { p1: { ...EMPTY_TIMELINE, entries: [ownTurn], loaded: true } },
    });
    const view = render(<DecisionDock session={parent} />);
    fireEvent.click(screen.getByRole("button", { name: "收起待处理卡片" }));
    expect(screen.getByRole("button", { name: /展开/ })).toBeTruthy();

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

    const decideSpy = vi.spyOn(actions, "decide").mockResolvedValue(true);
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    const approveBtn = screen.getByRole<HTMLButtonElement>("button", { name: "允许执行" });
    expect(approveBtn.disabled).toBe(true);
    fireEvent.click(approveBtn);
    expect(decideSpy).not.toHaveBeenCalled();
  });
});
