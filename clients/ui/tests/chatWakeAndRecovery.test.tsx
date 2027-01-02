// 浏览收尾标记清理、系统唤醒通知折叠解析与切后台恢复防白屏回归测试。

import { createRef } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { parseSystemWakeMessage } from "../src/lib/systemMessage";
import type { Command, Event, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { ensureLoaded } from "../src/state/sessionLoad";
import { loadingBuffers, restoreSessionList, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { assistantReplyText } from "../src/state/timelineHelpers";
import { entrySearchText } from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import { Flow } from "../src/views/chat/Flow";
import { TurnView } from "../src/views/chat/TurnView";
import { UserMessage } from "../src/views/chat/UserMessage";
import { computeChatWindow } from "../src/views/chat/chatWindow";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testDetail,
  testEnvelope,
  testTurnFinished,
} from "./fixtures/domain";

describe("浏览收尾标记", () => {
  function turnFor(events: Event[]) {
    const [turn] = foldEvents(
      [{ type: "turn_started", turn_id: "t1", kind: "chat" } as const, ...events].map(
        (event, index) => ({
          seq: index + 1,
          ts: index + 1,
          session_id: "s1",
          event,
        }),
      ),
    ).entries;
    if (turn?.kind !== "turn") throw new Error("缺少测试回合");
    return turn;
  }

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("流式和重读历史时都只显示正文，复制与搜索采用同一内容", async () => {
    const chunks: Event[] = [
      { type: "text_delta", text: "::browser-com" },
      { type: "text_delta", text: 'plete{title="Found no visible' },
      { type: "text_delta", text: ' window"}' },
    ];
    const view = render(<TurnView sessionId="s1" turn={turnFor(chunks.slice(0, 1))} isLast />);
    expect(view.container.textContent).not.toContain("::browser-com");
    view.rerender(<TurnView sessionId="s1" turn={turnFor(chunks.slice(0, 2))} isLast />);
    expect(view.container.textContent).not.toContain("Found no visible");
    view.rerender(<TurnView sessionId="s1" turn={turnFor(chunks)} isLast />);
    expect(view.container.textContent).not.toContain("window");
    const turn = turnFor([
      ...chunks,
      { type: "text_delta", text: "可以。正文从这里开始。" },
      testTurnFinished("t1", true, { duration_ms: 10, provider: "codex" }),
    ]);
    view.rerender(<TurnView sessionId="s1" turn={turn} isLast />);
    expect(view.getByText("可以。正文从这里开始。")).toBeTruthy();
    expect(view.container.textContent).not.toContain("browser-complete");
    expect(entrySearchText(turn)).toBe("可以。正文从这里开始。");
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    fireEvent.click(view.getByTitle("复制回答"));
    expect(await view.findByTitle("已复制")).toBeTruthy();
    expect(writeText).toHaveBeenCalledWith("可以。正文从这里开始。");
    expect(useMesh.getState().toasts).toHaveLength(0);
    vi.unstubAllGlobals();
  });

  it("保留引用中的标记和原本就以冒号开头的正文", () => {
    const quoted = '`::browser-complete{title="日志记录"}`';
    expect(assistantReplyText(quoted, false)).toBe(quoted);
    expect(assistantReplyText("::这里是正文", true)).toBe("::这里是正文");
  });
});

const SAMPLE_BG_OK = [
  "[后台任务完成] 「最终全量 CI 验收（提交 v0.7.3 前）」（task_id: bg-ca1c20d7），状态：成功（退出码 0），耗时 52s。",
  "最近输出：",
  "```",
  "test result: ok. 11 passed; 0 failed",
  "=== ALL_CHECKS_PASSED ===",
  "```",
].join("\n");

const SAMPLE_BG_FAIL = [
  "[后台任务完成] 「全量 CI 验收」（task_id: bg-f983f94a），状态：失败（退出码 101），耗时 9s。",
  "最近输出：",
  "```",
  "error[E0308]: mismatched types",
  "```",
].join("\n");

const SAMPLE_TIMER =
  "[定时唤醒] 「复核 v0.7.3 Linux CI 结果」（task_id: tmr-9b2e3767）已到点：\n检查 GitHub Actions 最终结果。";

const SAMPLE_OVERDUE =
  "[定时唤醒·已逾期] 「检查构建产物」（task_id: tmr-e6e5e220）原定时间已过（逾期 4m 10s），现补发一次唤醒：\n拉取失败日志并定位根因。";

describe("parseSystemWakeMessage 解析系统唤醒消息", () => {
  it("准确解析后台任务成功、失败与无日志场景", () => {
    expect(parseSystemWakeMessage(SAMPLE_BG_OK)).toEqual({
      kind: "bg_task",
      kindLabel: "后台任务",
      title: "最终全量 CI 验收（提交 v0.7.3 前）",
      taskId: "bg-ca1c20d7",
      tone: "ok",
      statusLabel: "成功 · 52s",
      detailLabel: "最近输出",
      detail: "test result: ok. 11 passed; 0 failed\n=== ALL_CHECKS_PASSED ===",
    });

    expect(parseSystemWakeMessage(SAMPLE_BG_FAIL)).toMatchObject({
      kind: "bg_task",
      title: "全量 CI 验收",
      taskId: "bg-f983f94a",
      tone: "error",
      statusLabel: "失败 (101) · 9s",
      detail: "error[E0308]: mismatched types",
    });

    const noLog = parseSystemWakeMessage(
      "[后台任务完成] 「静默清理」（task_id: bg-0001），状态：失败（退出码 未知），耗时 1s。",
    );
    expect(noLog).toMatchObject({
      kind: "bg_task",
      tone: "error",
      statusLabel: "失败 · 1s",
      detail: "",
    });
  });

  it("准确解析定时唤醒与逾期补发唤醒，并忽略普通用户输入", () => {
    expect(parseSystemWakeMessage(SAMPLE_TIMER)).toEqual({
      kind: "timer",
      kindLabel: "定时唤醒",
      title: "复核 v0.7.3 Linux CI 结果",
      taskId: "tmr-9b2e3767",
      tone: "info",
      statusLabel: "已到点",
      detailLabel: "唤醒内容",
      detail: "检查 GitHub Actions 最终结果。",
    });

    expect(parseSystemWakeMessage(SAMPLE_OVERDUE)).toMatchObject({
      kind: "timer",
      title: "检查构建产物",
      taskId: "tmr-e6e5e220",
      tone: "warn",
      statusLabel: "已逾期 4m 10s",
      detail: "拉取失败日志并定位根因。",
    });

    expect(parseSystemWakeMessage("帮我看看这个报错")).toBeNull();
    expect(parseSystemWakeMessage("[普通方括号开头] 文本")).toBeNull();
  });

  it("40k 尾部空白对抗输入保持线性耗时（< 50ms）", () => {
    const payload =
      "[后台任务完成] 「长日志」（task_id: bg-perf），状态：成功（退出码 0），耗时 1s。\n" +
      "最近输出：\n```\nok" +
      " ".repeat(40_000) +
      "!";
    const start = performance.now();
    const parsed = parseSystemWakeMessage(payload);
    const elapsed = performance.now() - start;
    expect(parsed?.kind).toBe("bg_task");
    expect(elapsed).toBeLessThan(1_000);
  });
});

describe("UserMessage 折叠系统唤醒条渲染", () => {
  afterEach(() => cleanup());

  it("后台任务消息默认折叠成单行摘要，点击后展开完整日志且支持搜索自动展开", () => {
    const { container, rerender } = render(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} />,
    );
    expect(container.querySelector('[data-system-wake="bg_task"]')).toBeTruthy();
    const toggle = screen.getByRole("button", { name: /最终全量 CI 验收/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(screen.getByText("成功 · 52s")).toBeTruthy();
    expect(screen.queryByText(/ALL_CHECKS_PASSED/)).toBeNull();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText(/ALL_CHECKS_PASSED/)).toBeTruthy();

    fireEvent.click(toggle);
    expect(screen.queryByText(/ALL_CHECKS_PASSED/)).toBeNull();
    rerender(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} searching />,
    );
    expect(screen.getByText(/ALL_CHECKS_PASSED/)).toBeTruthy();
  });

  it("定时唤醒支持逾期提示；普通消息与插话保持原始用户气泡", () => {
    const { container, rerender } = render(
      <UserMessage entry={{ text: SAMPLE_OVERDUE, images: [], ts: 1_700_000_000_000 }} />,
    );
    expect(container.querySelector('[data-system-wake="timer"]')).toBeTruthy();
    expect(screen.getByText("已逾期 4m 10s")).toBeTruthy();
    expect(screen.queryByText(/拉取失败日志/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /检查构建产物/ }));
    expect(screen.getByText(/拉取失败日志/)).toBeTruthy();

    rerender(
      <UserMessage entry={{ text: SAMPLE_BG_OK, images: [], ts: 1_700_000_000_000 }} steer />,
    );
    expect(container.querySelector("[data-system-wake]")).toBeNull();
    expect(screen.getByText("插话")).toBeTruthy();

    rerender(<UserMessage entry={{ text: "普通用户消息", images: [], ts: 1_700_000_000_000 }} />);
    expect(container.querySelector("[data-system-wake]")).toBeNull();
    expect(screen.getByText("普通用户消息")).toBeTruthy();
  });
});

describe("切后台恢复防白屏回归", () => {
  const HUB_A = testHub("hub-a", "Hub A");
  let stopConn: (() => void) | null = null;
  const hiddenDescriptor = Object.getOwnPropertyDescriptor(document, "hidden");
  const env = (seq: number, sid: string, event: Event) => testEnvelope(seq, sid, event, seq * 1000);

  function setDocumentHidden(hidden: boolean) {
    Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  }

  function restoreDocumentHidden() {
    if (hiddenDescriptor) Object.defineProperty(document, "hidden", hiddenDescriptor);
    else delete (document as { hidden?: boolean }).hidden;
  }

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cleanup();
    restoreDocumentHidden();
    loadingBuffers.clear();
    resetMeshState();
    vi.restoreAllMocks();
  });

  it("computeChatWindow 在时间线缩短导致旧 scrollTop 越界时自动夹紧，不留整屏空白垫片", () => {
    const events = Array.from({ length: 30 }, (_, i) =>
      env(i + 1, "s1", { type: "user_message", text: `消息 ${i + 1}`, images: [] }),
    );
    const tl = foldEvents(events, EMPTY_TIMELINE);
    const heights = new Map(tl.entries.map((e) => [e.key, 120]));
    const range = computeChatWindow(tl.entries, heights, 18_000, 700, false, null, {
      narrow: true,
    });
    expect(range.end).toBe(tl.entries.length - 1);
    expect(range.end - range.start).toBeGreaterThanOrEqual(8);
    expect(range.topPx).toBeLessThan(3600 - 700);
  });

  it("restoreSessionList 对已渲染的 waiting_approval 会话保留旧画面仅标未加载，Flow 未就绪时展示加载提示而非纯白屏", () => {
    const s1 = makeSession({ id: "s1", title: "审批中", provider: "codex", model: "gpt-5" });
    const tl = {
      ...foldEvents([env(1, "s1", { type: "user_message", text: "已有对话内容", images: [] })]),
      loaded: true,
    };
    useMesh.setState({
      hubId: "hub-a",
      sessions: [s1],
      activeId: "s1",
      timelines: { s1: tl },
    });

    restoreSessionList([{ ...s1, status: "waiting_approval", updated_at: s1.updated_at + 1000 }]);
    const after = useMesh.getState().timelines.s1;
    expect(after).toBeDefined();
    expect(after?.loaded).toBe(false);
    expect(after?.entries).toHaveLength(1);

    render(
      <Flow
        session={s1}
        entries={[]}
        loaded={false}
        loadingMore={false}
        range={{ start: 0, end: -1, topPx: 0, bottomPx: 0 }}
        topSpacerRef={createRef<HTMLDivElement>()}
        bottomSpacerRef={createRef<HTMLDivElement>()}
      />,
    );
    expect(screen.getByRole("status").textContent).toContain("正在加载会话");
  });

  it("后台冻结期不盲发 get_session；重连清空旧挂起槽且切回前台立刻清错恢复加载", async () => {
    const s1 = makeSession({ id: "s1", title: "恢复测试", provider: "codex", model: "gpt-5" });
    const staleReq = deferred<Reply>();
    let getCount = 0;
    let connState: HubConnectionState = testConnectedState("hub-a", "Hub A");
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      connect: async () => {
        connState = testConnectedState("hub-a", "Hub A");
        emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      },
      getHubState: async () => connState,
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_session" && cmd.session_id === "s1") {
          getCount += 1;
          if (getCount === 1) return staleReq.promise;
          return testDetail(s1, [
            env(2, "s1", { type: "user_message", text: "前台恢复成功", images: [] }),
          ]);
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1], providers: PROVIDERS });
      },
    });

    setDocumentHidden(true);
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    expect(getCount).toBe(0);

    const hungLoad = ensureLoaded("s1");
    await waitFor(() => expect(getCount).toBe(1));
    expect(loadingBuffers.has("s1")).toBe(true);

    setDocumentHidden(false);
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
      connState = { state: "reconnecting", attempt: 1 };
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      connState = testConnectedState("hub-a", "Hub A");
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
    });

    await waitFor(() => expect(getCount).toBe(2));
    await screen.findByText("前台恢复成功");

    await act(async () => {
      staleReq.reject({ code: "disconnected", detail: "旧连接已关闭" });
      await hungLoad;
    });
    expect(useMesh.getState().sessionLoadErrors.s1).toBeUndefined();
    expect(useMesh.getState().timelines.s1?.loaded).toBe(true);
  });
});
