import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { mergeRestoredSessions } from "../src/state/sessionIndex";
import { markSessionRead } from "../src/state/sessionRead";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { Event as MeshEvent } from "../src/protocol";
import { ChatView } from "../src/views/chat/ChatView";
import { AppShell } from "../src/views/AppShell";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testTurnFinished } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";

const session = makeSession({
  id: "s1",
  title: "读消息",
  provider: "agy",
  model: "gemini-2.5-pro",
  unread: true,
});
function reply(done: boolean) {
  const events: MeshEvent[] = [
    { type: "user_message", text: "请排查", images: [] },
    { type: "turn_started", turn_id: "t1", kind: "chat" },
    { type: "text_delta", text: "我先看看日志" },
    { type: "tool_started", call_id: "read", name: "read", input_summary: "log" },
    { type: "tool_finished", call_id: "read", ok: true, output_summary: "ok" },
    { type: "text_delta", text: "这是最终结论" },
  ];
  if (done) events.push(testTurnFinished("t1", true, { duration_ms: 200 }));
  return {
    ...foldEvents(
      events.map((event, i) => ({ event, seq: i + 1, session_id: session.id, ts: 1000 + i })),
    ),
    loaded: true,
  };
}
beforeEach(() => {
  stubMatchMedia(true);
  resetMeshState({
    hubId: "test",
    activeId: session.id,
    narrowView: "chat",
    sessions: [session],
    timelines: { s1: reply(true) },
    connection: testConnectedState("hub", "test", { latestSeq: 7, latencyMs: 1 }),
  });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("页面可见、恢复前台或补齐历史不替用户已读；操作当前聊天才同步一次", () => {
  render(<AppShell />);
  fireEvent(document, new Event("visibilitychange"));
  act(() => useMesh.setState({ timelines: { s1: reply(true) } }));
  const mark = { type: "mark_session_read", session_id: "s1", updated_at: session.updated_at };
  expect(connection.invoke).not.toHaveBeenCalledWith(mark);
  const text = screen.getByText("这是最终结论");
  fireEvent.pointerDown(text);
  fireEvent.wheel(text);
  expect(
    vi.mocked(connection.invoke).mock.calls.filter(([cmd]) => cmd.type === "mark_session_read"),
  ).toEqual([[mark]]);
});

it("执行中展示过程，完成后默认自动折叠仅留正式答复，手动展开能找回原文", () => {
  act(() => useMesh.setState({ timelines: { s1: reply(false) } }));
  const liveView = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  expect(screen.getByText("我先看看日志")).toBeTruthy();
  act(() => useMesh.setState({ timelines: { s1: reply(true) } }));
  expect(screen.queryByText("我先看看日志")).toBeNull();
  expect(screen.getByText("这是最终结论").closest("[data-reply-start]")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /查看执行过程/ }));
  expect(screen.getByText("我先看看日志")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /收起执行过程/ }));
  expect(screen.queryByText("我先看看日志")).toBeNull();
  liveView.unmount();

  // 重新打开历史已完成回合：默认折叠，点击「查看执行过程」可展开原文。
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  expect(screen.queryByText("我先看看日志")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: /查看执行过程/ }));
  expect(screen.getByText("我先看看日志")).toBeTruthy();
});

it("初次打开会话默认落底，之后事件不抢走手动滚动的位置", () => {
  const origScroll = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
  const origClient = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
  Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
    configurable: true,
    get: () => 1100,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => 700,
  });
  try {
    const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    expect(box?.scrollTop).toBe(400);
    if (!box) throw new Error("缺少对话滚动区域");
    box.scrollTop = 120;
    fireEvent.scroll(box);
    act(() => useMesh.setState({ timelines: { s1: reply(true) } }));
    expect(box.scrollTop).toBe(120);
  } finally {
    if (origScroll) Object.defineProperty(HTMLElement.prototype, "scrollHeight", origScroll);
    else delete (HTMLElement.prototype as { scrollHeight?: number }).scrollHeight;
    if (origClient) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClient);
    else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
  }
});

it("插话留在原轮，折叠后仍可看到用户输入；来自其他轮次的内容不显示", () => {
  const events: MeshEvent[] = [
    { type: "turn_started", turn_id: "here", kind: "chat" },
    { type: "text_delta", text: "进度" },
    { type: "user_steered", turn_id: "elsewhere", text: "其他会话", images: [] },
    { type: "user_steered", turn_id: "here", text: "只改必要的内容", images: [] },
    { type: "text_delta", text: "已完成" },
    testTurnFinished("here", true, { duration_ms: 200 }),
  ];
  const t = foldEvents(
    events.map((event, i) => ({ event, ts: 1000 + i, seq: i + 1, session_id: "s1" })),
  );
  expect(t.entries).toHaveLength(1);
  useMesh.setState({ timelines: { s1: { ...t, loaded: true } } });
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  expect(screen.getByText("只改必要的内容")).toBeTruthy();
  expect(screen.queryByText("其他会话")).toBeNull();
  expect(screen.queryByText("进度")).toBeNull();
  expect(screen.getByText("已完成")).toBeTruthy();
});

class FakeResizeObserver {
  static instances: FakeResizeObserver[] = [];
  private cb: ResizeObserverCallback;
  constructor(cb: ResizeObserverCallback) {
    this.cb = cb;
    FakeResizeObserver.instances.push(this);
  }
  observe() {}
  unobserve() {}
  disconnect() {}
  static flush() {
    const pending: FrameRequestCallback[] = [];
    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb: FrameRequestCallback) => {
      pending.push(cb);
      return pending.length;
    };
    try {
      for (const inst of FakeResizeObserver.instances) {
        inst.cb([], inst as unknown as ResizeObserver);
      }
      while (pending.length > 0) {
        const next = pending.shift();
        next?.(0);
      }
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  }
}

it("切换会话不沿用上个会话滚动位置；已完成与流式会话切入均默认直达底部", () => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  const s2 = makeSession({
    id: "s2",
    title: "已完成长答复",
    provider: "agy",
    model: "gemini-2.5-pro",
  });
  const s3 = makeSession({
    id: "s3",
    title: "流式执行中",
    provider: "agy",
    model: "gemini-2.5-pro",
  });
  useMesh.setState({
    sessions: [session, s2, s3],
    timelines: { s1: reply(true), s2: reply(true), s3: reply(false) },
  });
  const origLayout = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
  const origClient = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
  Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
    configurable: true,
    get: () => 1060,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => 600,
  });
  try {
    const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    const box1 = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box1) throw new Error("缺少滚动区域");
    box1.scrollTop = 123;

    act(() => useMesh.setState({ activeId: "s2" }));
    const box2 = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box2) throw new Error("缺少 s2 滚动区域");
    expect(box2).not.toBe(box1);
    expect(box2.scrollTop).toBe(460);

    act(() => useMesh.setState({ activeId: "s3" }));
    const box3 = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box3) throw new Error("缺少 s3 滚动区域");
    expect(box3.scrollTop).toBe(460);
  } finally {
    if (origLayout) Object.defineProperty(HTMLElement.prototype, "scrollHeight", origLayout);
    else delete (HTMLElement.prototype as { scrollHeight?: number }).scrollHeight;
    if (origClient) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClient);
    else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
  }
});

it("手机返回列表后重进同一会话保持阅读位置，切工作区面板也不重置", () => {
  const origLayout = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollHeight");
  const origClient = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientHeight");
  Object.defineProperty(HTMLElement.prototype, "scrollHeight", {
    configurable: true,
    get: () => 1200,
  });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get: () => 700,
  });
  try {
    useMesh.setState({ narrowView: "list", timelines: { s1: reply(true) } });
    const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box) throw new Error("缺少滚动区域");
    // 从列表点开对话：默认落底 500。
    act(() => useMesh.setState({ narrowView: "chat" }));
    expect(box.scrollTop).toBe(500);

    // 手动滚到上文 140 后切去工作区面板或退回会话列表再返回：保持手动阅读位置。
    box.scrollTop = 140;
    fireEvent.scroll(box);
    act(() => useMesh.setState({ narrowView: "panel" }));
    act(() => useMesh.setState({ narrowView: "chat" }));
    expect(box.scrollTop).toBe(140);

    act(() => useMesh.setState({ narrowView: "list" }));
    act(() => useMesh.setState({ narrowView: "chat" }));
    expect(box.scrollTop).toBe(140);
  } finally {
    if (origLayout) Object.defineProperty(HTMLElement.prototype, "scrollHeight", origLayout);
    else delete (HTMLElement.prototype as { scrollHeight?: number }).scrollHeight;
    if (origClient) Object.defineProperty(HTMLElement.prototype, "clientHeight", origClient);
    else delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
  }
});

it("窄屏非对话页、自动滚动与系统修饰键不代人已读；当前聊天内触摸或翻页键才已读", () => {
  useMesh.setState({ narrowView: "list" });
  const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  const readCalls = () =>
    vi.mocked(connection.invoke).mock.calls.filter(([cmd]) => cmd.type === "mark_session_read");

  // 列表页/面板页及滚动事件均不触发已读。
  fireEvent.pointerDown(box);
  fireEvent.scroll(box);
  act(() => useMesh.setState({ narrowView: "panel" }));
  fireEvent.touchStart(box);
  expect(readCalls()).toHaveLength(0);

  // 进入对话页后，仅按修饰键或 Cmd 组合键仍不代人已读。
  act(() => useMesh.setState({ narrowView: "chat" }));
  fireEvent.keyDown(box, { key: "Meta", metaKey: true });
  fireEvent.keyDown(box, { key: "Tab", metaKey: true });
  expect(readCalls()).toHaveLength(0);

  // 用户在当前可见对话内触摸或按翻页键才同步一次已读。
  fireEvent.touchStart(box);
  fireEvent.keyDown(box, { key: "PageUp" });
  expect(readCalls()).toEqual([
    [{ type: "mark_session_read", session_id: "s1", updated_at: session.updated_at }],
  ]);
});

it("切回前台时当前会话未读，点顶栏返回按钮立即消读不残留绿点", () => {
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  fireEvent(document, new Event("visibilitychange"));
  expect(useMesh.getState().sessions[0]?.unread).toBe(true);

  fireEvent.click(screen.getByTitle("返回"));
  expect(useMesh.getState().narrowView).toBe("list");
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
  expect(
    vi.mocked(connection.invoke).mock.calls.filter(([cmd]) => cmd.type === "mark_session_read"),
  ).toEqual([[{ type: "mark_session_read", session_id: "s1", updated_at: session.updated_at }]]);
});

it("静默重连宽限期内标记已读不静默丢弃，乐观消读并在重连恢复后补发远端同步", async () => {
  const invokeFn = vi.fn().mockResolvedValue({ type: "ok" as const });
  useMesh.setState({
    connection: { state: "reconnecting", attempt: 1 },
    reconnectGrace: { via: "lan", meta: "局域网 · 5ms" },
  });

  const pending = markSessionRead("s1", { invokeFn });
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
  expect(invokeFn).not.toHaveBeenCalled();

  act(() => {
    useMesh.setState({
      connection: testConnectedState("hub", "test", { latestSeq: 8, latencyMs: 2 }),
      reconnectGrace: null,
    });
  });
  await pending;
  expect(invokeFn).toHaveBeenCalledExactlyOnceWith({
    type: "mark_session_read",
    session_id: "s1",
    updated_at: session.updated_at,
  });
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
});

it("mergeRestoredSessions 在同 updated_at 下保护本地已读不回弹，新消息更新时间戳时正常标未读", () => {
  const localRead = makeSession({
    id: "s1",
    title: "已读会话",
    provider: "agy",
    model: "gemini-2.5-pro",
    updated_at: 2000,
    unread: false,
  });
  const staleUnread = { ...localRead, unread: true };
  const mergedSameTs = mergeRestoredSessions([localRead], [staleUnread]);
  expect(mergedSameTs.sessions[0]?.unread).toBe(false);

  const newerUnread = { ...localRead, updated_at: 3000, unread: true };
  expect(mergeRestoredSessions([], [staleUnread, newerUnread]).sessions).toEqual([newerUnread]);
  const mergedNewer = mergeRestoredSessions([localRead], [newerUnread]);
  expect(mergedNewer.sessions[0]?.unread).toBe(true);
});
