import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { mergeRestoredSessions } from "../src/state/sessionIndex";
import { markSessionRead } from "../src/state/sessionRead";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { Event as MeshEvent } from "../src/protocol";
import { clearScrollMemory } from "../src/views/chat/scrollMemory";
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
  clearScrollMemory();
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

function setMetrics(
  el: HTMLElement,
  state: { scrollHeight: number; clientHeight: number; scrollTop?: number },
) {
  Object.defineProperty(el, "scrollHeight", {
    configurable: true,
    get: () => state.scrollHeight,
  });
  Object.defineProperty(el, "clientHeight", {
    configurable: true,
    get: () => state.clientHeight,
  });
  if (state.scrollTop !== undefined) el.scrollTop = state.scrollTop;
}

it("微幅上滑或手机手指按住时，流式增高不抢视图；滚回底部后再恢复贴底", () => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  act(() => useMesh.setState({ timelines: { s1: reply(false) } }));
  const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  const metrics = { scrollHeight: 1500, clientHeight: 500 };
  setMetrics(box, metrics);
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1000);

  // Mac 鼠标滚轮/触控板仅上滑 40px（小于 90px），流式输出增高时不得抢回底部。
  box.scrollTop = 960;
  fireEvent.scroll(box);
  metrics.scrollHeight = 1620;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(960);

  // 滚回底部后恢复贴底。
  box.scrollTop = 1120;
  fireEvent.scroll(box);
  metrics.scrollHeight = 1700;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1200);

  // 手机手指按住且增高 <= 2 * BOTTOM_EPSILON（72px）时，松手柔和追平继续贴底。
  fireEvent.touchStart(box);
  metrics.scrollHeight = 1750;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1200);
  fireEvent.scroll(box);
  fireEvent.touchEnd(window);
  expect(box.scrollTop).toBe(1250);
  metrics.scrollHeight = 1800;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1300);

  // 若按住期间流式已拉开超过 72px，松手绝不突兀拽底，而是柔和释放贴底并提示新消息。
  fireEvent.touchStart(box);
  metrics.scrollHeight = 1950;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1300);
  fireEvent.touchEnd(window);
  expect(box.scrollTop).toBe(1300);
  expect(screen.getByRole("button", { name: "查看新消息" })).toBeTruthy();

  // 重新滚回底部恢复贴底后，向上拨动滚轮立即松开吸底。
  box.scrollTop = 1450;
  fireEvent.scroll(box);
  fireEvent.wheel(box, { deltaY: -40 });
  metrics.scrollHeight = 2000;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1450);
});

it("跳底近距走平滑滚动并可随时打断，远距（>1.5 屏）直接同步贴底无二段瞬移", () => {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: !query.includes("prefers-reduced-motion"),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }));
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  act(() => useMesh.setState({ timelines: { s1: reply(false) } }));
  const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  const metrics = { scrollHeight: 2000, clientHeight: 500 };
  setMetrics(box, metrics);
  box.scrollTo = vi.fn();
  act(() => FakeResizeObserver.flush());

  // 距底 600px（<= 1.5 * 500 = 750 且尾条已挂载）：走原生平滑滚动，途中上滚立刻打断。
  box.scrollTop = 900;
  fireEvent.scroll(box);
  fireEvent.click(screen.getByRole("button", { name: "回到底部" }));
  expect(box.scrollTo).toHaveBeenCalledWith({ top: 1500, behavior: "smooth" });

  box.scrollTop = 880;
  fireEvent.scroll(box);
  metrics.scrollHeight = 2100;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(880);

  // 不触发 scrollend：再次点击近距跳底（dist = 720 <= 750），抵达原目标 1600 时期间流式长到 2200 仍补齐贴底。
  fireEvent.click(screen.getByRole("button", { name: "回到底部" }));
  expect(box.scrollTo).toHaveBeenLastCalledWith({ top: 1600, behavior: "smooth" });
  metrics.scrollHeight = 2200;
  box.scrollTop = 1600;
  fireEvent.scroll(box);
  expect(box.scrollTop).toBe(1700);

  // 键盘打断平滑跳底后不锁定且不抢视图。
  box.scrollTop = 1100;
  fireEvent.scroll(box);
  fireEvent.click(screen.getByRole("button", { name: "回到底部" }));
  fireEvent.keyDown(box, { key: "PageUp" });
  metrics.scrollHeight = 2300;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1100);

  // 远距（dist = 1600 > 750）点击回底：直接同步贴底，不调 scrollTo 做跨屏慢滚。
  vi.mocked(box.scrollTo).mockClear();
  box.scrollTop = 200;
  fireEvent.scroll(box);
  fireEvent.click(screen.getByRole("button", { name: "回到底部" }));
  expect(box.scrollTo).not.toHaveBeenCalled();
  expect(box.scrollTop).toBe(1800);
});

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
    expect(box.scrollTop).toBe(0);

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

it("视口缩放时底部用户保持贴底，但伴随用户上滑时不抢回底部", () => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  act(() => useMesh.setState({ timelines: { s1: reply(false) } }));
  const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  const metrics = { scrollHeight: 1400, clientHeight: 700 };
  setMetrics(box, metrics);
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(700);

  // 软键盘弹出导致视口变矮且用户未上滑：保持贴底。
  metrics.clientHeight = 420;
  fireEvent.scroll(box);
  expect(box.scrollTop).toBe(980);

  // 地址栏伸缩/视口高度变化的同时用户向上滑动：绝不吞掉上滑拉回底部。
  metrics.clientHeight = 460;
  box.scrollTop = 900;
  fireEvent.scroll(box);
  expect(box.scrollTop).toBe(900);
  metrics.scrollHeight = 1520;
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(900);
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

it("贴底发消息导致容器增高与钳制回退时保持贴底跟随；上翻看历史时流式不拉回，主动发消息直达底部", () => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  const baseEvents: MeshEvent[] = [
    { type: "user_message", text: "第一问", images: [] },
    { type: "turn_started", turn_id: "t1", kind: "chat" },
    { type: "text_delta", text: "第一答" },
  ];
  const makeTl = (extra: MeshEvent[] = []) => ({
    ...foldEvents(
      [...baseEvents, ...extra].map((event, i) => ({
        event,
        seq: i + 1,
        session_id: session.id,
        ts: 2000 + i,
      })),
    ),
    loaded: true,
  });
  act(() => useMesh.setState({ timelines: { s1: makeTl() } }));
  const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  const metrics = { scrollHeight: 1500, clientHeight: 420 };
  setMetrics(box, metrics);
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1080);

  // 贴底发送消息：清空较高输入栏/图片托盘使容器增高，浏览器钳制 scrollTop 向下回退（含 3px 缩放误差），仍保持吸底。
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "贴底追问" } });
  fireEvent.keyDown(input, { key: "Enter", keyCode: 13 });
  metrics.clientHeight = 540;
  box.scrollTop = 957;
  fireEvent.scroll(box);
  expect(box.scrollTop).toBe(960);

  // 随后用户消息与流式输出到来，视图自动紧跟底部。
  metrics.scrollHeight = 1680;
  act(() =>
    useMesh.setState({
      timelines: {
        s1: makeTl([
          { type: "user_message", text: "贴底追问", images: [] },
          { type: "text_delta", text: "流式回复中" },
        ]),
      },
    }),
  );
  expect(box.scrollTop).toBe(1140);

  // 上翻查看历史后，下方流式输出绝不把视角拉回底部，并浮现「查看新消息」。
  box.scrollTop = 260;
  fireEvent.scroll(box);
  metrics.scrollHeight = 1780;
  act(() =>
    useMesh.setState({
      timelines: {
        s1: makeTl([
          { type: "user_message", text: "贴底追问", images: [] },
          { type: "text_delta", text: "流式回复中" },
          { type: "text_delta", text: "，新增流式输出" },
        ]),
      },
    }),
  );
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(260);
  expect(screen.getByRole("button", { name: "查看新消息" })).toBeTruthy();

  // 但用户主动发出新消息时，立即回到新底部并继续贴底跟随。
  fireEvent.change(input, { target: { value: "看历史时追问" } });
  fireEvent.keyDown(input, { key: "Enter", keyCode: 13 });
  metrics.scrollHeight = 1860;
  act(() =>
    useMesh.setState({
      timelines: {
        s1: makeTl([
          { type: "user_message", text: "贴底追问", images: [] },
          { type: "text_delta", text: "流式回复中" },
          { type: "text_delta", text: "，新增流式输出" },
          { type: "user_message", text: "看历史时追问", images: [] },
          { type: "text_delta", text: "新的流式回复" },
        ]),
      },
    }),
  );
  act(() => FakeResizeObserver.flush());
  expect(box.scrollTop).toBe(1320);
  expect(screen.queryByRole("button", { name: "查看新消息" })).toBeNull();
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
