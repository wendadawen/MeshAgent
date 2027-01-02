// 顺手的小动作：↑ 调出发过的消息、消息菜单、会话行改名、抽屉下拖关闭、拖图到聊天区、程序坞角标。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Dialog } from "../src/components/overlays";
import * as connection from "../src/state/connection";
import { bindDockBadge } from "../src/state/notify";
import { useMesh } from "../src/state/store";
import type { Entry } from "../src/state/types";
import { draftOf, setDraft } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { Composer } from "../src/views/composer/Composer";
import { SessionRow } from "../src/views/sidebar/SessionRow";
import { createTestBridge, testCaps, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession, testTimeline } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";
import { stubMatchMedia } from "./fixtures/stubs";

const session = testSession({ id: "s", title: "原名", cwd: "/repo/app" });
const said = (seq: number, text: string): Entry => ({
  kind: "user",
  key: `u${seq}`,
  ts: 1_700_000_000_000 + seq,
  text,
  images: [],
});
let invoke: ReturnType<typeof stubInvoke>;

beforeEach(() => {
  window.localStorage.clear();
  stubMatchMedia(false);
  invoke = stubInvoke();
  invoke.mockResolvedValue({ type: "ok" });
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps());
  resetMeshState({
    hubId: "h",
    connection: testConnectedState("h", "H"),
    sessions: [session],
    activeId: "s",
    timelines: {
      s: {
        ...testTimeline([]),
        entries: [said(1, "第一条"), said(2, "第二条"), said(3, "第二条")],
      },
    },
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("空框按 ↑ 逐条往前调出，↓ 往回翻到空；改过或本来有字就是普通光标键", () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  const press = (key: string) => fireEvent.keyDown(input, { key });
  press("ArrowUp");
  expect(input.value).toBe("第二条");
  press("ArrowUp");
  expect(input.value).toBe("第一条");
  press("ArrowUp");
  expect(input.value).toBe("第一条");
  press("ArrowDown");
  press("ArrowDown");
  expect(input.value).toBe("");

  press("ArrowUp");
  fireEvent.change(input, { target: { value: "第二条改" } });
  press("ArrowUp");
  expect(input.value).toBe("第二条改");
});

it("消息菜单：引用接在已写内容后面，重新编辑放回原文且不丢已写的字", async () => {
  setDraft("s", { text: "写了一半", images: [] });
  render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);
  const open = (item: string) => {
    fireEvent.contextMenu(screen.getByText("第一条"));
    fireEvent.click(within(screen.getByRole("menu")).getByRole("menuitem", { name: item }));
  };
  open("引用");
  expect(draftOf("s").text).toBe("写了一半\n\n> 第一条\n\n");
  act(() => setDraft("s", { text: "写了一半", images: [] }));
  open("重新编辑");
  expect(draftOf("s").text).toBe("第一条\n写了一半");
  await waitFor(() => expect(screen.queryByRole("menu")).toBeNull());
});

it("会话行右键改名：断线时提示并留住输入，连上后保存", async () => {
  render(
    <SessionRow
      session={session}
      active={false}
      unread={false}
      pinned={false}
      runStartedAt={null}
      onSelect={() => undefined}
      onArchive={() => undefined}
    />,
  );
  fireEvent.contextMenu(screen.getByRole("button", { name: /原名/ }));
  fireEvent.click(screen.getByRole("menuitem", { name: "改名" }));
  const input = screen.getByRole<HTMLInputElement>("textbox", { name: "会话名称" });
  fireEvent.change(input, { target: { value: "新名" } });
  act(() => useMesh.setState({ connection: { state: "disconnected", reason: null } }));
  fireEvent.keyDown(input, { key: "Enter" });
  expect(invoke).not.toHaveBeenCalled();
  expect(input.value).toBe("新名");
  act(() => useMesh.setState({ connection: testConnectedState("h", "H") }));
  await act(async () => void fireEvent.keyDown(input, { key: "Enter" }));
  expect(invoke).toHaveBeenCalledWith({ type: "rename_session", session_id: "s", title: "新名" });
  expect(screen.queryByRole("dialog")).toBeNull();
});

it("手机抽屉按住顶部下拖：拖得不够弹回，够远才关；从内容区开始不关", () => {
  stubMatchMedia(true);
  const onClose = vi.fn();
  render(
    <Dialog title="标题" onClose={onClose}>
      <p>内容</p>
    </Dialog>,
  );
  const sheet = screen.getByRole("dialog");
  Object.defineProperty(sheet, "clientHeight", { value: 400 });
  const drag = (from: Element, by: number) => {
    const at = (clientY: number) => [{ identifier: 1, target: from, clientX: 0, clientY }];
    fireEvent.touchStart(from, { touches: at(100), changedTouches: at(100) });
    fireEvent.touchMove(from, { touches: at(100 + by), changedTouches: at(100 + by) });
    const end = new Event("touchend", { bubbles: true });
    Object.defineProperties(end, {
      changedTouches: { value: at(100 + by) },
      timeStamp: { value: performance.now() + 1000 },
    });
    fireEvent(from, end);
  };
  drag(screen.getByText("标题"), 60);
  drag(screen.getByText("内容"), 300);
  expect(onClose).not.toHaveBeenCalled();
  drag(screen.getByText("标题"), 200);
  expect(onClose).toHaveBeenCalledTimes(1);
});

it("文件拖到聊天区任意位置都由输入框接住", () => {
  render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);
  const over = fireEvent.dragOver(screen.getByText("第一条"), {
    dataTransfer: { types: ["Files"], files: [], items: [] },
  });
  expect(over).toBe(false);
});

it("程序坞角标只数等你处理的会话，数字没变不重复设置，断开时清掉", () => {
  const setBadge = vi.fn();
  const waiting = (id: string) => testSession({ id, status: "waiting_approval" });
  const off = bindDockBadge({ ...createTestBridge({}).bridge, setBadge });
  act(() => useMesh.setState({ sessions: [waiting("a"), waiting("b")] }));
  act(() =>
    useMesh.setState({ sessions: [waiting("a"), waiting("b"), testSession({ unread: true })] }),
  );
  off();
  expect(setBadge.mock.calls).toEqual([[0], [2], [0]]);
});
