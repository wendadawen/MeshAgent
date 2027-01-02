// 宽屏后退与前进：⌘[ / ⌘] 与触控板双指横滑沿会话访问轨迹走，工作区内先退出正在看的内容。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { selectSession } from "../src/state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../src/state/back";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { openSettings } from "../src/state/ui";
import { AppShell } from "../src/views/AppShell";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession, testTimeline } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";
import { stubMatchMedia } from "./fixtures/stubs";

const ids = ["a", "b", "c"];
const at = () => useMesh.getState().activeId;
const key = (code: string, value: string) =>
  fireEvent.keyDown(window, { code, key: value, metaKey: true });
/** 一次双指横滑，含停手后的惯性收尾；`dx` 为负即手指向右。 */
const swipe = (target: Element, dx: number, dy = 0) => {
  for (let i = 0; i < 30; i++) fireEvent.wheel(target, { deltaX: dx, deltaY: dy });
  act(() => void vi.advanceTimersByTime(500));
};
const stage = () => document.querySelector("main")!;

beforeEach(() => {
  vi.useFakeTimers();
  window.localStorage.clear();
  stubMatchMedia(false);
  stubInvoke().mockResolvedValue({ type: "ok" });
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  const timelines = Object.fromEntries(ids.map((id) => [id, testTimeline([])]));
  resetMeshState({
    hubId: "h",
    connection: testConnectedState("h", "H"),
    sessions: ids.map((id) => testSession({ id, title: id })),
    timelines,
  });
  render(<AppShell />);
  for (const id of ids) act(() => selectSession(id));
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("快捷键沿访问轨迹后退前进，中文输入法下同样有效，到头不动", () => {
  key("BracketLeft", "[");
  expect(at()).toBe("b");
  key("BracketLeft", "【");
  expect(at()).toBe("a");
  key("BracketLeft", "[");
  expect(at()).toBe("a");
  key("BracketRight", "】");
  expect(at()).toBe("b");
  // 从中间去了别处，原来前面的路作废。
  act(() => selectSession("a"));
  key("BracketRight", "]");
  expect(at()).toBe("a");
  key("BracketLeft", "[");
  expect(at()).toBe("b");
});

it("已删除的会话跳过；设置页后退回到对话", () => {
  act(() => useMesh.setState((s) => ({ sessions: s.sessions.filter((x) => x.id !== "b") })));
  key("BracketLeft", "[");
  expect(at()).toBe("a");
  act(() => openSettings());
  key("BracketLeft", "[");
  expect(useMesh.getState().mode).toBe("chat");
  expect(at()).toBe("a");
});

it("触控板一次横滑只走一处，惯性不连跳；竖滑和横向可滚动的内容不触发", () => {
  swipe(stage(), -20);
  expect(at()).toBe("b");
  swipe(stage(), 20);
  expect(at()).toBe("c");
  swipe(stage(), -20, 40);
  expect(at()).toBe("c");

  const code = document.createElement("div");
  code.style.overflowX = "auto";
  Object.defineProperties(code, { scrollWidth: { value: 900 }, clientWidth: { value: 300 } });
  stage().append(code);
  swipe(code, -20);
  expect(at()).toBe("c");
  code.remove();
});

it("在工作区里后退先退出正在看的内容，在对话里后退不动它", () => {
  const closeFile = vi.fn(() => true);
  const off = registerBackHandler(closeFile, BACK_PRIORITY.view);
  swipe(document.querySelector("[data-workspace-panel]")!, -20);
  expect(closeFile).toHaveBeenCalledTimes(1);
  expect(at()).toBe("c");
  swipe(stage(), -20);
  expect(closeFile).toHaveBeenCalledTimes(1);
  expect(at()).toBe("b");
  off();
});
