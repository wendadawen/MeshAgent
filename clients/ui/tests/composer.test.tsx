import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { insertToComposer } from "../src/state/ui";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Composer } from "../src/views/composer/Composer";

const session = makeSession({ id: "s1", title: "输入测试", provider: "codex", model: "mock" });

beforeEach(() => {
  usePrefs.setState({ sendKey: "enter" });
  useMesh.setState({
    sessions: [session],
    providers: PROVIDERS,
    activeId: session.id,
    timelines: {},
    drafts: {},
    dialog: null,
    lightbox: null,
    composerInsert: null,
    connection: {
      state: "connected",
      server: {
        node_id: "hub",
        name: "测试",
        version: "1",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "",
      },
      latestSeq: 0,
      latencyMs: 1,
      via: "lan",
    },
  });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it("斜杠不弹菜单、不接管导航键，回车按原文发送", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "/" } });
  expect(screen.queryByText("/help")).toBeNull();
  for (const key of ["ArrowDown", "ArrowUp", "Tab"]) {
    expect(fireEvent.keyDown(input, { key })).toBe(true);
  }
  expect(connection.invoke).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
  expect(connection.invoke).toHaveBeenCalledWith(
    expect.objectContaining({ type: "send_message", text: "/" }),
  );
});

it.each(["/compact", "/clear", "/model", "/help", "/tmp/file.md"])(
  "点击发送时把 %s 当作普通消息，不执行本地操作",
  async (text) => {
    render(<Composer session={session} />);
    fireEvent.change(screen.getByRole("textbox"), { target: { value: text } });
    fireEvent.click(screen.getByTitle("发送"));
    await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
    expect(connection.invoke).toHaveBeenCalledTimes(1);
    expect(connection.invoke).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", text }),
    );
    expect(useMesh.getState().timelines).toEqual({});
  },
);

it("从会话信息手动压缩上下文，运行中或归档后禁用", async () => {
  const view = render(<SessionInfo session={session} />);
  const button = screen.getByRole("button", { name: "压缩上下文" });
  fireEvent.click(button);
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledWith({
      type: "compact_session",
      session_id: session.id,
    }),
  );
  view.rerender(<SessionInfo session={{ ...session, status: "running" }} />);
  expect(button.hasAttribute("disabled")).toBe(true);
  view.rerender(<SessionInfo session={{ ...session, archived: true }} />);
  expect(button.hasAttribute("disabled")).toBe(true);
});

it("忙时输入不挤掉停止按钮；停止针对原会话，保留文字，不夹带发送或打断下一条", async () => {
  const running = { ...session, status: "running" as const };
  useMesh.setState({ sessions: [running], activeId: running.id });
  render(<Composer session={running} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "还在写，先别发" } });
  const stop = screen.getByRole("button", { name: "停止当前执行" });
  expect(screen.getByRole("button", { name: "加入排队" })).toBeTruthy();
  useMesh.setState({ activeId: "s2" });
  fireEvent.click(stop);
  expect(connection.invoke).toHaveBeenCalledExactlyOnceWith({
    type: "interrupt_session",
    session_id: session.id,
  });
  expect(useMesh.getState().drafts[session.id]?.text).toBe("还在写，先别发");
});

it("忙时空白回车不会提升队列里的消息或中断执行", () => {
  const running = { ...session, status: "running" as const };
  useMesh.setState({
    sessions: [running],
    queues: { s1: [{ id: "q", text: "稍后执行", images: [], queued_at: 0 }] },
  });
  render(<Composer session={running} />);
  fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
  expect(connection.invoke).not.toHaveBeenCalled();
  expect(screen.queryByTitle("立即发送")).toBeNull();
});

it.each([
  ["插话", true],
  ["加入排队", false],
] as const)("支持原生插话时可独立选择%s，绝不先停止", async (action, steer) => {
  const running = { ...session, status: "running" as const };
  render(<Composer session={running} />);
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "追加要求" } });
  fireEvent.click(screen.getByRole("button", { name: action }));
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", session_id: session.id, steer }),
    ),
  );
});

it("没有原生插话或压缩能力的 Agent 只能排队，不能展示模拟能力", () => {
  const running = { ...session, provider: "cursor" as const, status: "running" as const };
  render(
    <>
      <Composer session={running} />
      <SessionInfo session={running} />
    </>,
  );
  expect(screen.queryByRole("button", { name: "插话" })).toBeNull();
  expect(screen.queryByRole("button", { name: "压缩上下文" })).toBeNull();
  expect(screen.getByRole("button", { name: "加入排队" })).toBeTruthy();
});

it("Mac 中文输入法确认（含 WKWebView compositionend 后补发 Enter）不误发送，二次回车才发送", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");

  // WKWebView 顺序：compositionstart -> compositionend -> 紧跟一条 keyCode=13 / isComposing=false 的 Enter
  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "nihao" } });
  input.value = "你好";
  fireEvent.compositionEnd(input);
  expect(useMesh.getState().drafts[session.id]?.text).toBe("你好");
  fireEvent.keyDown(input, { key: "Enter" });
  expect(connection.invoke).not.toHaveBeenCalled();

  // 下一次真实回车应正常发送最终上屏中文
  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
  expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ type: "send_message", text: "你好" }),
  );

  // 标准 Chromium 顺序：keydown(isComposing=true) -> compositionend -> 下一次回车立即发送，不被误吞
  vi.mocked(connection.invoke).mockClear();
  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "测试" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: true });
  fireEvent.compositionEnd(input);
  expect(connection.invoke).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", text: "测试" }),
    ),
  );
});

it("Mac 发送快捷键仅匹配设定组合，Option+Enter 与带修饰键的误触不会发送", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "第一段" } });

  for (const init of [{ shiftKey: true }, { altKey: true }, { metaKey: true }]) {
    fireEvent.keyDown(input, { key: "Enter", ...init });
  }
  expect(connection.invoke).not.toHaveBeenCalled();

  act(() => usePrefs.setState({ sendKey: "mod" }));
  for (const init of [
    {},
    { shiftKey: true },
    { metaKey: true, shiftKey: true },
    { metaKey: true, altKey: true },
  ]) {
    fireEvent.keyDown(input, { key: "Enter", ...init });
  }
  expect(connection.invoke).not.toHaveBeenCalled();

  fireEvent.keyDown(input, { key: "Enter", metaKey: true });
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", text: "第一段" }),
    ),
  );
});

it("手机无硬件键盘时回车换行不误发，组词提交后点击发送准确发出，停止不强弹键盘", async () => {
  vi.spyOn(connection, "capabilities").mockReturnValue({
    platform: "ios",
    canStartLocalHub: false,
    canNativeNotify: true,
    nativeBackgroundNotify: true,
    canManageBatteryOptimization: false,
    canAutoUpdate: false,
    canScanQr: true,
    hasHardwareKeyboard: false,
  });
  const running = { ...session, status: "running" as const };
  useMesh.setState({ sessions: [running], activeId: running.id });
  render(<Composer session={running} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(input.getAttribute("enterKeyHint")).toBe("enter");

  fireEvent.compositionStart(input);
  input.value = "手机中文";
  fireEvent.compositionEnd(input);
  expect(fireEvent.keyDown(input, { key: "Enter" })).toBe(true);
  expect(connection.invoke).not.toHaveBeenCalled();

  const stop = screen.getByRole("button", { name: "停止当前执行" });
  input.blur();
  fireEvent.click(stop);
  expect(connection.invoke).toHaveBeenCalledWith({
    type: "interrupt_session",
    session_id: running.id,
  });
  expect(document.activeElement).not.toBe(input);
  expect(useMesh.getState().drafts[running.id]?.text).toBe("手机中文");

  vi.mocked(connection.invoke).mockClear();
  fireEvent.click(screen.getByRole("button", { name: "插话" }));
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", text: "手机中文", steer: true }),
    ),
  );
});

it("会话草稿独立且切换恢复光标、按光标插入引用，Mac 停止保焦点，弹窗打开时不抢焦点", async () => {
  const other = makeSession({ id: "s2", title: "会话二", provider: "codex", model: "mock" });
  const running = { ...session, status: "running" as const };
  useMesh.setState({
    sessions: [running, other],
    activeId: running.id,
    drafts: {
      [running.id]: { text: "前文后文", images: [] },
      [other.id]: { text: "另一段", images: [] },
    },
  });

  const view = render(<Composer session={running} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(input.selectionStart).toBe(4);
  input.setSelectionRange(2, 2);
  fireEvent.select(input);

  // 切到会话二再切回，各自草稿独立且恢复到原光标位置 2
  view.rerender(<Composer session={other} />);
  expect(input.value).toBe("另一段");
  expect(input.selectionStart).toBe(3);

  view.rerender(<Composer session={running} />);
  expect(input.value).toBe("前文后文");
  expect(input.selectionStart).toBe(2);

  // 在光标 2 处插入文件引用
  insertToComposer(running.id, "src/a.ts");
  await waitFor(() => expect(input.value).toBe("前文 src/a.ts 后文"));
  expect(input.selectionStart).toBe(11);

  // Mac 忙时点击停止：保留草稿并恢复输入框焦点与光标
  const stop = screen.getByRole("button", { name: "停止当前执行" });
  stop.focus();
  fireEvent.click(stop);
  expect(document.activeElement).toBe(input);
  expect(input.selectionStart).toBe(11);
  expect(useMesh.getState().drafts[running.id]?.text).toBe("前文 src/a.ts 后文");

  // 弹窗打开期间 focusTick 递增不抢焦点
  const outside = document.createElement("button");
  document.body.appendChild(outside);
  outside.focus();
  act(() => {
    useMesh.setState((s) => ({ dialog: { kind: "new_hub" }, focusTick: s.focusTick + 1 }));
  });
  expect(document.activeElement).toBe(outside);
  outside.remove();
});

it("覆盖式软键盘抬升可视视口偏移，忽略双指缩放并在收起时复位", () => {
  const listeners = new Map<string, Set<EventListener>>();
  const vv = {
    height: 800,
    offsetTop: 0,
    scale: 1,
    addEventListener: (type: string, fn: EventListener) => {
      const set = listeners.get(type) ?? new Set();
      set.add(fn);
      listeners.set(type, set);
    },
    removeEventListener: (type: string, fn: EventListener) => {
      listeners.get(type)?.delete(fn);
    },
  };
  const prevHeight = window.innerHeight;
  const prevVv = window.visualViewport;
  Object.defineProperty(window, "innerHeight", { value: 800, configurable: true });
  Object.defineProperty(window, "visualViewport", { value: vv, configurable: true });
  try {
    const { container } = render(<Composer session={session} />);
    const wrap = container.firstElementChild as HTMLElement;
    expect(wrap.dataset.kb).toBeUndefined();

    vv.height = 480;
    listeners.get("resize")?.forEach((fn) => fn(new Event("resize")));
    expect(wrap.style.getPropertyValue("--composer-kb")).toBe("320px");
    expect(wrap.dataset.kb).toBe("1");

    // 双指缩放不得误判为软键盘
    vv.scale = 1.5;
    listeners.get("resize")?.forEach((fn) => fn(new Event("resize")));
    expect(wrap.style.getPropertyValue("--composer-kb")).toBe("");
    expect(wrap.dataset.kb).toBeUndefined();

    // 收起键盘恢复
    vv.scale = 1;
    vv.height = 800;
    listeners.get("resize")?.forEach((fn) => fn(new Event("resize")));
    expect(wrap.style.getPropertyValue("--composer-kb")).toBe("");
    expect(wrap.dataset.kb).toBeUndefined();
  } finally {
    Object.defineProperty(window, "innerHeight", { value: prevHeight, configurable: true });
    Object.defineProperty(window, "visualViewport", { value: prevVv, configurable: true });
  }
});
