import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";
import { stubMatchMedia } from "./fixtures/stubs";
import { useMesh } from "../src/state/store";
import * as connection from "../src/state/connection";
import { selectSession } from "../src/state/actions";
import { ChatView } from "../src/views/chat/ChatView";
import { EMPTY_TIMELINE } from "../src/state/timeline";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("重连超宽限期打开后返回", async () => {
  stubMatchMedia(true);
  const s = testSession({ id: "s1", unread: true });
  resetMeshState({
    hubId: "h",
    activeId: null,
    narrowView: "list",
    sessions: [s],
    timelines: { s1: { ...EMPTY_TIMELINE, loaded: true } },
    connection: { state: "reconnecting", attempt: 2 },
    reconnectGrace: null,
  });
  const invoke = vi.spyOn(connection, "invoke").mockResolvedValue({ type: "ok" });
  selectSession("s1");
  expect(useMesh.getState().narrowView).toBe("chat");
  render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  fireEvent.click(screen.getByTitle("返回"));
  expect(useMesh.getState().narrowView).toBe("list");
  await act(async () => useMesh.setState({ connection: testConnectedState("h", "名称") }));
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
  expect(invoke.mock.calls.filter(([cmd]) => cmd.type === "mark_session_read")).toHaveLength(1);
});

it("旧请求超时与读状态", async () => {
  const readSession = { ...testSession({ id: "s1" }), unread: true };
  resetMeshState({
    hubId: "h",
    activeId: null,
    narrowView: "list",
    sessions: [readSession],
    timelines: { s1: { ...EMPTY_TIMELINE, loaded: true } },
    connection: testConnectedState("h", "名称", { connGen: 1 }),
  });
  const rpc = vi
    .spyOn(connection, "invoke")
    .mockRejectedValueOnce({ code: "timeout", detail: "超时" })
    .mockResolvedValue({ type: "ok" });
  selectSession("s1");
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
  useMesh.setState({ connection: testConnectedState("h", "名称", { connGen: 2 }) });
  await act(async () => {});
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
  expect(rpc.mock.calls.filter(([cmd]) => cmd.type === "mark_session_read")).toHaveLength(2);
});
