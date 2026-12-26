// v0.8.50 第二轮 fix2-ui-views-chat-composer 专项回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Entry, Part, TurnEntry } from "../src/state/types";
import {
  alignToViewportAnchor,
  captureViewportAnchor,
  findSearchHitRect,
} from "../src/views/chat/chatViewportAnchor";
import { computeChatWindow, resolveChatWindow } from "../src/views/chat/chatWindow";
import { ChildRow } from "../src/views/chat/CollabRows";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { encodeChildDigest, parseChildDigest } from "../src/views/chat/decisionDockModel";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { contextPercent, TopBar } from "../src/views/chat/TopBar";
import { collectTurnFileChanges, TurnChangesBar } from "../src/views/chat/TurnChangesBar";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { TurnMetricsInline } from "../src/views/chat/TurnTiming";
import { TurnView } from "../src/views/chat/TurnView";
import {
  applyAtMention,
  detectAtMention,
  FileMentionPopover,
} from "../src/views/composer/FileMentionPopover";
import { compressImageIfNeeded, verifyImageDecodable } from "../src/views/composer/imageCompress";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { QueueTray } from "../src/views/composer/QueueTray";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testTurn } from "./fixtures/domain";

function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) =>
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
}

beforeEach(() => {
  window.localStorage.clear();
  resetMeshState({
    hubId: "hub-a",
    providers: PROVIDERS,
    connection: testConnectedState("hub-a", "Hub A"),
  });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("chatWindow 与锚点数学回归", () => {
  it("V50-391: computeChatWindow 对 NaN/Infinity scrollTop 安全兜底不坍缩为单条", () => {
    const entries = makeEntries(60);
    const heights = new Map<string, number>();
    const rNaN = computeChatWindow(entries, heights, Number.NaN, 700, false, null);
    expect(rNaN.end).toBeGreaterThan(rNaN.start);
    const rInf = computeChatWindow(entries, heights, Number.POSITIVE_INFINITY, 700, false, null);
    expect(rInf.end).toBeGreaterThan(rInf.start);
  });

  it("V50-046: resolveChatWindow 在锚点失效且 liveScrollTop 越出旧窗口时不再复用 [0..15]", () => {
    const entries = makeEntries(80);
    const heights = new Map<string, number>();
    const range = resolveChatWindow({
      entries,
      heights,
      viewHeight: 700,
      narrow: false,
      anchorTail: false,
      windowFocus: null,
      freeReading: true,
      winTop: 0,
      winChanged: false,
      liveScrollTop: 18_000,
      anchorIndex: -1,
      prevRange: { start: 0, end: 15, topPx: 0, bottomPx: 10_000 },
      prevVirtualized: true,
      prevLen: 80,
    });
    expect(range.start).toBeGreaterThan(15);
  });

  it("V50-264: resolveChatWindow 在大幅跳滚时不强行把远端旧锚点扩入窗口", () => {
    const entries = makeEntries(80);
    const heights = new Map<string, number>();
    const range = resolveChatWindow({
      entries,
      heights,
      viewHeight: 700,
      narrow: false,
      anchorTail: false,
      windowFocus: null,
      freeReading: true,
      winTop: 20_000,
      winChanged: true,
      liveScrollTop: 20_000,
      anchorIndex: 2,
      prevRange: { start: 0, end: 15, topPx: 0, bottomPx: 10_000 },
      prevVirtualized: true,
      prevLen: 80,
    });
    expect(range.start).toBeGreaterThan(20);
  });

  it("V50-772: 同条目内上方子块异步增高时，子锚点精确回补 scrollTop", () => {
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

    // 模拟同条目上方 Mermaid 异步出图撑高 +600px（entry 顶边未变，para 下移 600px）。
    vi.spyOn(para, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 620, 400, 120));
    expect(alignToViewportAnchor(box, flow, anchor)).toBe(true);
    expect(box.scrollTop).toBe(1100);
  });

  it("V50-269: findSearchHitRect 无 <mark> 时仍能定位匹配文本区间", () => {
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
      const rect = findSearchHitRect(host, "keyword");
      expect(rect?.top).toBe(420);
      expect(mockRange.setStart).toHaveBeenCalled();
    } finally {
      document.createRange = origCreateRange;
    }
  });
});

describe("CollabRows / DecisionDock / TurnChangesBar / TurnFooter / TurnTiming / TurnView", () => {
  it("V50-854 / V50-866: 未知回合状态不崩溃，created_at=Infinity 不渲染 0ms", () => {
    const parent = makeSession({ id: "p1", title: "主会话", provider: "codex", model: "mock" });
    useMesh.setState({ sessions: [parent] });
    const badStatus = "future_unknown_state" as "done";
    render(
      <ul>
        <ChildRow
          hubId="hub-a"
          parent={parent}
          child={{
            child_id: "c1",
            title: "子任务",
            provider: "codex",
            model: "mock",
            status: "running",
            archived: false,
            turns: [
              {
                turn_id: "ct1",
                parent_id: "p1",
                child_id: "c1",
                round: 1,
                status: badStatus,
                summary: "进行中",
                error: null,
                start_seq: 1,
                end_seq: null,
                created_at: Number.POSITIVE_INFINITY,
                finished_at: null,
                handled_at: null,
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

  it("V50-970: childDigest 含 \\n 与 \\0 的标题不会注入伪造子会话 ID", () => {
    const digest = encodeChildDigest([
      { id: "real-child", waiting: false, title: "正常\ninjected-id\x001\x00伪造审批" },
    ]);
    const parsed = parseChildDigest(digest);
    expect(parsed.waitingChildIds).toBe("");
    expect(parsed.childTitleMap.has("injected-id")).toBe(false);
    expect(parsed.childTitleMap.get("real-child")).toBe("正常\ninjected-id\x001\x00伪造审批");
  });

  it("V50-031 / V50-032: 断连态下停靠审批与提问卡片按钮均禁用", () => {
    const s = makeSession({ id: "s-dec", title: "断连决策", provider: "codex", model: "mock" });
    useMesh.setState({
      sessions: [s],
      connection: { state: "disconnected", reason: null },
      timelines: {
        "s-dec": {
          ...EMPTY_TIMELINE,
          loaded: true,
          entries: [
            testTurn({
              key: "t-dec",
              state: "live",
              parts: [
                {
                  kind: "approval",
                  id: "apr-1",
                  ts: 1000,
                  tool: "execute",
                  command: "rm -rf /tmp/x",
                  reason: null,
                  decision: null,
                  by: "human",
                  resolvedAt: null,
                  cancelled: false,
                },
              ],
            }),
          ],
        },
      },
    });
    render(<DecisionDock session={s} />);
    const approveBtn = screen.getByRole("button", { name: /允许执行/ });
    expect(approveBtn).toHaveProperty("disabled", true);
  });

  it("V50-271 / V50-041 / V50-042 / V50-867: BiDi 过滤、多行输入、拒伪路径与大数钳制", () => {
    const parts: Part[] = [
      {
        kind: "tool",
        id: "t1",
        name: "edit_file",
        input: "Edit src/a.ts\nsrc/b.ts\nsrc/\u202eevil.ts",
        output:
          "Updated src/c.ts\n\npass/fail\n\nOK 1/2\nin src/huge.ts (+999999999999999999999/-0)",
        ok: true,
        startedAt: 1,
        durationMs: 2,
      },
    ];
    const summary = collectTurnFileChanges(parts, "/repo");
    const paths = summary.files.map((f) => f.path);
    expect(paths).toContain("src/a.ts");
    expect(paths).toContain("src/b.ts");
    expect(paths).not.toContain("pass/fail");
    expect(paths).not.toContain("OK 1/2");

    render(<TurnChangesBar sessionId="s1" parts={parts} open onToggle={() => undefined} />);
    expect(screen.queryByText(/e\+21/i)).toBeNull();
    expect(screen.getAllByText("+999M+").length).toBeGreaterThanOrEqual(1);
    expect(document.body.textContent?.includes("\u202e")).toBe(false);
  });

  it("V50-856 / V50-862 / V50-526 / V50-864: 拒绝捕获、deferred 提问、Anthropic 缓存与脏耗时过滤", async () => {
    const rej = vi.spyOn(connection, "invoke").mockRejectedValue(new Error("boom"));
    const unhandled: unknown[] = [];
    const onUnhandled = (e: PromiseRejectionEvent) => unhandled.push(e.reason);
    window.addEventListener("unhandledrejection", onUnhandled);
    try {
      const errTurn: TurnEntry = testTurn({
        key: "t-err",
        state: "error",
        finishedAt: 2000,
        parts: [],
        error: { code: "unknown", detail: "err" },
        retry: { text: "重发", images: [] },
      });
      render(<TurnFooter sessionId="s1" turn={errTurn} isLast />);
      fireEvent.click(screen.getByRole("button", { name: "重试" }));
      await waitFor(() => expect(rej).toHaveBeenCalled());
      expect(unhandled).toHaveLength(0);
    } finally {
      window.removeEventListener("unhandledrejection", onUnhandled);
    }

    cleanup();
    const liveTurn = testTurn({
      key: "t-live",
      state: "live",
      parts: [
        {
          kind: "question",
          id: "q-def",
          ts: Date.now() - 5000,
          items: [
            {
              id: "q1",
              prompt: "异步问题",
              options: [{ id: "opt-1", label: "A" }],
              multi_select: false,
            },
          ],
          deferred: true,
          answer: null,
          by: "human",
          awaitingParent: false,
          resolvedAt: null,
          cancelled: false,
        },
      ],
    });
    render(<TurnFooter sessionId="s1" turn={liveTurn} isLast />);
    expect(screen.queryByText(/等待回答/)).toBeNull();

    cleanup();
    const anthropicTurn = testTurn({
      key: "t-cache",
      state: "done",
      finishedAt: 5000,
      durationMs: 2000,
      parts: [],
      usage: {
        input_tokens: 100,
        output_tokens: 50,
        total_tokens: 150,
        cache_read_tokens: 900,
        cache_creation_tokens: 0,
      },
    });
    render(
      <TurnMetricsInline
        turn={anthropicTurn}
        finishedAt={5000}
        durationText="2s"
        stepsOpen={false}
        onToggleSteps={() => undefined}
      />,
    );
    expect(screen.getByText("90%")).toBeTruthy();

    cleanup();
    const groupTurn = testTurn({
      key: "t-grp",
      state: "done",
      finishedAt: 5000,
      parts: [
        {
          kind: "tool",
          id: "tl-1",
          name: "read",
          input: "a.ts",
          output: "ok",
          ok: true,
          startedAt: 1,
          durationMs: 2000,
        },
        {
          kind: "tool",
          id: "tl-2",
          name: "read",
          input: "b.ts",
          output: "ok",
          ok: true,
          startedAt: 2,
          durationMs: -5000,
        },
      ],
    });
    render(<TurnView sessionId="s1" turn={groupTurn} isLast />);
    expect(screen.getByText(/2\.0s/)).toBeTruthy();
  });
});

describe("TopBar / SessionInfo 回归", () => {
  it("V50-524 / V50-558: contextPercent 钳位至 100%，归档会话禁改名", () => {
    const over = makeSession({
      id: "s-over",
      title: "超额",
      provider: "codex",
      model: "mock",
      context_used: 125_000,
      context_limit: 100_000,
    });
    expect(contextPercent(over)).toBe(100);
    const archived = makeSession({
      id: "s-arch",
      title: "已归档",
      provider: "codex",
      model: "mock",
      archived: true,
    });
    render(
      <TopBar session={archived} narrow={false} collapsed={false} onExpand={() => undefined} />,
    );
    const titleEl = screen.getByText("已归档");
    fireEvent.click(titleEl);
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("V50-515 / V50-855: 未来时间戳不虚报缓存保鲜，到期后自动清除不再卡死 1s", () => {
    vi.useFakeTimers();
    try {
      const now = 1_000_000;
      vi.setSystemTime(now);
      const s = makeSession({
        id: "s-cache",
        title: "缓存测试",
        provider: "claude",
        model: "mock",
      });
      useMesh.setState({
        sessions: [s],
        timelines: {
          "s-cache": {
            ...EMPTY_TIMELINE,
            loaded: true,
            entries: [
              testTurn({
                key: "t-future",
                state: "done",
                finishedAt: now + 60_000,
                parts: [],
                usage: {
                  input_tokens: 10,
                  output_tokens: 10,
                  total_tokens: 20,
                  cache_read_tokens: 100,
                  cache_creation_tokens: 0,
                },
              }),
            ],
          },
        },
      });
      const view = render(<SessionInfo session={s} />);
      expect(screen.queryByText("缓存保鲜")).toBeNull();

      act(() => {
        useMesh.setState({
          timelines: {
            "s-cache": {
              ...EMPTY_TIMELINE,
              loaded: true,
              entries: [
                testTurn({
                  key: "t-exp",
                  state: "done",
                  finishedAt: now - (5 * 60_000 - 1000),
                  parts: [],
                  usage: {
                    input_tokens: 10,
                    output_tokens: 10,
                    total_tokens: 20,
                    cache_read_tokens: 100,
                    cache_creation_tokens: 0,
                  },
                }),
              ],
            },
          },
        });
      });
      view.rerender(<SessionInfo session={s} />);
      expect(screen.getByText("缓存保鲜")).toBeTruthy();
      act(() => {
        vi.advanceTimersByTime(2000);
      });
      expect(screen.queryByText("缓存保鲜")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("QueueTray / FileMentionPopover / ModelMenu / imageCompress 回归", () => {
  it("V50-003 / V50-614: commitEdit 同 tick 双击仅调一次 onEdit，Esc 阻止冒泡", async () => {
    const onEdit = vi.fn(() => new Promise<boolean>(() => undefined));
    render(
      <div
        onKeyDown={() => {
          throw new Error("Escape 不应冒泡出 QueueTray");
        }}
      >
        <QueueTray
          sessionId="s1"
          queue={[{ id: "q1", text: "原文", images: [], queued_at: 1 }]}
          held={false}
          interactive
          archived={false}
          onEdit={onEdit}
          onDelete={() => undefined}
          onResume={async () => true}
        />
      </div>,
    );
    fireEvent.click(screen.getByRole("button", { name: "编辑排队消息" }));
    const editor = screen.getByRole("textbox", { name: "编辑排队消息" });
    fireEvent.change(editor, { target: { value: "新文案" } });
    const saveBtn = screen.getByRole("button", { name: "保存" });
    fireEvent.click(saveBtn);
    fireEvent.click(saveBtn);
    expect(onEdit).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(editor, { key: "Escape" });
  });

  it("V50-273 / V50-285 / V50-385 / V50-386: BiDi 过滤、括号保留、空格路径与 listbox 归位", () => {
    expect(detectAtMention("@docs/需求 说明.md", 14)).toEqual({
      start: 0,
      end: 14,
      query: "docs/需求 说明.md",
    });
    expect(
      applyAtMention("fix @src/[a+b].ts next", { start: 4, end: 11, query: "src/[a+" }, "src/x.ts"),
    ).toEqual({ nextText: "fix @src/x.ts  next", nextCursor: 14 });
    const view = render(
      <FileMentionPopover
        query="a"
        matches={[{ path: "src/\u202ebad.ts", line: 12, preview: "hit" }]}
        loading={false}
        activeIndex={0}
        onHoverIndex={() => undefined}
        onSelect={() => undefined}
      />,
    );
    const lb = screen.getByRole("listbox");
    expect(lb.querySelector('[role="option"]')).toBeTruthy();
    expect(view.container.textContent?.includes("\u202e")).toBe(false);
    expect(view.container.textContent?.includes(":12")).toBe(true);
  });

  it("V50-520 / V50-932: 空模型厂商禁用；离线锁定厂商 tab", () => {
    const emptyProviders = PROVIDERS.map((p) =>
      p.kind === "claude" ? { ...p, available: true, models: [] } : p,
    );
    const s = makeSession({ id: "s-mm", title: "模型菜单", provider: "codex", model: "mock" });
    useMesh.setState({ providers: emptyProviders, sessions: [s] });
    const view = render(<ModelMenu session={s} busy={false} />);
    expect(screen.getByRole("tab", { name: "Claude Code" })).toHaveProperty("disabled", true);

    useMesh.setState({
      providers: PROVIDERS,
      connection: { state: "disconnected", reason: null },
    });
    view.rerender(<ModelMenu session={s} busy={false} onChoose={() => undefined} />);
    expect(screen.getByRole("tab", { name: "Claude Code" })).toHaveProperty("disabled", true);
  });

  it("V50-773: 解码失败时 verifyImageDecodable 返回 false 且 compressImageIfNeeded 返回 null", async () => {
    const orig = (globalThis as { createImageBitmap?: unknown }).createImageBitmap;
    (globalThis as { createImageBitmap?: unknown }).createImageBitmap = vi
      .fn()
      .mockRejectedValue(new Error("corrupt"));
    try {
      const corruptBig = new File([new Uint8Array(400 * 1024)], "bad.png", { type: "image/png" });
      expect(await verifyImageDecodable(corruptBig)).toBe(false);
      expect(await compressImageIfNeeded(corruptBig, "image/png")).toBeNull();
    } finally {
      (globalThis as { createImageBitmap?: unknown }).createImageBitmap = orig;
    }
  });
});
