// 对话流视图回归测试：虚拟窗口与锚点数学、变更栏、回合与指标页脚、协作面板与 DecisionDock。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import type { CollabChild } from "../src/protocol";
import * as actions from "../src/state/actions";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Part, TurnEntry } from "../src/state/types";
import {
  clearCollabViewMemory,
  Collaboration,
  CollaborationTab,
} from "../src/views/chat/Collaboration";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { contextAlertAt } from "../src/views/chat/TopBar";
import { encodeChildDigest, parseChildDigest } from "../src/views/chat/decisionDockModel";
import { collectTurnFileChanges, TurnChangesBar } from "../src/views/chat/TurnChangesBar";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnMetricsInline } from "../src/views/chat/TurnTiming";
import { TurnView } from "../src/views/chat/TurnView";
import { UserMessage } from "../src/views/chat/UserMessage";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession, testTurn } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";
import { stubInvoke } from "./fixtures/invoke";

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
  stubInvoke().mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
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
      <UserMessage sessionId="s" entry={{ text: longText, images: [], ts: 1000 }} searching />,
    );
    fireEvent.click(screen.getByRole("button", { name: "收起" }));
    expect(screen.getByRole("button", { name: "展开全部" })).toBeTruthy();
    msgView.rerender(
      <UserMessage
        sessionId="s"
        entry={{ text: longText, images: [], ts: 1000 }}
        searching={false}
      />,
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
    expect(liveView.container.textContent).toContain("5s");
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

    const rej = stubInvoke().mockRejectedValue(new Error("boom"));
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
  it("归档出错子会话入历史，协作卡片重新挂载后保持展开", () => {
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
    memView.unmount();

    const remount = render(<Collaboration session={parent2} />);
    expect(screen.getByText("子任务")).toBeTruthy();
    remount.unmount();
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

describe("聊天里一眼看到的现状", () => {
  it("执行中页脚写耗时、速度与步数，没有速度时不占位", () => {
    vi.useFakeTimers();
    vi.setSystemTime(73_000);
    const tool = (id: string) => ({
      kind: "tool" as const,
      id,
      name: "shell",
      input: "ls",
      output: "",
      ok: true,
      durationMs: 10,
      startedAt: 2_000,
    });
    const turn = testTurn({
      key: "live-foot",
      ts: 1_000,
      state: "live",
      parts: [tool("t1"), tool("t2")],
      genMs: 2_000,
      genEstTokens: 84,
    });
    const view = render(<TurnFooter sessionId="s1" turn={turn} isLast />);
    expect(view.container.textContent).toBe("1m12s · ~42t/s · 2 步");
    view.rerender(
      <TurnFooter sessionId="s2" turn={{ ...turn, key: "k2", genMs: 0, genEstTokens: 0 }} isLast />,
    );
    act(() => void vi.advanceTimersByTime(1_000));
    expect(view.container.textContent).toBe("1m13s · 2 步");
  });

  it("只有思考没有工具的折叠行写出字数", () => {
    const turn = testTurn({
      key: "think-only",
      state: "done",
      finishedAt: 2_000,
      parts: [
        { kind: "think", id: "th", text: "想".repeat(1_800), ts: 1_000 },
        { kind: "text", id: "tx", text: "答复" },
      ],
    });
    render(<TurnView sessionId="s1" turn={turn} isLast />);
    expect(screen.getByRole("button", { name: "查看执行过程 · 思考 · 1.8k 字" })).toBeTruthy();
    expect(screen.getByText("思考 · 1.8k 字")).toBeTruthy();
  });

  it("上下文写出自动压缩点，警戒色按压缩点算", () => {
    const session = testSession({
      context_used: 130_000,
      context_limit: 200_000,
      auto_compact_threshold: 170_000,
    });
    expect(contextAlertAt(session)).toEqual({ warn: 63.75, err: 76.5 });
    expect(contextAlertAt({ ...session, auto_compact_threshold: undefined })).toEqual({
      warn: 75,
      err: 90,
    });
    render(<SessionInfo session={session} />);
    expect(screen.getByText("130.0k / 200k · 170k 时压缩")).toBeTruthy();
  });
});

describe("协作里一眼看到的现状", () => {
  const turn = (child: string, status: "running" | "done" | "error", error: string | null) => ({
    turn_id: `${child}-1`,
    parent_id: "s1",
    child_id: child,
    round: 1,
    status,
    start_seq: 1,
    end_seq: status === "running" ? null : 2,
    summary: "",
    error,
    handled_at: null,
    created_at: 1_000,
    finished_at: status === "running" ? null : 61_000,
  });
  const kid = (
    id: string,
    status: "idle" | "running" | "waiting_approval" | "error",
    turnStatus: "running" | "done" | "error",
    error: string | null = null,
  ): CollabChild => ({
    child_id: id,
    title: id,
    provider: "codex",
    model: "m1",
    status,
    archived: false,
    active_bg_tasks: 0,
    turns: [turn(id, turnStatus, error)],
  });

  it("主会话行写汇总；右侧栏只给出错与待处理的行留原因；完成行写耗时与多久前", () => {
    vi.useFakeTimers();
    vi.setSystemTime(61_000 + 8 * 60_000);
    const parent = testSession({ id: "s1" });
    useMesh.setState({
      sessions: [
        parent,
        testSession({
          id: "wait",
          parent_id: "s1",
          status: "waiting_approval",
          pending_summary: "git push",
        }),
      ],
      collabs: {
        s1: [
          kid("wait", "waiting_approval", "running"),
          kid("run", "running", "running"),
          kid("bad", "error", "error", "测试超时"),
          kid("ok", "idle", "done"),
        ],
      },
    });
    const view = render(<CollaborationTab session={parent} minimal />);
    const row = (id: string) => view.container.querySelector(`[data-collab-child="${id}"]`);
    expect(view.container.querySelector('[data-collab-parent="s1"]')?.textContent).toContain(
      "1 待处理 · 1 运行中 · 完成 1/4",
    );
    expect(row("wait")?.textContent).toContain("git push");
    expect(row("bad")?.textContent).toContain("测试超时");
    expect(row("ok")?.textContent).toBe("ok1m00s · 8m 前");
    expect(row("run")?.textContent).not.toContain("m1");
  });
});
