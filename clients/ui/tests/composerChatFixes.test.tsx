// 对话流、输入舱与同步状态缺陷专项回归测试（覆盖发图保字、双击防误停、无感切链聚焦、长对话滚动恢复、新会话首条消息防闪圈、多题跳过与工作区快捷键隔离、窄屏报错展开）。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import type { ImageAttachment } from "../src/protocol";
import * as connection from "../src/state/connection";
import { bindHubFocusSync } from "../src/state/focusSync";
import { addPendingSend, clearAllPendingSends, usePendingSends } from "../src/state/pendingSends";
import { usePrefs } from "../src/state/prefs";
import { ingest, loadingBuffers, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import type { Entry } from "../src/state/types";
import { Flow } from "../src/views/chat/Flow";
import { clearScrollMemory, rememberScrollPosition } from "../src/views/chat/scrollMemory";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { Composer } from "../src/views/composer/Composer";
import { ACTION_GUARD_MS } from "../src/views/composer/ComposerActions";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testTurn } from "./fixtures/domain";

const session = makeSession({ id: "s1", title: "回归测试", provider: "codex", model: "mock" });

beforeEach(() => {
  window.localStorage.clear();
  clearScrollMemory();
  clearAllPendingSends();
  loadingBuffers.clear();
  usePrefs.setState({ sendKey: "enter" });
  resetMeshState({
    hubId: "hub-a",
    sessions: [session],
    providers: PROVIDERS,
    activeId: session.id,
    narrowView: "chat",
    connection: testConnectedState("hub-a", "Hub A", { latestSeq: 1, latencyMs: 1 }),
  });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  vi.useRealTimers();
  cleanup();
  clearScrollMemory();
  clearAllPendingSends();
  loadingBuffers.clear();
  vi.restoreAllMocks();
});

describe("输入舱、对话流与同步状态缺陷回归", () => {
  it("发图异步压缩期间继续打字，图片加载完成后绝不清空或回滚刚输入的文字", async () => {
    let finishRead: (img: ImageAttachment | null) => void = () => undefined;
    vi.spyOn(ComposerParts, "readImage").mockImplementationOnce(
      () =>
        new Promise<ImageAttachment | null>((resolve) => {
          finishRead = resolve;
        }),
    );

    render(<Composer session={session} />);
    const input = screen.getByRole<HTMLTextAreaElement>("textbox");
    fireEvent.change(input, { target: { value: "初始" } });

    const file = new File(["png"], "shot.png", { type: "image/png" });
    fireEvent.paste(input, { clipboardData: { files: [file] } });

    // 在 readImage 尚未完成且 200ms 防抖尚未落库期间持续打字。
    fireEvent.change(input, { target: { value: "初始，我又继续打了好多字" } });
    expect(input.value).toBe("初始，我又继续打了好多字");

    await act(async () => {
      finishRead({ name: "shot.png", mime_type: "image/png", data_base64: "QUFB" });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(input.value).toBe("初始，我又继续打了好多字");
    expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(1);

    fireEvent.keyDown(input, { key: "Enter" });
    expect(connection.invoke).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "send_message",
        text: "初始，我又继续打了好多字",
        images: [expect.objectContaining({ name: "shot.png" })],
      }),
    );
  });

  it("点击发送后按钮原地变为停止钮时，sendCooling 冷却期内禁用并忽略连点不误中止刚发出的轮次", () => {
    vi.useFakeTimers();
    const running = { ...session, status: "running" as const };
    useMesh.setState({ sessions: [running], activeId: running.id });
    render(<Composer session={running} />);
    const input = screen.getByRole<HTMLTextAreaElement>("textbox");

    fireEvent.change(input, { target: { value: "继续执行" } });
    fireEvent.click(screen.getByRole("button", { name: "插话" }));
    expect(connection.invoke).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", text: "继续执行" }),
    );

    // 清空输入后按钮原地切为红色停止钮，冷却期内必须禁用并忽略第二下点击。
    const stopBtn = screen.getByRole<HTMLButtonElement>("button", { name: "停止当前执行" });
    expect(stopBtn.disabled).toBe(true);
    fireEvent.click(stopBtn);
    expect(
      vi.mocked(connection.invoke).mock.calls.filter(([cmd]) => cmd.type === "interrupt_session"),
    ).toHaveLength(0);

    // 冷却窗口结束后停止按钮恢复可用。
    act(() => {
      vi.advanceTimersByTime(ACTION_GUARD_MS + 10);
    });
    expect(stopBtn.disabled).toBe(false);
    fireEvent.click(stopBtn);
    expect(connection.invoke).toHaveBeenCalledWith({
      type: "interrupt_session",
      session_id: running.id,
    });
  });

  it("无感切链 connGen 变化时 focusSync 自动重报 set_focus，同 connGen 下心跳不重复上报", () => {
    const invoke = vi.fn().mockResolvedValue({ type: "ok" as const });
    const { bridge } = createTestBridge({ invoke });
    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      connection: { ...testConnectedState("hub-a", "Hub A", { latencyMs: 10 }), connGen: 1 },
    });

    const unbind = bindHubFocusSync(bridge);
    try {
      expect(invoke).toHaveBeenCalledTimes(1);
      expect(invoke).toHaveBeenLastCalledWith("hub-a", {
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: true,
        stream: { mode: "session", session_id: "s1" },
      });

      // 相同 connGen 的延迟更新不触发重复上报。
      act(() => {
        useMesh.setState({
          connection: { ...testConnectedState("hub-a", "Hub A", { latencyMs: 25 }), connGen: 1 },
        });
      });
      expect(invoke).toHaveBeenCalledTimes(1);

      // 无感切链 connGen 递增后自动重新上报 set_focus。
      act(() => {
        useMesh.setState({
          connection: {
            ...testConnectedState("hub-a", "Hub A", { via: "relay", latencyMs: 40 }),
            connGen: 2,
          },
        });
      });
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(invoke).toHaveBeenLastCalledWith("hub-a", {
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: true,
        stream: { mode: "session", session_id: "s1" },
      });
    } finally {
      unbind();
    }
  });

  it("移动端退回列表或切到其他会话时上报省流 StreamFilter，并在后台活跃后将旧时间线标为待刷新", () => {
    const origMatchMedia = window.matchMedia;
    window.matchMedia = vi.fn().mockReturnValue({
      matches: true,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }) as unknown as typeof window.matchMedia;
    const invoke = vi.fn().mockResolvedValue({ type: "ok" as const });
    const { bridge: baseBridge } = createTestBridge({ invoke });
    const bridge = {
      ...baseBridge,
      capabilities: { ...baseBridge.capabilities, nativeBackgroundNotify: true },
    };
    const busySession = makeSession({
      id: "s1",
      title: "运行中",
      provider: "codex",
      model: "mock",
      status: "running",
    });
    const idleSession = makeSession({
      id: "s2",
      title: "后台会话",
      provider: "codex",
      model: "mock",
      status: "idle",
    });
    useMesh.setState({
      hubId: "hub-m",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [busySession, idleSession],
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1 },
        s2: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1 },
      },
      connection: { ...testConnectedState("hub-m", "Hub M"), connGen: 1 },
    });

    const unbind = bindHubFocusSync(bridge);
    try {
      expect(invoke).toHaveBeenLastCalledWith("hub-m", {
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: false,
        stream: { mode: "session", session_id: "s1" },
      });

      // 非关注会话 s2 收到轻量回合结束事件时，自动标记其缓存时间线为 loaded=false（下次切回按需补齐）。
      act(() => {
        ingest([
          {
            seq: 9,
            ts: Date.now(),
            session_id: "s2",
            event: {
              type: "turn_finished",
              turn_id: "t-bg",
              ok: true,
              interrupted: false,
              error: null,
              duration_ms: 1000,
              wait_ms: 0,
              model: null,
              provider: null,
              usage: null,
            },
          },
        ]);
      });
      expect(useMesh.getState().timelines.s2?.loaded).toBe(false);
      expect(useMesh.getState().timelines.s1?.loaded).toBe(true);

      // 移动端退回侧栏列表页：立刻上报 stream.mode="none" 停掉后台正文流，同时将忙碌中的 s1 标为待刷新。
      act(() => {
        useMesh.setState({ narrowView: "list" });
      });
      expect(invoke).toHaveBeenLastCalledWith("hub-m", {
        type: "set_focus",
        session_id: null,
        active: true,
        desktop: false,
        stream: { mode: "none" },
      });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
    } finally {
      unbind();
      window.matchMedia = origMatchMedia;
    }
  });

  it("长对话（>24 条）切回时初始虚拟窗必包含记忆锚点，准确恢复阅读位置不跳回最底", () => {
    const entries: Entry[] = Array.from({ length: 40 }, (_, i) => ({
      kind: "user",
      key: `e-${i}`,
      ts: 1_700_000_000_000 + i * 1_000,
      text: `消息 ${i}`,
      images: [],
    }));
    // 记忆锚点在第 4 条，但真实高度很大导致 top 远超默认 160px 估算总高。
    rememberScrollPosition("hub-a:long-1", { top: 8_000, anchorKey: "e-4", anchorOffset: 24 });

    let scrollTop = 0;
    function LongChatProbe() {
      const ctrl = useChatScroll({
        entries,
        firstSeq: 1,
        lastSeq: 40,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        visible: true,
        memoryKey: "hub-a:long-1",
        onLoadEarlier: () => undefined,
      });
      const slice = entries.slice(ctrl.range.start, ctrl.range.end + 1);
      return (
        <div data-testid="scroll" ref={ctrl.scroll} onScroll={ctrl.onScroll}>
          <div ref={ctrl.flow}>
            {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
            {slice.map((e) => (
              <div key={e.key} data-entry-key={e.key}>
                {e.kind === "user" ? e.text : null}
              </div>
            ))}
            {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
          </div>
        </div>
      );
    }

    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const key = this.dataset.entryKey;
        if (key) {
          const idx = Number(key.slice(2));
          return new DOMRect(0, idx * 400 - scrollTop, 600, 400);
        }
        return new DOMRect(0, 0, 600, 600);
      });
    const origScrollH = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
    const origClientH = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
    const origScrollTop = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollTop");
    Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
      configurable: true,
      get: () => 16_000,
    });
    Object.defineProperty(HTMLElement.prototype, "clientHeight", {
      configurable: true,
      get: () => 600,
    });
    Object.defineProperty(HTMLElement.prototype, "scrollTop", {
      configurable: true,
      get: () => scrollTop,
      set: (v: number) => {
        scrollTop = v;
      },
    });
    try {
      const view = render(<LongChatProbe />);
      expect(view.container.querySelector('[data-entry-key="e-4"]')).not.toBeNull();
      // 锚点 e-4 在 4 * 400 = 1600，期望偏移 24 => scrollTop = 1576（远非最底 15400）。
      expect(scrollTop).toBe(1576);
    } finally {
      if (origScrollH) Object.defineProperty(HTMLElement.prototype, "scrollHeight", origScrollH);
      else delete (HTMLElement.prototype as { scrollHeight?: number }).scrollHeight;
      if (origClientH) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClientH);
      else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
      if (origScrollTop) Object.defineProperty(HTMLElement.prototype, "scrollTop", origScrollTop);
      else delete (HTMLElement.prototype as { scrollTop?: number }).scrollTop;
      rectSpy.mockRestore();
    }
  });

  it("新会话首条消息在时间线未 loaded 期间收到实时 user_message 不提前消掉乐观气泡、不闪回加载圈", () => {
    addPendingSend({ key: "p1", sessionId: "s1", text: "首条提问", images: [], ts: 100 });
    loadingBuffers.set("s1", { events: [], stale: false });

    function FlowHarness() {
      const tl = useMesh((s) => s.timelines.s1 ?? EMPTY_TIMELINE);
      const pending = usePendingSends("s1");
      return (
        <div>
          <span data-testid="pending-count">{pending.length}</span>
          <Flow
            session={session}
            entries={tl.entries}
            loaded={tl.loaded}
            loadingMore={false}
            range={{ start: 0, end: Math.max(0, tl.entries.length - 1), topPx: 0, bottomPx: 0 }}
            topSpacerRef={{ current: null }}
            bottomSpacerRef={{ current: null }}
          />
        </div>
      );
    }

    render(<FlowHarness />);
    expect(screen.getByText("首条提问")).toBeTruthy();
    expect(screen.queryByText("正在加载会话…")).toBeNull();

    // get_session 尚未返回，实时 user_message 先到达：进入 loadingBuffers 且不提前清掉乐观气泡。
    act(() => {
      ingest([
        {
          seq: 1,
          ts: 101,
          session_id: "s1",
          event: { type: "user_message", text: "首条提问", images: [] },
        },
      ]);
    });
    expect(screen.getByTestId("pending-count").textContent).toBe("1");
    expect(screen.getByText("首条提问")).toBeTruthy();
    expect(screen.queryByText("正在加载会话…")).toBeNull();

    // get_session 返回后时间线变为 loaded=true，暂存消费立即清掉乐观气泡且只保留真实条目无重复。
    const loadedTl = {
      ...foldEvents(
        [
          {
            seq: 1,
            ts: 101,
            session_id: "s1",
            event: { type: "user_message", text: "首条提问", images: [] },
          },
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    act(() => {
      useMesh.setState({ timelines: { s1: loadedTl } });
    });
    expect(screen.getByTestId("pending-count").textContent).toBe("0");
    expect(screen.getAllByText("首条提问")).toHaveLength(1);
  });

  it("QuestionStepper 多题跳过某题不硬编码「未选」，且隐藏(inert)或工作区内数字键不被劫持", () => {
    const onSubmit = vi.fn();
    const items = [
      {
        id: "q1",
        prompt: "第一题",
        options: [{ id: "a1", label: "选项一" }],
        multi_select: false,
      },
      {
        id: "q2",
        prompt: "第二题",
        options: [{ id: "b1", label: "选项二" }],
        multi_select: false,
      },
      {
        id: "q3",
        prompt: "第三题",
        options: [{ id: "c1", label: "选项三" }],
        multi_select: false,
      },
    ];
    const draft: QuestionDraftState = {
      step: 2,
      picked: { q1: ["a1"], q3: ["c1"] },
      customs: {},
      singleDraft: "",
    };

    const view = render(
      <div>
        <QuestionStepper
          items={items}
          draft={draft}
          onDraftChange={() => undefined}
          submitting={false}
          onSubmit={onSubmit}
        />
        <div data-workspace-panel="true">
          <button type="button">工作区项</button>
        </div>
      </div>,
    );

    // 1. 多题提交跳过第 2 题时只输出已答项，不硬编码“未选”。
    fireEvent.click(screen.getByRole("button", { name: "提交回答" }));
    expect(onSubmit).toHaveBeenCalledExactlyOnceWith("1. 选项一\n3. 选项三");

    // 2. 焦点在工作区面板内按数字键 1，不劫持触发选项点击。
    const onDraft = vi.fn();
    view.rerender(
      <div>
        <QuestionStepper
          items={items}
          draft={{ step: 0, picked: {}, customs: {}, singleDraft: "" }}
          onDraftChange={onDraft}
          submitting={false}
          onSubmit={onSubmit}
        />
        <div data-workspace-panel="true">
          <button type="button">工作区项</button>
        </div>
      </div>,
    );
    const wsBtn = screen.getByRole("button", { name: "工作区项" });
    wsBtn.focus();
    fireEvent.keyDown(wsBtn, { key: "1", code: "Digit1" });
    expect(onDraft).not.toHaveBeenCalled();

    // 3. QuestionStepper 处于 inert 容器内时，全局数字键 1 不触发选项。
    view.rerender(
      <div inert>
        <QuestionStepper
          items={items}
          draft={{ step: 0, picked: {}, customs: {}, singleDraft: "" }}
          onDraftChange={onDraft}
          submitting={false}
          onSubmit={onSubmit}
        />
      </div>,
    );
    fireEvent.keyDown(document.body, { key: "1", code: "Digit1" });
    expect(onDraft).not.toHaveBeenCalled();
  });

  it("TurnFooter 报错文本支持点击展开查看完整报错，切回合后自动收起", () => {
    const longErr = "上游模型接口返回限流错误：当前组织配额已耗尽，请稍后重试或切换其他可用模型。";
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

    const { rerender } = render(
      <TurnFooter sessionId="s1" sessionProvider="codex" turn={turnA} isLast />,
    );
    const errBtn = screen.getByRole("button", { name: new RegExp(longErr) });
    expect(errBtn.getAttribute("aria-expanded")).toBe("false");
    expect(errBtn.className).not.toContain("errOpen");

    fireEvent.click(errBtn);
    expect(errBtn.getAttribute("aria-expanded")).toBe("true");
    expect(errBtn.className).toContain("errOpen");

    rerender(<TurnFooter sessionId="s1" sessionProvider="codex" turn={turnB} isLast />);
    const errBtnB = screen.getByRole("button", { name: /另一条错误/ });
    expect(errBtnB.getAttribute("aria-expanded")).toBe("false");
    expect(errBtnB.className).not.toContain("errOpen");
  });
});
