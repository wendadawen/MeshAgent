import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import { openNewChat, selectSession, startChat } from "../src/state/actions";
import { usePrefs } from "../src/state/prefs";
import { restoreSessionList, useMesh } from "../src/state/store";
import { ChatView } from "../src/views/chat/ChatView";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Reply } from "../src/protocol";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

const previous = makeSession({
  id: "old",
  title: "另一个任务",
  provider: "agy",
  model: "gemini-2.5-pro",
});
const created = { ...previous, id: "new", title: "" };
const input = {
  provider: previous.provider,
  model: previous.model,
  effort: null,
  fast: false,
  thinking: false,
  permission: previous.permission,
  dir: null,
};
const draft = { text: "这是第一条消息", images: [] };
beforeEach(() => {
  resetMeshState({
    hubId: "hub",
    sessions: [previous],
    providers: PROVIDERS,
    activeId: previous.id,
    timelines: { new: { ...EMPTY_TIMELINE, loaded: true } },
    connection: testConnectedState("hub", "test", { latestSeq: 0, latencyMs: 0 }),
  });
  usePrefs.setState({ last: { permission: "auto", dir: null }, lastByHub: {} });
  vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it("空白聊天只在首次发送时创建；双击不会重复创建，重连列表不抢草稿", async () => {
  openNewChat({ noDir: true });
  const start = useMesh.getState().newChat!;
  restoreSessionList([previous]);
  expect(useMesh.getState().activeId).toBeNull();
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  expect(screen.queryByRole("dialog")).toBeNull();
  fireEvent.change(screen.getByRole("textbox"), { target: { value: draft.text } });
  expect(connection.invoke).not.toHaveBeenCalled();
  vi.mocked(connection.invoke).mockResolvedValueOnce({ type: "session", ...created });
  const send = screen.getByTitle("发送");
  fireEvent.click(send);
  fireEvent.click(send);
  await waitFor(() => expect(connection.invoke).toHaveBeenCalledTimes(2));
  expect(connection.invoke).toHaveBeenNthCalledWith(
    1,
    expect.objectContaining({ type: "create_session", cwd: null, idempotency_key: start.key }),
  );
  expect(vi.mocked(connection.invoke).mock.calls[0]?.[0]).not.toHaveProperty("roster");
  expect(connection.invoke).toHaveBeenNthCalledWith(
    2,
    expect.objectContaining({ type: "send_message", session_id: created.id, text: draft.text }),
  );
  expect(useMesh.getState().drafts[start.key]).toBeUndefined();
  expect(useMesh.getState().activeId).toBe(created.id);
  expect(useMesh.getState().modelPrefs.last_provider).toBe(created.provider);
  expect(usePrefs.getState().lastByHub["hub"]).toEqual({ permission: "auto", dir: null });
});

it("首发等待期间切换会话不串台；发送失败把原文留在新会话", async () => {
  openNewChat({ noDir: true });
  const key = useMesh.getState().newChat!.key;
  let resolve: (value: Reply) => void = () => undefined;
  vi.mocked(connection.invoke)
    .mockImplementationOnce(
      () =>
        new Promise<Reply>((r) => {
          resolve = r;
        }),
    )
    .mockRejectedValueOnce(new Error("离线"));
  const pending = startChat(key, input, draft);
  useMesh.setState({ activeId: previous.id, newChat: null });
  resolve({ type: "session", ...created });
  expect(await pending).toBe(false);
  expect(connection.invoke).toHaveBeenNthCalledWith(
    2,
    expect.objectContaining({ session_id: created.id, text: draft.text }),
  );
  expect(useMesh.getState().activeId).toBe(previous.id);
  expect(useMesh.getState().drafts[previous.id]).toBeUndefined();
  expect(useMesh.getState().drafts[created.id]).toEqual(draft);
});

it("新建暂离切回沿用原幂等键；建会话失败留稿可重发，成功发出后不再复活", async () => {
  openNewChat({ noDir: true });
  const key = useMesh.getState().newChat!.key;
  useMesh.setState({ drafts: { [key]: draft } });
  selectSession(previous.id);
  expect(useMesh.getState().newChat).toBeNull();

  openNewChat();
  expect(useMesh.getState().newChat?.key).toBe(key);

  vi.mocked(connection.invoke).mockRejectedValueOnce(new Error("临时失败"));
  expect(await startChat(key, input, draft)).toBe(false);
  expect(useMesh.getState().newChat?.key).toBe(key);
  expect(useMesh.getState().drafts[key]).toEqual(draft);

  vi.mocked(connection.invoke).mockResolvedValueOnce({ type: "session", ...created });
  expect(await startChat(key, input, draft)).toBe(true);
  expect(connection.invoke).toHaveBeenNthCalledWith(
    2,
    expect.objectContaining({ type: "create_session", idempotency_key: key }),
  );
  openNewChat();
  expect(useMesh.getState().newChat?.key).not.toBe(key);
  expect(useMesh.getState().drafts[key]).toBeUndefined();
});

it("无项目会话不暴露内部沙箱路径，且无 currentLink 时仍允许自由切换需审批与全自动", () => {
  const noProject = makeSession({
    id: "no-proj",
    title: "闲聊",
    provider: "codex",
    model: "gpt-5.4",
    cwd: null,
    permission: "ask",
  });
  useMesh.setState({
    currentLink: null,
    sessions: [noProject],
    activeId: noProject.id,
    newChat: null,
    timelines: { [noProject.id]: { ...EMPTY_TIMELINE, loaded: true } },
  });
  const { container } = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
  expect(container.textContent).not.toContain(".meshagent/sessions");
  expect(container.textContent).not.toContain("/workspace");
  expect(container.textContent).toContain("无项目");
  const permBtn = screen.getByRole("button", { name: "当前权限：需审批，点击切换全自动" });
  expect((permBtn as HTMLButtonElement).disabled).toBe(false);
  fireEvent.click(permBtn);
  expect(connection.invoke).toHaveBeenCalledWith({
    type: "set_session_permission",
    session_id: noProject.id,
    permission: "auto",
  });
});

it("新建会话页支持直接切换 Agent 分段栏与一键点击最近项目直选目录", async () => {
  const projSession = makeSession({
    id: "s-proj",
    title: "DemoApp开发",
    provider: "agy",
    model: "gemini-2.5-pro",
    cwd: "/repo/DemoApp",
  });
  useMesh.setState({ sessions: [projSession] });
  openNewChat({ noDir: true });
  vi.mocked(connection.invoke).mockResolvedValueOnce({
    type: "dirs",
    current: "/repo/DemoApp",
    parent: "/repo",
    entries: [],
  });

  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);

  // 1. 切换 Agent 分段胶囊（Codex）
  const codexTab = screen.getByRole("radio", { name: "Codex" });
  fireEvent.click(codexTab);
  expect(useMesh.getState().newChat?.selected?.provider).toBe("codex");
  expect(codexTab.getAttribute("aria-checked")).toBe("true");

  // 2. 点击最近项目直选目录（经 Hub 校验后生效且不弹窗）
  const demoBtn = screen.getByRole("button", { name: "DemoApp" });
  fireEvent.click(demoBtn);
  await waitFor(() =>
    expect(connection.invoke).toHaveBeenCalledWith({ type: "list_dirs", path: "/repo/DemoApp" }),
  );
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(useMesh.getState().newChat?.dir).toBe("/repo/DemoApp");
  expect(useMesh.getState().newChat?.noDir).toBe(false);
});

it("显式以无目录创建会话时清空 lastByHub.dir，不回写旧目录", async () => {
  usePrefs.getState().setLastForHub("hub", { permission: "auto", dir: "/repo/old" });
  openNewChat({ noDir: true });
  const key = useMesh.getState().newChat!.key;
  vi.mocked(connection.invoke).mockResolvedValueOnce({ type: "session", ...created, cwd: null });
  expect(await startChat(key, { ...input, dir: null }, draft)).toBe(true);
  expect(usePrefs.getState().lastByHub["hub"]).toEqual({ permission: "auto", dir: null });
});
