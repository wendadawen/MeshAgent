import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import type { Event as MeshEvent } from "../src/protocol";
import { ChatView } from "../src/views/chat/ChatView";
import { AppShell } from "../src/views/AppShell";

const session = makeSession({
  id: "s1",
  title: "读消息",
  provider: "cursor",
  model: "grok",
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
  if (done)
    events.push({
      type: "turn_finished",
      turn_id: "t1",
      provider: null,
      model: null,
      ok: true,
      interrupted: false,
      error: null,
      duration_ms: 200,
      wait_ms: 0,
      usage: null,
    });
  return {
    ...foldEvents(
      events.map((event, i) => ({ event, seq: i + 1, session_id: session.id, ts: 1000 + i })),
    ),
    loaded: true,
  };
}
beforeEach(() => {
  vi.stubGlobal("matchMedia", () => ({
    matches: true,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }));
  useMesh.setState({
    hubId: "test",
    activeId: session.id,
    mode: "chat",
    narrowView: "chat",
    sessions: [session],
    dialog: null,
    lightbox: null,
    drafts: {},
    timelines: { s1: reply(true) },
    queues: {},
    providers: [],
    connection: {
      state: "connected",
      server: {
        node_id: "hub",
        name: "test",
        version: "1",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "",
      },
      latestSeq: 7,
      latencyMs: 1,
      via: "lan",
    },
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
  const mark = { type: "mark_session_read", session_id: "s1" };
  expect(connection.invoke).not.toHaveBeenCalledWith(mark);
  const text = screen.getByText("这是最终结论");
  fireEvent.pointerDown(text);
  fireEvent.wheel(text);
  expect(
    vi.mocked(connection.invoke).mock.calls.filter(([cmd]) => cmd.type === "mark_session_read"),
  ).toEqual([[mark]]);
});

it("执行中展示过程；完成后折叠，结论可直接阅读，展开能找回原文", () => {
  act(() => useMesh.setState({ timelines: { s1: reply(false) } }));
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  expect(screen.getByText("我先看看日志")).toBeTruthy();
  act(() => useMesh.setState({ timelines: { s1: reply(true) } }));
  expect(screen.queryByText("我先看看日志")).toBeNull();
  expect(screen.getByText("这是最终结论").closest("[data-reply-start]")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /查看执行过程/ }));
  expect(screen.getByText("我先看看日志")).toBeTruthy();
});

it("初次加载定位长回复开头，之后事件不抢走手动滚动的位置", () => {
  const size = vi
    .spyOn(HTMLElement.prototype, "getBoundingClientRect")
    .mockImplementation(function (this: HTMLElement) {
      return new DOMRect(0, this.dataset.replyStart ? 450 : 50, 390, 700);
    });
  const view = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  const replyNode = screen.getByText("这是最终结论").closest("[data-reply-start]");
  expect(replyNode).toBeTruthy();
  const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
  expect(box?.scrollTop).toBe(400);
  if (!box) throw new Error("缺少对话滚动区域");
  box.scrollTop = 120;
  act(() => useMesh.setState({ timelines: { s1: reply(true) } }));
  expect(box.scrollTop).toBe(120);
  size.mockRestore();
});

it("插话留在原轮，折叠后仍可看到用户输入；来自其他轮次的内容不显示", () => {
  const events: MeshEvent[] = [
    { type: "turn_started", turn_id: "here", kind: "chat" },
    { type: "text_delta", text: "进度" },
    { type: "user_steered", turn_id: "elsewhere", text: "其他会话", images: [] },
    { type: "user_steered", turn_id: "here", text: "只改必要的内容", images: [] },
    { type: "text_delta", text: "已完成" },
    {
      type: "turn_finished",
      turn_id: "here",
      ok: true,
      interrupted: false,
      error: null,
      duration_ms: 200,
      wait_ms: 0,
      model: null,
      provider: null,
      usage: null,
    },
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
