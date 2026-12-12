import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { SessionInfo } from "../src/views/chat/SessionInfo";
import { Composer } from "../src/views/composer/Composer";

const session = makeSession({ id: "s1", title: "输入测试", provider: "codex", model: "mock" });

beforeEach(() => {
  useMesh.setState({
    sessions: [session],
    activeId: session.id,
    timelines: {},
    drafts: {},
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
