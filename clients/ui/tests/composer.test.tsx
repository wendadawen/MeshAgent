import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Composer } from "../src/views/composer/Composer";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import type { ImageAttachment, Reply } from "../src/protocol";

const session = makeSession({ id: "s1", title: "输入测试", provider: "codex", model: "mock" });

beforeEach(() => {
  usePrefs.setState({ sendKey: "enter" });
  useMesh.setState({
    hubId: "hub-a",
    hubs: [],
    sessions: [session],
    providers: PROVIDERS,
    activeId: session.id,
    timelines: {},
    drafts: {},
    hubDrafts: {},
    dialog: null,
    lightbox: null,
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

it("Mac 中文输入法组词与上屏补发 keyCode 229 不误发，随后真实回车立即发送", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");

  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "nihao" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: true });
  expect(connection.invoke).not.toHaveBeenCalled();

  input.value = "你好";
  fireEvent.compositionEnd(input);
  expect(useMesh.getState().drafts[session.id]?.text).toBe("你好");
  fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
  expect(connection.invoke).not.toHaveBeenCalled();

  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
  expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ type: "send_message", text: "你好" }),
  );
});

it("Mac 发送快捷键仅响应设定组合，忽略 Alt/多余修饰键", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "内容" } });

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
      expect.objectContaining({ type: "send_message", text: "内容" }),
    ),
  );
});

it("手机无硬件键盘时回车换行不误发，组词提交后点击发送准确发出且停止不强弹键盘", async () => {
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

  input.blur();
  fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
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

it("Mac 停止保留草稿与输入框焦点，切换不串草稿，弹窗打开时不抢焦点", () => {
  const running = { ...session, status: "running" as const };
  const other = makeSession({ id: "s2", title: "会话二", provider: "codex", model: "mock" });
  useMesh.setState({
    sessions: [running, other],
    activeId: running.id,
    drafts: {
      [running.id]: { text: "还在写", images: [] },
      [other.id]: { text: "另一条", images: [] },
    },
  });

  const view = render(<Composer session={running} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(document.activeElement).toBe(input);
  expect(input.selectionStart).toBe(3);

  // 点击停止时 mousedown 不抢走光标，键盘触发点击也能把焦点交回输入框
  const stop = screen.getByRole("button", { name: "停止当前执行" });
  expect(fireEvent.mouseDown(stop)).toBe(false);
  stop.focus();
  fireEvent.click(stop);
  expect(document.activeElement).toBe(input);
  expect(useMesh.getState().drafts[running.id]?.text).toBe("还在写");

  // 切会话草稿保持独立
  view.rerender(<Composer session={other} />);
  expect(input.value).toBe("另一条");
  expect(useMesh.getState().drafts[running.id]?.text).toBe("还在写");

  // 弹窗打开时不抢焦点
  const outside = document.createElement("button");
  document.body.appendChild(outside);
  outside.focus();
  act(() => {
    useMesh.setState((s) => ({ dialog: { kind: "new_hub" }, focusTick: s.focusTick + 1 }));
  });
  expect(document.activeElement).toBe(outside);
  outside.remove();
});

it("在途发送期间重输相同文案不被旧回包误清；异步读图切 Hub 绝不写入另一主机同名会话", async () => {
  let finishSend: (reply: Reply) => void = () => undefined;
  vi.mocked(connection.invoke).mockImplementationOnce(
    () =>
      new Promise<Reply>((resolve) => {
        finishSend = resolve;
      }),
  );
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "同样内容" } });
  fireEvent.click(screen.getByTitle("发送"));
  fireEvent.change(input, { target: { value: "" } });
  fireEvent.change(input, { target: { value: "同样内容" } });
  const freshSnapshot = useMesh.getState().drafts[session.id];
  finishSend({ type: "ok" });
  await waitFor(() => expect(screen.getByTitle("发送").hasAttribute("disabled")).toBe(false));
  expect(useMesh.getState().drafts[session.id]).toBe(freshSnapshot);
  expect(useMesh.getState().drafts[session.id]?.text).toBe("同样内容");

  let finishRead: (img: ImageAttachment | null) => void = () => undefined;
  vi.spyOn(ComposerParts, "readImage").mockImplementationOnce(
    () =>
      new Promise<ImageAttachment | null>((resolve) => {
        finishRead = resolve;
      }),
  );
  const file = new File(["png"], "a.png", { type: "image/png" });
  fireEvent.paste(input, { clipboardData: { files: [file] } });
  act(() => useMesh.setState({ hubId: "hub-b", drafts: {} }));
  finishRead({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" });
  await Promise.resolve();
  await Promise.resolve();
  expect(useMesh.getState().drafts[session.id]).toBeUndefined();
});

it("WKWebView 漏发 compositionend 时普通 Enter 正常发送，组合态与同帧伴随 Enter 不误发且在途可连发", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");

  // 1. compositionstart 后未触发 compositionend，直接按普通 Enter（isComposing: false, keyCode: 13）必须发送。
  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "漏发结束也能发" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(useMesh.getState().drafts[session.id]?.text).toBe("");
  expect(connection.invoke).toHaveBeenCalledWith(
    expect.objectContaining({ type: "send_message", text: "漏发结束也能发" }),
  );

  // 2. 组合态 Enter 不发送，紧接着下一次普通 Enter 立即发送。
  vi.mocked(connection.invoke).mockClear();
  fireEvent.change(input, { target: { value: "组合态测试" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: true });
  expect(connection.invoke).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ type: "send_message", text: "组合态测试" }),
  );

  // 3. compositionend 同帧伴随 Enter 不误发，下一按普通 Enter 立即发送。
  vi.mocked(connection.invoke).mockClear();
  fireEvent.compositionStart(input);
  input.value = "同帧上屏";
  fireEvent.compositionEnd(input);
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(connection.invoke).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(connection.invoke).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ type: "send_message", text: "同帧上屏" }),
  );

  // 4. 上一条 send_message RPC 仍在途时，乐观清空后继续输入并按 Enter 立即发出第二条。
  vi.mocked(connection.invoke).mockClear();
  let finishFirst: (reply: Reply) => void = () => undefined;
  vi.mocked(connection.invoke).mockImplementationOnce(
    () =>
      new Promise<Reply>((resolve) => {
        finishFirst = resolve;
      }),
  );
  fireEvent.change(input, { target: { value: "第一句在途" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(useMesh.getState().drafts[session.id]?.text).toBe("");
  fireEvent.change(input, { target: { value: "紧接第二句" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(connection.invoke).toHaveBeenCalledTimes(2);
  expect(connection.invoke).toHaveBeenNthCalledWith(
    2,
    expect.objectContaining({ type: "send_message", text: "紧接第二句" }),
  );
  finishFirst({ type: "ok" });
});

it("图片附件上限放宽至 20 张且受 20 MB 总大小保护，超限时弹出中文提示", async () => {
  vi.spyOn(ComposerParts, "readImage").mockImplementation(async (f, mime) => ({
    name: f.name,
    mime_type: mime || "image/png",
    data_base64: "QUFB",
  }));
  useMesh.setState({ toasts: [] });
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");

  const smallFiles = Array.from(
    { length: 21 },
    (_, i) => new File(["x"], `img-${i}.png`, { type: "image/png" }),
  );
  fireEvent.paste(input, { clipboardData: { files: smallFiles } });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(20));
  expect(useMesh.getState().toasts.some((t) => t.text.includes("一次最多 20 张图片"))).toBe(true);

  act(() => useMesh.setState({ drafts: {}, toasts: [] }));
  const largeFiles = [0, 1, 2].map((i) => {
    const f = new File(["x"], `big-${i}.png`, { type: "image/png" });
    Object.defineProperty(f, "size", { value: 8 * 1024 * 1024 });
    return f;
  });
  fireEvent.paste(input, { clipboardData: { files: largeFiles } });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(2));
  expect(useMesh.getState().toasts.some((t) => t.text.includes("图片总大小不能超过 20 MB"))).toBe(
    true,
  );
});
