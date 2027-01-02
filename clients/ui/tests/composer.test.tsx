import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { ingest, useMesh } from "../src/state/store";
import { openNewChat } from "../src/state/actions";
import { draftOf, insertToComposer } from "../src/state/ui";
import { NewChat } from "../src/views/chat/NewChat";
import { Flow } from "../src/views/chat/Flow";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Composer } from "../src/views/composer/Composer";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import type { Command, ImageAttachment, Reply } from "../src/protocol";
import { defaultHubReply, testCaps, testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testEnvelope } from "./fixtures/domain";
import { invokeMock, stubInvoke } from "./fixtures/invoke";
import { stubMatchMedia } from "./fixtures/stubs";

const EMPTY_RANGE = { start: 0, end: -1, topPx: 0, bottomPx: 0 };
const session = makeSession({ id: "s1", title: "输入测试", provider: "codex", model: "mock" });
const imageFile = (name: string, size = 32) =>
  Object.defineProperty(new File(["x"], name, { type: "image/png" }), "size", { value: size });

beforeEach(() => {
  window.localStorage.clear();
  usePrefs.setState({ sendKey: "enter" });
  resetMeshState({
    hubId: "hub-a",
    sessions: [session],
    providers: PROVIDERS,
    activeId: session.id,
    connection: testConnectedState("hub", "测试", { latestSeq: 0, latencyMs: 1 }),
  });
  stubInvoke().mockImplementation(async (c) => defaultHubReply(c));
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("斜杠不弹菜单、不接管导航键，回车按原文发送", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "/" } });
  expect(screen.queryByText("/help")).toBeNull();
  for (const key of ["ArrowDown", "ArrowUp", "Tab"]) {
    expect(fireEvent.keyDown(input, { key })).toBe(true);
  }
  expect(invokeMock).not.toHaveBeenCalled();
  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
  expect(invokeMock).toHaveBeenCalledWith(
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
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", text }),
    );
    expect(useMesh.getState().timelines).toEqual({});
  },
);

it("从会话信息手动压缩上下文，运行中或归档后不显示", async () => {
  render(<SessionInfo session={session} />);
  const button = screen.getByRole("button", { name: "压缩上下文" });
  fireEvent.click(button);
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledWith({
      type: "compact_session",
      session_id: session.id,
    }),
  );
  act(() => useMesh.setState({ sessions: [{ ...session, status: "running" }] }));
  expect(screen.queryByRole("button", { name: /压缩上下文|休眠/ })).toBeNull();
  act(() => useMesh.setState({ sessions: [{ ...session, archived: true }] }));
  expect(screen.queryByRole("button", { name: /压缩上下文|启动/ })).toBeNull();
});

it("输入舱始终仅展示单个动作按钮：忙且空白显示停止，输入后换成发送；停止针对原会话", async () => {
  const running = { ...session, status: "running" as const };
  useMesh.setState({ sessions: [running], activeId: running.id });
  render(<Composer session={running} />);
  const input = screen.getByRole("textbox");

  // 忙且输入为空：仅展示单个停止按钮，不出现多余的排队/插话按钮与模式切换胶囊。
  const stop = screen.getByRole("button", { name: "停止当前执行" });
  expect(screen.queryByRole("button", { name: "加入排队" })).toBeNull();
  expect(screen.queryByRole("button", { name: "插话" })).toBeNull();
  expect(screen.queryByRole("button", { name: /当前模式：/ })).toBeNull();

  // 停止始终针对原会话，且保留其他状态。
  useMesh.setState({ activeId: "s2" });
  fireEvent.click(stop);
  expect(invokeMock).toHaveBeenCalledExactlyOnceWith({
    type: "interrupt_session",
    session_id: session.id,
  });

  // 输入内容后同一位置换成插话，不堆出插话/排队切换胶囊。
  fireEvent.change(input, { target: { value: "还在写，先别发" } });
  expect(screen.queryByRole("button", { name: "停止当前执行" })).toBeNull();
  expect(screen.getByRole("button", { name: "插话" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: /当前模式：/ })).toBeNull();
  expect(screen.queryByRole("button", { name: "加入排队" })).toBeNull();
});

it("忙时已有排队消息且输入为空：再按一次 Enter 或点击立即发送会触发 promote_queued_message", async () => {
  const running = { ...session, provider: "agy" as const, status: "running" as const };
  useMesh.setState({
    sessions: [running],
    queues: { s1: [{ id: "q1", text: "稍后执行", images: [] }] },
  });
  render(<Composer session={running} />);
  expect(screen.getByTitle("立即发送")).toBeTruthy();

  fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith({
      type: "promote_queued_message",
      session_id: "s1",
      queue_id: "q1",
      idempotency_key: expect.any(String),
    }),
  );

  // 点击排队条上的立即发送按钮同样可用。
  invokeMock.mockClear();
  fireEvent.click(screen.getByTitle("立即发送"));
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith({
      type: "promote_queued_message",
      session_id: "s1",
      queue_id: "q1",
      idempotency_key: expect.any(String),
    }),
  );
});

it("连按两次回车：第一次排队立即可见，第二次立即发送队首，不必等 Hub 确认；长按重复不算", async () => {
  const running = { ...session, provider: "mock" as const, status: "running" as const };
  useMesh.setState({ sessions: [running] });
  const reply = deferred<Reply>();
  const calls: Command[] = [];
  invokeMock.mockImplementation((c) => {
    calls.push(c);
    return c.type === "send_message" ? reply.promise : Promise.resolve({ type: "ok" });
  });
  render(<Composer session={running} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "改一下方向" } });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(screen.getByText("改一下方向")).toBeTruthy();
  fireEvent.keyDown(input, { key: "Enter", repeat: true });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(calls.map((c) => c.type)).toEqual(["send_message"]);

  await act(async () => {
    reply.resolve({ type: "message_accepted", queued: true });
    const key = calls[0]?.type === "send_message" ? calls[0].idempotency_key : undefined;
    const item = { id: "q1", text: "改一下方向", images: [], send_key: key };
    ingest([testEnvelope(1, session.id, { type: "queue_updated", queue: [item] })]);
  });
  await waitFor(() => expect(calls.at(-1)).toMatchObject({ type: "promote_queued_message" }));
  expect(calls).toHaveLength(2);
  expect(screen.getAllByText("改一下方向")).toHaveLength(1);
});

it("支持原生插话的 Agent 在忙时输入单钮提交走 steer，不支持原生插话的 Agent 单钮走加入排队", async () => {
  const runningCodex = { ...session, provider: "codex" as const, status: "running" as const };
  const view = render(<Composer session={runningCodex} />);
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "追加要求" } });
  fireEvent.click(screen.getByRole("button", { name: "插话" }));
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", session_id: session.id, steer: true }),
    ),
  );

  invokeMock.mockClear();
  const runningNoSteer = { ...session, provider: "mock" as const, status: "running" as const };
  act(() =>
    useMesh.setState({
      sessions: [runningNoSteer],
      providers: [
        ...PROVIDERS,
        {
          ...PROVIDERS[0]!,
          kind: "mock",
          label: "Mock",
          native_steer: false,
          native_compact: false,
        },
      ],
    }),
  );
  view.rerender(
    <>
      <Composer session={runningNoSteer} />
      <SessionInfo session={runningNoSteer} />
    </>,
  );
  // 空输入显示单停止按钮；输入后换成排队按钮，且不展示伪造的插话或压缩能力。
  expect(screen.getByRole("button", { name: "停止当前执行" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "插话" })).toBeNull();
  expect(screen.queryByRole("button", { name: "压缩上下文" })).toBeNull();
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "下一条任务" } });
  expect(screen.queryByRole("button", { name: "停止当前执行" })).toBeNull();
  invokeMock.mockClear();
  fireEvent.click(screen.getByRole("button", { name: "加入排队" }));
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", session_id: session.id, steer: false }),
    ),
  );
});

it("图片还没处理完就发送：占位可见，文字和图片一起发出，之后选的图留给下一条", async () => {
  const gates = [deferred<ImageAttachment | null>(), deferred<ImageAttachment | null>()];
  let reads = 0;
  vi.spyOn(ComposerParts, "readImage").mockImplementation(() => gates[reads++]!.promise);
  const img = (name: string) => ({ name, mime_type: "image/png", data_base64: btoa(name) });
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  const paste = (name: string) =>
    fireEvent.paste(input, { clipboardData: { files: [imageFile(name)] } });
  const sent = () => invokeMock.mock.calls.flatMap(([c]) => (c.type === "send_message" ? [c] : []));

  // 没写字、只有处理中的图也能发。
  paste("a.png");
  expect(screen.getAllByRole("status", { name: "正在处理图片" })).toHaveLength(1);
  fireEvent.change(input, { target: { value: "看图" } });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(screen.queryByRole("status", { name: "正在处理图片" })).toBeNull();
  expect((input as HTMLTextAreaElement).value).toBe("");
  paste("b.png");
  expect(sent()).toHaveLength(0);

  await act(async () => gates[0]!.resolve(img("a.png")));
  await waitFor(() => expect(sent()).toHaveLength(1));
  expect(sent()[0]).toMatchObject({ text: "看图", images: [{ name: "a.png" }] });

  await act(async () => gates[1]!.resolve(img("b.png")));
  await waitFor(() =>
    expect(useMesh.getState().drafts[session.id]?.images.map((i) => i.name)).toEqual(["b.png"]),
  );
  expect(sent()).toHaveLength(1);
});

it("图片没处理完就发送却失败：文字和处理好的图片都回到输入框", async () => {
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  invokeMock.mockRejectedValue({ code: "invalid_input", detail: "不行" });
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  fireEvent.keyDown(input, { key: "Enter" });
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  await waitFor(() =>
    expect(useMesh.getState().drafts[session.id]?.images.map((i) => i.name)).toEqual(["a.png"]),
  );
});

it("中文输入法组词中与 keyCode 229 的回车不发送，上屏后回车发送一次", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");

  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "nihao" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: true });
  expect(invokeMock).not.toHaveBeenCalled();

  input.value = "你好";
  fireEvent.compositionEnd(input);
  expect(useMesh.getState().drafts[session.id]?.text).toBe("你好");
  fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
  expect(invokeMock).not.toHaveBeenCalled();

  fireEvent.keyDown(input, { key: "Enter" });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.text).toBe(""));
  expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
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
  expect(invokeMock).not.toHaveBeenCalled();

  act(() => usePrefs.setState({ sendKey: "mod" }));
  for (const init of [
    {},
    { shiftKey: true },
    { metaKey: true, shiftKey: true },
    { metaKey: true, altKey: true },
  ]) {
    fireEvent.keyDown(input, { key: "Enter", ...init });
  }
  expect(invokeMock).not.toHaveBeenCalled();

  fireEvent.keyDown(input, { key: "Enter", metaKey: true });
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", text: "内容" }),
    ),
  );
});

it("手机无硬件键盘时回车换行不误发，组词提交后点击发送准确发出且停止不强弹键盘", async () => {
  vi.spyOn(connection, "capabilities").mockReturnValue(
    testCaps({
      platform: "android",
      canNativeNotify: true,
      nativeBackgroundNotify: true,
      canScanQr: true,
      hasHardwareKeyboard: false,
    }),
  );
  const running = { ...session, status: "running" as const };
  useMesh.setState({ sessions: [running], activeId: running.id });
  render(<Composer session={running} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(input.getAttribute("enterKeyHint")).toBe("enter");

  input.blur();
  // 空输入时点击单停止按钮不强弹键盘；输入内容后点击单主按钮准确发出。
  fireEvent.click(screen.getByRole("button", { name: "停止当前执行" }));
  expect(invokeMock).toHaveBeenCalledWith({
    type: "interrupt_session",
    session_id: running.id,
  });
  expect(document.activeElement).not.toBe(input);

  invokeMock.mockClear();
  fireEvent.compositionStart(input);
  input.value = "手机中文";
  fireEvent.compositionEnd(input);
  expect(fireEvent.keyDown(input, { key: "Enter" })).toBe(true);
  expect(invokeMock).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "插话" }));
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", text: "手机中文", steer: true }),
    ),
  );
});

it("Mac 停止不抢焦点且焦点回归输入框，切换不串草稿，弹窗打开时不抢焦点", () => {
  const running = { ...session, status: "running" as const };
  const other = makeSession({ id: "s2", title: "会话二", provider: "codex", model: "mock" });
  useMesh.setState({
    sessions: [running, other],
    activeId: running.id,
    drafts: {
      [other.id]: { text: "另一条", images: [] },
    },
  });

  const view = render(<Composer session={running} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(document.activeElement).toBe(input);

  // 空输入时点击停止，mousedown 不抢走光标，键盘触发点击也能把焦点交回输入框。
  const stop = screen.getByRole("button", { name: "停止当前执行" });
  expect(fireEvent.mouseDown(stop)).toBe(false);
  stop.focus();
  fireEvent.click(stop);
  expect(document.activeElement).toBe(input);

  // 输入草稿并切会话，草稿保持独立。
  fireEvent.change(input, { target: { value: "还在写" } });
  view.rerender(<Composer session={other} />);
  expect(input.value).toBe("另一条");
  expect(useMesh.getState().drafts[running.id]?.text).toBe("还在写");

  // 弹窗打开时不抢焦点
  const outside = document.createElement("button");
  document.body.appendChild(outside);
  outside.focus();
  act(() => {
    useMesh.setState((s) => ({ dialog: { kind: "addHub" }, focusTick: s.focusTick + 1 }));
  });
  expect(document.activeElement).toBe(outside);
  outside.remove();
});

it("在途发送期间重输相同文案不被旧回包误清；异步读图切 Hub 绝不写入另一主机同名会话", async () => {
  const send = deferred<Reply>();
  invokeMock.mockReturnValueOnce(send.promise);
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "同样内容" } });
  fireEvent.click(screen.getByTitle("发送"));
  fireEvent.change(input, { target: { value: "" } });
  fireEvent.change(input, { target: { value: "同样内容" } });
  const freshSnapshot = useMesh.getState().drafts[session.id];
  send.resolve({ type: "message_accepted", queued: false });
  await waitFor(() => expect(screen.getByTitle("发送").hasAttribute("disabled")).toBe(false));
  expect(useMesh.getState().drafts[session.id]).toBe(freshSnapshot);
  expect(useMesh.getState().drafts[session.id]?.text).toBe("同样内容");

  const imgRead = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValueOnce(imgRead.promise);
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  act(() => useMesh.setState({ hubId: "hub-b", drafts: {} }));
  imgRead.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" });
  await Promise.resolve();
  await Promise.resolve();
  expect(useMesh.getState().drafts[session.id]).toBeUndefined();
});

it("上一条发送仍在途时，继续输入按回车立即发出第二条", async () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");

  const first = deferred<Reply>();
  invokeMock.mockReturnValueOnce(first.promise);
  fireEvent.change(input, { target: { value: "第一句在途" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(useMesh.getState().drafts[session.id]?.text).toBe("");
  fireEvent.change(input, { target: { value: "紧接第二句" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: false, keyCode: 13 });
  expect(invokeMock).toHaveBeenCalledTimes(2);
  expect(invokeMock).toHaveBeenNthCalledWith(
    2,
    expect.objectContaining({ type: "send_message", text: "紧接第二句" }),
  );
  first.resolve({ type: "message_accepted", queued: false });
});

it("图片附件上限对齐后端为 16 张且受 16 MB Base64 总大小保护，超限时弹出中文提示", async () => {
  vi.spyOn(ComposerParts, "readImage").mockImplementation(async (f, mime) => ({
    name: f.name,
    mime_type: mime || "image/png",
    data_base64: btoa(f.name),
  }));
  useMesh.setState({ toasts: [] });
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");

  const smallFiles = Array.from({ length: 17 }, (_, i) => imageFile(`img-${i}.png`));
  fireEvent.paste(input, { clipboardData: { files: smallFiles } });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(16));
  expect(useMesh.getState().toasts.some((t) => t.text.includes("一次最多 16 张图片"))).toBe(true);

  act(() => useMesh.setState({ drafts: {}, toasts: [] }));
  // 5 MB raw 对应约 6.67 MiB Base64：2 张合计 13.33 MiB 通过，第 3 张 20 MiB 触发 16 MiB Base64 上限。
  const largeFiles = [0, 1, 2].map((i) => imageFile(`big-${i}.png`, 5 * 1024 * 1024));
  fireEvent.paste(input, { clipboardData: { files: largeFiles } });
  await waitFor(() => expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(2));
  expect(
    useMesh.getState().toasts.some((t) => t.text.includes("图片总大小不能超过 16 MB（编码后）")),
  ).toBe(true);
});

const until = async (ready: () => boolean) => {
  for (let i = 0; i < 20 && !ready(); i += 1) await Promise.resolve();
};

it("并行粘贴按会话串行合并，后一批基于最新草稿校验 16 张与 16 MB Base64", async () => {
  const pending: Array<() => void> = [];
  vi.spyOn(ComposerParts, "readImage").mockImplementation(
    (file, mime) =>
      new Promise((resolve) => {
        pending.push(() =>
          resolve({
            name: file.name,
            mime_type: mime || "image/png",
            data_base64: btoa(file.name),
          }),
        );
      }),
  );
  useMesh.setState({ toasts: [] });
  const view = render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  const drain = async (expectedTotal: number, maxConcurrency = 2) => {
    for (let done = 0; done < expectedTotal;) {
      await until(() => pending.length > 0);
      expect(pending.length).toBeLessThanOrEqual(maxConcurrency);
      const batch = pending.splice(0);
      done += batch.length;
      batch.forEach((finish) => finish());
    }
  };
  fireEvent.paste(input, {
    clipboardData: { files: Array.from({ length: 14 }, (_, i) => imageFile(`a-${i}.png`, 32)) },
  });
  fireEvent.paste(input, {
    clipboardData: { files: Array.from({ length: 5 }, (_, i) => imageFile(`b-${i}.png`, 32)) },
  });
  // 单批小图并发解码上限为 2，且第二批排队等待第一批落盘后才校验剩余张数。
  await until(() => pending.length === 2);
  await drain(14, 2);
  await until(() => pending.length === 2);
  expect(pending).toHaveLength(2);
  await drain(2, 2);
  await until(() => (useMesh.getState().drafts[session.id]?.images.length ?? 0) === 16);
  expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(16);
  expect(useMesh.getState().toasts.some((t) => t.text.includes("一次最多 16 张图片"))).toBe(true);

  const mb5 = 5 * 1024 * 1024;
  const big = "A".repeat(Math.ceil(mb5 / 3) * 4);
  pending.length = 0;
  vi.spyOn(ComposerParts, "readImage").mockImplementation(
    (file) =>
      new Promise((resolve) => {
        pending.push(() =>
          resolve({ name: file.name, mime_type: "image/png", data_base64: `${file.name}${big}` }),
        );
      }),
  );
  act(() => useMesh.setState({ drafts: {}, toasts: [] }));
  fireEvent.paste(input, {
    clipboardData: { files: [0, 1, 2].map((i) => imageFile(`big-${i}.png`, mb5)) },
  });
  fireEvent.paste(input, { clipboardData: { files: [imageFile("overflow.png", mb5)] } });
  // 大图（>350 KB）降为并发 1 串行解码；big-2（累计 20 MiB Base64 > 16 MiB）在预检阶段即拦截，仅前 2 张进入 readImage。
  await until(() => pending.length === 1);
  expect(pending).toHaveLength(1);
  view.unmount();

  await drain(2, 1);
  await until(() => (useMesh.getState().drafts[session.id]?.images.length ?? 0) === 2);
  expect(pending).toHaveLength(0);
  expect(useMesh.getState().drafts[session.id]?.images).toHaveLength(2);
  expect(
    useMesh.getState().toasts.some((t) => t.text.includes("图片总大小不能超过 16 MB（编码后）")),
  ).toBe(true);
});

it("连续同行打字不反复写全局草稿也不先缩成 0px 强制回流，Enter 发送仍立刻清空", () => {
  const rafQueue: FrameRequestCallback[] = [];
  vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
    rafQueue.push(cb);
    return rafQueue.length;
  });
  vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);

  let storeUpdates = 0;
  const off = useMesh.subscribe(() => {
    storeUpdates += 1;
  });
  try {
    render(<Composer session={session} />);
    const input = screen.getByRole<HTMLTextAreaElement>("textbox");
    Object.defineProperty(input, "clientHeight", { configurable: true, get: () => 40 });
    Object.defineProperty(input, "scrollHeight", { configurable: true, get: () => 40 });
    const setPropSpy = vi.spyOn(input.style, "setProperty");

    // 首个字符跨越空->非空边界会刷新一次按钮与 store，后续连续同行按键零 store 扇出、零 --ta-h:0px 回流
    fireEvent.change(input, { target: { value: "你" } });
    const afterFirst = storeUpdates;
    for (const next of ["你好", "你好世", "你好世界", "你好世界测", "你好世界测试"]) {
      fireEvent.change(input, { target: { value: next } });
    }
    act(() => {
      while (rafQueue.length > 0) rafQueue.shift()?.(16);
    });
    expect(storeUpdates).toBe(afterFirst);
    expect(setPropSpy).not.toHaveBeenCalledWith("--ta-h", "0px");

    fireEvent.keyDown(input, { key: "Enter", keyCode: 13 });
    expect(input.value).toBe("");
    expect(invokeMock).toHaveBeenCalledWith(
      expect.objectContaining({ type: "send_message", text: "你好世界测试" }),
    );
  } finally {
    off();
  }
});

it("鼠标按下发送或权限切换按钮时阻止默认失焦，不打断输入框连续打字", () => {
  render(<Composer session={session} />);
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  input.focus();
  fireEvent.change(input, { target: { value: "不断焦点" } });

  const sendBtn = screen.getByRole("button", { name: "发送" });
  const permBtn = screen.getByRole("button", { name: /当前权限/ });
  expect(fireEvent.mouseDown(permBtn)).toBe(false);
  expect(fireEvent.mouseDown(sendBtn)).toBe(false);
  expect(document.activeElement).toBe(input);
});

it("桌面端存在 [data-decision-dock] 或搜索框聚焦时不抢焦点；移动端 focusTick 可聚焦且权限钮不收键盘", () => {
  const other = makeSession({ id: "s2", title: "会话二", provider: "codex", model: "mock" });
  useMesh.setState({ sessions: [session, other], activeId: session.id });
  const dock = document.createElement("div");
  dock.setAttribute("data-decision-dock", "");
  const search = document.createElement("input");
  search.setAttribute("role", "searchbox");
  document.body.append(dock, search);
  try {
    const view = render(<Composer session={session} />);
    const input = screen.getByRole<HTMLTextAreaElement>("textbox");
    expect(document.activeElement).not.toBe(input);

    dock.remove();
    search.focus();
    view.rerender(<Composer session={other} />);
    expect(document.activeElement).toBe(search);
    view.unmount();
  } finally {
    dock.remove();
    search.remove();
  }

  vi.spyOn(connection, "capabilities").mockReturnValue(
    testCaps({ platform: "android", hasHardwareKeyboard: false }),
  );
  render(<Composer session={session} />);
  const mobileInput = screen.getByRole<HTMLTextAreaElement>("textbox");
  expect(document.activeElement).not.toBe(mobileInput);
  act(() => insertToComposer(session.id, "@src/main.ts:1"));
  expect(document.activeElement).toBe(mobileInput);
  expect(fireEvent.mouseDown(screen.getByRole("button", { name: /当前权限/ }))).toBe(false);
  expect(document.activeElement).toBe(mobileInput);
});

it("手机在模型菜单里切换需审批；Mac 菜单里没有这一项，仍用输入框里的按钮", () => {
  const open = () => fireEvent.click(screen.getByRole("button", { expanded: false }));
  const view = render(<Composer session={session} />);
  open();
  expect(screen.queryByRole("switch", { name: "需审批" })).toBeNull();
  view.unmount();

  stubMatchMedia(true);
  render(<Composer session={session} />);
  open();
  fireEvent.click(screen.getByRole("switch", { name: "需审批" }));
  expect(invokeMock).toHaveBeenCalledWith({
    type: "set_session_permission",
    session_id: session.id,
    permission: "ask",
  });
});

it("焦点在右侧工作区时打字和缩放键不被抢回输入框", () => {
  render(
    <>
      <div data-workspace-panel="true">
        <div tabIndex={0} data-testid="viewport" />
      </div>
      <Composer session={session} />
    </>,
  );
  const viewport = screen.getByTestId("viewport");
  viewport.focus();
  fireEvent.keyDown(viewport, { key: "+" });
  expect(document.activeElement).toBe(viewport);
});

it("只有一张处理中的图片时按回车就发出它，不会去发排队的队首", async () => {
  const running = { ...session, status: "running" as const };
  useMesh.setState({
    sessions: [running],
    queues: { s1: [{ id: "q1", text: "排队的", images: [] }] },
  });
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  render(<Composer session={running} />);
  const input = screen.getByRole("textbox");
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  fireEvent.keyDown(input, { key: "Enter" });
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ type: "send_message", images: [expect.anything()] }),
    ),
  );
});

it("新建页图片没处理完就发送：输入框立即清空，之后写的字不混进首条消息", async () => {
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  invokeMock.mockImplementation(async (c) =>
    c.type === "create_session"
      ? { type: "session", ...session, id: "created" }
      : defaultHubReply(c),
  );
  openNewChat({ noDir: true });
  render(
    <NewChat
      draft={useMesh.getState().newChat!}
      narrow={false}
      collapsed={false}
      onExpand={() => {}}
    />,
  );
  const input = screen.getByRole<HTMLTextAreaElement>("textbox");
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  fireEvent.change(input, { target: { value: "首条" } });
  fireEvent.click(screen.getByTitle("发送"));
  expect(input.value).toBe("");
  fireEvent.change(input, { target: { value: "后来写的" } });
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  await waitFor(() =>
    expect(invokeMock).toHaveBeenCalledWith(
      expect.objectContaining({
        type: "send_message",
        text: "首条",
        images: [expect.objectContaining({ name: "a.png" })],
      }),
    ),
  );
  expect(draftOf("created").text).toBe("后来写的");
});

it("新建页图片没处理完就发送、建会话却失败：文字和图片都回到新建页", async () => {
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  invokeMock.mockRejectedValue({ code: "invalid_input", detail: "不行" });
  openNewChat({ noDir: true });
  const draft = useMesh.getState().newChat!;
  render(<NewChat draft={draft} narrow={false} collapsed={false} onExpand={() => {}} />);
  const input = screen.getByRole("textbox");
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  fireEvent.change(input, { target: { value: "首条" } });
  await act(async () => fireEvent.click(screen.getByTitle("发送")));
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  await waitFor(() =>
    expect(draftOf(draft.key)).toMatchObject({ text: "首条", images: [{ name: "a.png" }] }),
  );
});

it("新建页只贴了一张图就发送、图片却处理失败：不建空会话", async () => {
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  openNewChat({ noDir: true });
  render(
    <NewChat
      draft={useMesh.getState().newChat!}
      narrow={false}
      collapsed={false}
      onExpand={() => {}}
    />,
  );
  fireEvent.paste(screen.getByRole("textbox"), { clipboardData: { files: [imageFile("a.png")] } });
  await act(async () => fireEvent.click(screen.getByTitle("发送")));
  await act(async () => gate.resolve(null));
  await act(async () => new Promise((r) => setTimeout(r)));
  expect(invokeMock.mock.calls.map(([c]) => c.type)).not.toContain("create_session");
});

it("超时回填的原文又加了一张处理中的图再发送：内容变了，换新的发送键", async () => {
  invokeMock.mockRejectedValueOnce({ code: "timeout", detail: "" });
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  render(<Composer session={session} />);
  const input = screen.getByRole("textbox");
  fireEvent.change(input, { target: { value: "看图" } });
  await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
  fireEvent.paste(input, { clipboardData: { files: [imageFile("a.png")] } });
  await act(async () => fireEvent.keyDown(input, { key: "Enter" }));
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  await waitFor(() => expect(sentKeys()).toHaveLength(2));
  expect(new Set(sentKeys()).size).toBe(2);
});

const sentKeys = () =>
  invokeMock.mock.calls.flatMap(([c]) => (c.type === "send_message" ? [c.idempotency_key] : []));

it("只发一张还在处理的图：对话里立刻有图片占位", async () => {
  const gate = deferred<ImageAttachment | null>();
  vi.spyOn(ComposerParts, "readImage").mockReturnValue(gate.promise);
  render(
    <>
      <Flow
        session={session}
        entries={[]}
        loaded
        loadingMore={false}
        range={EMPTY_RANGE}
        topSpacerRef={{ current: null }}
        bottomSpacerRef={{ current: null }}
      />
      <Composer session={session} />
    </>,
  );
  fireEvent.paste(screen.getByRole("textbox"), { clipboardData: { files: [imageFile("a.png")] } });
  await act(async () => fireEvent.click(screen.getByTitle("发送")));
  expect(screen.getByRole("status", { name: "正在处理图片" })).toBeTruthy();
  await act(async () =>
    gate.resolve({ name: "a.png", mime_type: "image/png", data_base64: "QUFB" }),
  );
  expect(screen.queryByRole("status", { name: "正在处理图片" })).toBeNull();
});
