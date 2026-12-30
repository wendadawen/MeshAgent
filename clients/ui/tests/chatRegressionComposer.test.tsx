// 输入舱、会话顶栏、滚动同步与状态流回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { ImageAttachment, Session } from "../src/protocol";
import * as actions from "../src/state/actions";
import * as connection from "../src/state/connection";
import { bindHubFocusSync } from "../src/state/focusSync";
import * as hubActions from "../src/state/hubActions";
import { addPendingSend, clearAllPendingSends, usePendingSends } from "../src/state/pendingSends";
import { usePrefs } from "../src/state/prefs";
import { ingest, loadingBuffers, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import type { Entry } from "../src/state/types";
import {
  ChatSearchBar,
  entrySearchText,
  findMatchingEntries,
} from "../src/views/chat/ChatSearchBar";
import { ChatView } from "../src/views/chat/ChatView";
import { Flow } from "../src/views/chat/Flow";
import { NewChat } from "../src/views/chat/NewChat";
import { clearScrollMemory, rememberScrollPosition } from "../src/views/chat/scrollMemory";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { contextPercent, contextText, TopBar } from "../src/views/chat/TopBar";
import { useChatScroll } from "../src/views/chat/useChatScroll";
import { Composer } from "../src/views/composer/Composer";
import { ACTION_GUARD_MS } from "../src/views/composer/ComposerActions";
import { useSingleImagePicker } from "../src/views/composer/composerImages";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import {
  applyAtMention,
  detectAtMention,
  FileMentionPopover,
} from "../src/views/composer/FileMentionPopover";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { QueueTray } from "../src/views/composer/QueueTray";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testSession,
  testTurn,
  testTurnFinished,
} from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

const mkMock = (
  id: string,
  status: Session["status"] = "idle",
  provider: Session["provider"] = "codex",
) => makeSession({ id, title: id, provider, model: "mock", status });
const baseSession = mkMock("s1");
const noop = () => undefined;
const topEl = (session: Session) => (
  <TopBar session={session} narrow={false} collapsed={false} onExpand={noop} />
);
const btn = (name: string) => screen.getByRole<HTMLButtonElement>("button", { name });
const clearAux = () => {
  clearScrollMemory();
  clearAllPendingSends();
  loadingBuffers.clear();
};

function PickerHarness({ onPick }: { onPick: (files: File[]) => void }) {
  const ref = useRef<HTMLInputElement>(null);
  const { picking, openPicker, onInputChange } = useSingleImagePicker(ref, onPick);
  return (
    <div>
      <button type="button" disabled={picking} onClick={openPicker}>
        添加图片
      </button>
      <input ref={ref} type="file" accept="image/*" multiple hidden onChange={onInputChange} />
    </div>
  );
}

beforeEach(() => {
  stubMatchMedia(false);
  window.localStorage.clear();
  clearAux();
  usePrefs.setState({ sendKey: "enter" });
  resetMeshState({
    hubId: "hub-a",
    sessions: [baseSession],
    providers: PROVIDERS,
    activeId: baseSession.id,
    narrowView: "chat",
    connection: testConnectedState("hub-a", "Hub A", { latestSeq: 1, latencyMs: 1 }),
  });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  vi.useRealTimers();
  cleanup();
  clearAux();
  vi.restoreAllMocks();
});

describe("ChatView / ChatSearchBar / TopBar / NewChat / SessionInfo 回归", () => {
  it("零 Hub 空态禁用新建会话；ChatSearchBar 计数文本与错误命中；TopBar 边界与 BiDi 隔离", () => {
    useMesh.setState({ hubId: null, sessions: [], activeId: null, newChat: null });
    const emptyView = render(<ChatView narrow={false} collapsed={false} onExpand={noop} />);
    expect(btn("新建会话").disabled).toBe(true);
    emptyView.unmount();

    const errTurn = testTurn({
      key: "et1",
      state: "error",
      error: { code: "unknown", detail: "boom" },
      parts: [{ kind: "text", id: "p1", text: "boom happened" }],
    });
    expect(entrySearchText(errTurn)).toContain("boom");
    expect(findMatchingEntries([errTurn], "boom").map((h) => h.partId)).toEqual([
      "p1",
      "__turn_error__",
    ]);
    const barView = render(
      <ChatSearchBar
        query="boom"
        matchCount={2}
        activeIndex={0}
        onChange={noop}
        onPrev={noop}
        onNext={noop}
        onClose={noop}
      />,
    );
    expect(screen.getByText("1 / 2")).toBeTruthy();
    barView.unmount();

    const ctx = (used: number) =>
      testSession({ id: "c", context_used: used, context_limit: 100_000 });
    expect([contextText(ctx(-5000)), contextPercent(ctx(-5000))]).toEqual(["0 / 100k", 0]);
    expect([contextText(ctx(Number.NaN)), contextPercent(ctx(Number.NaN))]).toEqual([
      "— / 100k",
      null,
    ]);
    expect(contextPercent(ctx(125_000))).toBe(100);

    const [s1, s2] = [
      testSession({ id: "s1", title: "旧会话" }),
      testSession({ id: "s2", title: "新会话" }),
    ];
    const archived = testSession({ id: "s-arch", title: "已归档", archived: true });
    const bidi = testSession({
      id: "s-bidi",
      title: "report_\u202efdp.exe",
      cwd: "/tmp/dir_\u202eevil",
    });
    const renameSpy = vi.spyOn(actions, "rename").mockResolvedValue(undefined);
    useMesh.setState({ sessions: [s1, s2, archived, bidi] });

    const topView = render(topEl(s1));
    fireEvent.click(screen.getByRole("button", { name: "旧会话" }));
    expect(screen.getByDisplayValue("旧会话")).toBeTruthy();
    topView.rerender(topEl(s2));
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(renameSpy).not.toHaveBeenCalled();

    topView.rerender(topEl(archived));
    fireEvent.click(screen.getByText("已归档"));
    expect(screen.queryByRole("textbox")).toBeNull();

    topView.rerender(topEl(bidi));
    expect(topView.container.textContent).toContain("[U+202E]");
    expect(topView.container.textContent).not.toContain("\u202e");
  });

  it("NewChat 芯片校验期锁定且宽窄屏不重挂输入舱；SessionInfo 归档禁启、隐藏跳轮询与缓存保鲜", async () => {
    const gate = deferred<Awaited<ReturnType<typeof hubActions.listDirs>>>();
    vi.spyOn(hubActions, "listDirs").mockReturnValue(gate.promise);
    useMesh.setState({ sessions: [testSession({ id: "s1", cwd: "/repo/alpha" })], activeId: null });
    const draft = {
      key: "nc-1",
      dir: null,
      noDir: true,
      permission: "ask" as const,
      selected: undefined,
    };
    const ncView = render(
      <NewChat draft={draft} narrow={false} collapsed={false} onExpand={noop} />,
    );
    const ta = screen.getByRole("textbox");
    ncView.rerender(<NewChat draft={draft} narrow collapsed={false} onExpand={noop} />);
    expect(screen.getByRole("textbox")).toBe(ta);

    fireEvent.click(screen.getByRole("button", { name: "alpha" }));
    await waitFor(() => expect(screen.getByText("正在校验项目目录…")).toBeTruthy());
    act(() => gate.resolve({ type: "dirs", current: "/repo/alpha", parent: "/repo", entries: [] }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "alpha" }).getAttribute("aria-pressed")).toBe(
        "true",
      ),
    );
    ncView.unmount();

    vi.useFakeTimers();
    const now = 1_000_000;
    vi.setSystemTime(now);
    const refreshSpy = vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue(undefined);
    const archived = testSession({
      id: "ar-1",
      archived: true,
      process_alive: false,
      status: "idle",
    });
    useMesh.setState({ sessions: [archived], processes: [] });
    const infoView = render(<SessionInfo session={archived} />);
    expect((screen.getByRole("button", { name: "启动" }) as HTMLButtonElement).disabled).toBe(true);

    refreshSpy.mockClear();
    const hiddenSpy = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    await act(async () => vi.advanceTimersByTime(10_000));
    expect(refreshSpy).not.toHaveBeenCalled();
    hiddenSpy.mockRestore();

    vi.setSystemTime(now);
    const cacheSession = mkMock("s-cache", "idle", "claude");
    const cacheUsage = {
      input_tokens: 10,
      output_tokens: 10,
      total_tokens: 20,
      cache_read_tokens: 100,
      cache_creation_tokens: 0,
    };
    const showCache = (key: string, finishedAt: number) => {
      act(() =>
        useMesh.setState({
          sessions: [cacheSession],
          timelines: {
            "s-cache": {
              ...EMPTY_TIMELINE,
              loaded: true,
              entries: [testTurn({ key, state: "done", finishedAt, parts: [], usage: cacheUsage })],
            },
          },
        }),
      );
      infoView.rerender(<SessionInfo session={cacheSession} />);
    };
    showCache("t-fut", now + 60_000);
    expect(screen.queryByText("缓存保鲜")).toBeNull();
    showCache("t-exp", now - (5 * 60_000 - 1000));
    expect(screen.getByText("缓存保鲜")).toBeTruthy();
    act(() => vi.advanceTimersByTime(2000));
    expect(screen.queryByText("缓存保鲜")).toBeNull();
  });
});

describe("Composer / QueueTray / FileMention / ModelMenu / 图片处理回归", () => {
  it("异步读图期间继续打字不回滚文字；发送切停止钮冷却期忽略连点防误中止", async () => {
    const readGate = deferred<ImageAttachment | null>();
    vi.spyOn(ComposerParts, "readImage").mockReturnValueOnce(readGate.promise);
    const view = render(<Composer session={baseSession} />);
    const input = screen.getByRole<HTMLTextAreaElement>("textbox");
    fireEvent.change(input, { target: { value: "初始" } });
    fireEvent.paste(input, {
      clipboardData: { files: [new File(["png"], "shot.png", { type: "image/png" })] },
    });
    fireEvent.change(input, { target: { value: "初始，我又继续打了好多字" } });

    await act(async () => {
      readGate.resolve({ name: "shot.png", mime_type: "image/png", data_base64: "QUFB" });
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(input.value).toBe("初始，我又继续打了好多字");
    fireEvent.keyDown(input, { key: "Enter" });
    expect(connection.invoke).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "send_message",
        text: "初始，我又继续打了好多字",
        images: [expect.objectContaining({ name: "shot.png" })],
      }),
    );
    view.unmount();

    vi.useFakeTimers();
    const running = { ...baseSession, status: "running" as const };
    useMesh.setState({ sessions: [running], activeId: running.id });
    render(<Composer session={running} />);
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "继续执行" } });
    fireEvent.click(btn("插话"));

    const stopBtn = btn("停止当前执行");
    expect(stopBtn.disabled).toBe(true);
    fireEvent.click(stopBtn);
    const interrupts = () =>
      vi.mocked(connection.invoke).mock.calls.filter(([c]) => c.type === "interrupt_session");
    expect(interrupts()).toHaveLength(0);
    act(() => vi.advanceTimersByTime(ACTION_GUARD_MS + 10));
    expect(stopBtn.disabled).toBe(false);
    fireEvent.click(stopBtn);
    expect(connection.invoke).toHaveBeenCalledWith({
      type: "interrupt_session",
      session_id: running.id,
    });
  });

  it("图片选择器连点防重入，选完、blur/focus、cancel 与超时均可靠解锁", () => {
    vi.useFakeTimers();
    const onPick = vi.fn();
    const view = render(<PickerHarness onPick={onPick} />);
    const pickBtn = btn("添加图片");
    const input = view.container.querySelector<HTMLInputElement>('input[type="file"]')!;
    const clickSpy = vi.spyOn(input, "click").mockImplementation(noop);

    fireEvent.click(pickBtn);
    fireEvent.click(pickBtn);
    expect([clickSpy.mock.calls.length, pickBtn.disabled]).toEqual([1, true]);

    const img = new File([new Uint8Array([1, 2, 3])], "a.png", { type: "image/png" });
    fireEvent.change(input, { target: { files: [img] } });
    expect(onPick).toHaveBeenCalledWith([img]);
    expect(pickBtn.disabled).toBe(false);

    fireEvent.click(pickBtn);
    act(() => (window.dispatchEvent(new Event("blur")), vi.advanceTimersByTime(5_000)));
    expect(pickBtn.disabled).toBe(true);
    act(() => (window.dispatchEvent(new Event("focus")), vi.advanceTimersByTime(350)));
    expect(pickBtn.disabled).toBe(false);

    fireEvent.click(pickBtn);
    act(() => input.dispatchEvent(new Event("cancel")));
    expect(pickBtn.disabled).toBe(false);

    fireEvent.click(pickBtn);
    act(() => vi.advanceTimersByTime(850));
    expect(pickBtn.disabled).toBe(false);
  });

  it("QueueTray 双击防重与 Esc 禁冒泡；FileMention 与 ModelMenu 回归", async () => {
    const onEdit = vi.fn(() => new Promise<boolean>(() => undefined));
    const qView = render(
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
          onDelete={noop}
          onResume={async () => true}
        />
      </div>,
    );
    fireEvent.click(btn("编辑排队消息"));
    const editor = screen.getByRole("textbox", { name: "编辑排队消息" });
    fireEvent.change(editor, { target: { value: "新文案" } });
    fireEvent.click(btn("保存"));
    fireEvent.click(btn("保存"));
    expect(onEdit).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(editor, { key: "Escape" });
    qView.unmount();

    expect(detectAtMention("@docs/需求 说明.md", 14)).toEqual({
      start: 0,
      end: 14,
      query: "docs/需求 说明.md",
    });
    expect(
      applyAtMention("fix @src/[a+b].ts next", { start: 4, end: 11, query: "src/[a+" }, "src/x.ts"),
    ).toEqual({ nextText: "fix @src/x.ts  next", nextCursor: 14 });
    const fmView = render(
      <FileMentionPopover
        query="a"
        matches={[{ path: "src/\u202ebad.ts", line: 12, preview: "hit" }]}
        loading={false}
        activeIndex={0}
        onHoverIndex={noop}
        onSelect={noop}
      />,
    );
    expect(screen.getByRole("listbox").querySelector('[role="option"]')).toBeTruthy();
    expect(fmView.container.textContent?.includes("\u202e")).toBe(false);
    expect(fmView.container.textContent?.includes(":12")).toBe(true);
    fmView.unmount();

    const emptyProviders = PROVIDERS.map((p) =>
      p.kind === "claude" ? { ...p, available: true, models: [] } : p,
    );
    const mmSession = mkMock("s-mm");
    useMesh.setState({ providers: emptyProviders, sessions: [mmSession] });
    const mmView = render(<ModelMenu session={mmSession} busy={false} />);
    expect(screen.getByRole("tab", { name: "Claude Code" })).toHaveProperty("disabled", true);
    useMesh.setState({ providers: PROVIDERS, connection: { state: "disconnected", reason: null } });
    mmView.rerender(<ModelMenu session={mmSession} busy={false} onChoose={noop} />);
    expect(screen.getByRole("tab", { name: "Claude Code" })).toHaveProperty("disabled", true);
  });
});

describe("焦点同步、长对话滚动恢复与新会话首条乐观消息回归", () => {
  it("focusSync 随 connGen 重报 set_focus，移动端退回列表上报省流 StreamFilter 并失效旧时间线", () => {
    const invoke = vi.fn().mockResolvedValue({ type: "ok" as const });
    const { bridge } = createTestBridge({ invoke });
    const conn = (id: string, connGen: number, extra?: { via?: "relay"; latencyMs?: number }) => ({
      ...testConnectedState(id, id, extra),
      connGen,
    });
    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      connection: conn("hub-a", 1, { latencyMs: 10 }),
    });
    const unbindDesktop = bindHubFocusSync(bridge);
    try {
      expect(invoke).toHaveBeenCalledTimes(1);
      act(() => useMesh.setState({ connection: conn("hub-a", 1, { latencyMs: 25 }) }));
      expect(invoke).toHaveBeenCalledTimes(1);
      act(() =>
        useMesh.setState({ connection: conn("hub-a", 2, { via: "relay", latencyMs: 40 }) }),
      );
      expect(invoke).toHaveBeenCalledTimes(2);
    } finally {
      unbindDesktop();
    }

    stubMatchMedia(true);
    invoke.mockClear();
    useMesh.setState({
      hubId: "hub-m",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [mkMock("s1", "running"), mkMock("s2", "idle")],
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1 },
        s2: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1 },
      },
      connection: conn("hub-m", 1),
    });
    const unbindMobile = bindHubFocusSync({
      ...bridge,
      capabilities: { ...bridge.capabilities, nativeBackgroundNotify: true },
    });
    try {
      act(() =>
        ingest([
          { seq: 9, ts: Date.now(), session_id: "s2", event: testTurnFinished("t-bg", true) },
        ]),
      );
      expect([
        useMesh.getState().timelines.s2?.loaded,
        useMesh.getState().timelines.s1?.loaded,
      ]).toEqual([false, true]);

      act(() => useMesh.setState({ narrowView: "list" }));
      expect(invoke).toHaveBeenLastCalledWith("hub-m", {
        type: "set_focus",
        session_id: null,
        active: true,
        desktop: false,
        stream: { mode: "none" },
      });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
    } finally {
      unbindMobile();
    }
  });

  it("长对话切回恢复记忆锚点 scrollTop；未 loaded 期间乐观气泡不闪加载圈", () => {
    const entries: Entry[] = Array.from({ length: 40 }, (_, i) => ({
      kind: "user",
      key: `e-${i}`,
      ts: 1_700_000_000_000 + i * 1_000,
      text: `消息 ${i}`,
      images: [],
    }));
    rememberScrollPosition("hub-a:long-1", { top: 8_000, anchorKey: "e-4", anchorOffset: 24 });

    let scrollTop = 0;
    function LongChatProbe() {
      const c = useChatScroll({
        entries,
        firstSeq: 1,
        lastSeq: 40,
        loaded: true,
        hasMore: false,
        loadingMore: false,
        visible: true,
        memoryKey: "hub-a:long-1",
        onLoadEarlier: noop,
      });
      return (
        <div ref={c.scroll} onScroll={c.onScroll}>
          <div ref={c.flow}>
            {entries.slice(c.range.start, c.range.end + 1).map((e) => (
              <div key={e.key} data-entry-key={e.key}>
                {e.kind === "user" ? e.text : null}
              </div>
            ))}
          </div>
        </div>
      );
    }

    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const key = this.dataset.entryKey;
        return key
          ? new DOMRect(0, Number(key.slice(2)) * 400 - scrollTop, 600, 400)
          : new DOMRect(0, 0, 600, 600);
      });
    const proto = HTMLElement.prototype;
    const saved = (["scrollHeight", "clientHeight", "scrollTop"] as const).map(
      (k) => [k, Object.getOwnPropertyDescriptor(proto, k)] as const,
    );
    Object.defineProperties(proto, {
      scrollHeight: { configurable: true, get: () => 16_000 },
      clientHeight: { configurable: true, get: () => 600 },
      scrollTop: { configurable: true, get: () => scrollTop, set: (v: number) => (scrollTop = v) },
    });
    try {
      const longView = render(<LongChatProbe />);
      expect(longView.container.querySelector('[data-entry-key="e-4"]')).not.toBeNull();
      expect(scrollTop).toBe(1576);
      longView.unmount();
    } finally {
      saved.forEach(([k, d]) =>
        d ? Object.defineProperty(proto, k, d) : Reflect.deleteProperty(proto, k),
      );
      rectSpy.mockRestore();
    }

    addPendingSend({ key: "p1", sessionId: "s1", text: "首条提问", images: [], ts: 100 });
    loadingBuffers.set("s1", { events: [], stale: false });
    function FlowHarness() {
      const tl = useMesh((s) => s.timelines.s1 ?? EMPTY_TIMELINE);
      const end = Math.max(0, tl.entries.length - 1);
      return (
        <div>
          <span data-testid="pending-count">{usePendingSends("s1").length}</span>
          <Flow
            session={baseSession}
            entries={tl.entries}
            loaded={tl.loaded}
            loadingMore={false}
            range={{ start: 0, end, topPx: 0, bottomPx: 0 }}
            topSpacerRef={{ current: null }}
            bottomSpacerRef={{ current: null }}
          />
        </div>
      );
    }
    render(<FlowHarness />);
    expect(screen.getByText("首条提问")).toBeTruthy();
    expect(screen.queryByText("正在加载会话…")).toBeNull();

    const ev = {
      seq: 1,
      ts: 101,
      session_id: "s1",
      event: { type: "user_message" as const, text: "首条提问", images: [] },
    };
    act(() => ingest([ev]));
    expect(screen.getByTestId("pending-count").textContent).toBe("1");
    expect(screen.queryByText("正在加载会话…")).toBeNull();
    act(() =>
      useMesh.setState({
        timelines: { s1: { ...foldEvents([ev], EMPTY_TIMELINE), loaded: true } },
      }),
    );
    expect(screen.getByTestId("pending-count").textContent).toBe("0");
    expect(screen.getAllByText("首条提问")).toHaveLength(1);
  });
});
