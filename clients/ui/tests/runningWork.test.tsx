// 值守中的子会话不点进父会话也在首页可见；父会话红点看过即消失；「运行中」数量同口径。
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it } from "vitest";
import type { Session } from "../src/protocol";
import { ingest, useMesh } from "../src/state/store";
import { TopBar } from "../src/views/chat/TopBar";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testEnvelope, testSession } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";

const parent = testSession({ id: "p", title: "父会话", cwd: "/repo" });
const child = testSession({ id: "c", title: "值守子会话", parent_id: "p", cwd: "/repo" });
let seq = 0;
const update = (session: Session) =>
  act(() => {
    seq += 1;
    ingest([testEnvelope(seq, session.id, { type: "session_updated", session })]);
  });

beforeEach(() => {
  seq = 0;
  stubInvoke().mockResolvedValue({ type: "pending", approvals: [], questions: [] });
  resetMeshState({
    hubId: "h",
    hubs: [testHub("h", "H")],
    connection: testConnectedState("h", "H"),
    sessions: [parent, child],
  });
});
afterEach(cleanup);

it("子会话只剩定时器在跑：从没打开过父会话，首页也能看到它，结束后自动收起", () => {
  render(<Sidebar narrow={false} onCollapse={() => undefined} />);
  expect(screen.queryByText("1 个子代理")).toBeNull();
  update({ ...child, active_bg_tasks: 1 });
  expect(useMesh.getState().collabs).toEqual({});
  fireEvent.click(screen.getByText("1 个子代理"));
  expect(screen.getByText("值守子会话")).toBeTruthy();
  expect(screen.getByText("后台任务")).toBeTruthy();
  // 定时器不会被重启打断，不算「运行中」。
  expect(screen.queryByText(/运行中/)).toBeNull();
  update(child);
  expect(screen.queryByText("值守子会话")).toBeNull();
});

it("侧栏底部只数真正在跑的会话和命令，空闲驻留的进程不算", () => {
  render(<Sidebar narrow={false} onCollapse={() => undefined} />);
  update({ ...parent, process_alive: true });
  expect(screen.queryByText(/运行中/)).toBeNull();
  update({ ...parent, status: "running" });
  update({ ...child, active_bg_tasks: 1, running_commands: 1 });
  expect(screen.getByText("2 运行中")).toBeTruthy();
});

it("子会话顶栏里的父会话红点：出错未读才亮，看过就消失", () => {
  const bar = () => {
    cleanup();
    render(<TopBar session={child} narrow={false} collapsed={false} onExpand={() => undefined} />);
    return screen.getByTitle(/^返回主会话/).querySelector('[data-tone="error"]');
  };
  useMesh.setState({ sessions: [{ ...parent, status: "error", unread: true }, child] });
  expect(bar()).not.toBeNull();
  useMesh.setState({ sessions: [{ ...parent, status: "error", unread: false }, child] });
  expect(bar()).toBeNull();
});
