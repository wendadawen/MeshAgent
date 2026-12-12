import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Event, EventEnvelope, NativeAgentProgress } from "../src/protocol";
import { ingest, useMesh } from "../src/state/store";
import { foldEvents, prependOlderEvents } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";

const session = makeSession({
  id: "main",
  title: "检查客户端",
  provider: "codex",
  model: "默认模型",
  status: "running",
});
const running: NativeAgentProgress = {
  id: "internal-thread-id",
  status: "running",
  model: "模型甲",
  task: "检查移动端布局",
};
const completed: NativeAgentProgress = { ...running, status: "completed" };
const failed: NativeAgentProgress = { id: "second", status: "failed", task: null, model: null };
const start: Event = { type: "turn_started", turn_id: "first", kind: "chat" };
const finish: Event = {
  type: "turn_finished",
  turn_id: "first",
  provider: null,
  model: null,
  ok: true,
  interrupted: false,
  error: null,
  duration_ms: 300,
  wait_ms: 0,
  usage: null,
};
function env(seq: number, event: Event): EventEnvelope {
  return { seq, ts: 1000 + seq, event, session_id: session.id };
}
function snapshot(seq: number, ...agents: NativeAgentProgress[]) {
  return env(seq, { type: "native_agents_updated", agents });
}

beforeEach(() => {
  vi.stubGlobal("matchMedia", () => ({
    matches: true,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  }));
  useMesh.setState({
    activeId: session.id,
    narrowView: "chat",
    sessions: [session, { ...session, id: "child", parent_id: session.id, title: "Hub 派发任务" }],
    timelines: { main: { ...foldEvents([env(1, start)]), loaded: true } },
    runStartedAt: { main: 1001 },
    pendingVersion: 0,
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it("同一原生 ID 取最后状态，重连补帧和重复快照不追加；快照不打断正文", () => {
  const initial = foldEvents([
    env(1, start),
    env(2, { type: "text_delta", text: "答" }),
    snapshot(3, running, failed),
    snapshot(4, running, completed),
  ]);
  expect(foldEvents([snapshot(3, failed), snapshot(4, running)], initial)).toBe(initial);
  const replay = foldEvents(
    [snapshot(5, completed), env(6, { type: "text_delta", text: "复" })],
    initial,
  );
  expect(replay.entries).toMatchObject([
    { state: "live", nativeAgents: [completed], parts: [{ kind: "text", text: "答复" }] },
  ]);
  const done = foldEvents([env(7, finish), snapshot(8, running)], replay);
  expect(done.open).toBeNull();
  expect(done.entries).toMatchObject([{ state: "done", nativeAgents: [completed] }]);
});

it("跨页只取最新完整快照，空快照覆盖旧数据；翻到上一轮不会串到下一轮", () => {
  const older = [env(1, start), snapshot(2, running, failed)];
  const tail = [env(4, { type: "text_delta", text: "结论" }), env(5, finish)];
  for (const agents of [[completed], []]) {
    const newer = prependOlderEvents([snapshot(3, ...agents)], true, foldEvents(tail));
    const stitched = prependOlderEvents(older, false, newer);
    expect(stitched.entries).toMatchObject([{ state: "done", nativeAgents: agents }]);
    expect(stitched.turnCount).toBe(1);
  }
  const next = foldEvents([env(3, finish), env(4, { ...start, turn_id: "next" })]);
  // 前一页也可能只有快照、没有 turn_id，再往前才拿到开始事件。
  const middle = prependOlderEvents(older.slice(1), true, next);
  const both = prependOlderEvents(older.slice(0, 1), false, middle);
  expect(both.entries).toMatchObject([
    { state: "done", nativeAgents: [running, failed] },
    { state: "live", turnId: "next" },
  ]);
  expect(both.entries[1]).not.toHaveProperty("nativeAgents");
});

it.each(["idle", "running"] as const)(
  "即使全部子任务终止也不结束当前回合、不改未读、不通知或提示新消息；直属协作：%s",
  (childStatus) => {
    useMesh.setState((s) => ({
      activeId: null,
      sessions: s.sessions.map((item) =>
        item.id === "child" ? { ...item, status: childStatus } : item,
      ),
    }));
    expect(ingest([snapshot(2, completed, failed)])).toEqual([]);
    const state = useMesh.getState();
    expect(state.sessions[0]).toBe(session);
    expect(state.runStartedAt).toEqual({ main: 1001 });
    expect(state.pendingVersion).toBe(0);
    expect(state.timelines.main).toMatchObject({
      open: 0,
      turnCount: 0,
      lastSeq: 2,
      lastChatSeq: 1,
      entries: [{ state: "live", parts: [], nativeAgents: [completed, failed] }],
    });
    const alerts = ingest([env(3, finish)]);
    if (childStatus === "idle") {
      expect(alerts).toMatchObject([{ kind: "done" }]);
    } else {
      expect(alerts).toEqual([]);
    }
    expect(useMesh.getState().runStartedAt).toEqual({});
    expect(useMesh.getState().timelines.main).toMatchObject({ open: null, turnCount: 1 });
  },
);

it.each([true, false])("主对话独立展示已确认数量、任务、模型与状态，窄屏：%s", (narrow) => {
  const { container } = render(<ChatView narrow={narrow} collapsed={false} onExpand={() => {}} />);
  expect(screen.queryByText(/原生子代理/)).toBeNull();
  const agentWithReport = { ...running, report: "子线程回复原文" };
  act(() => {
    ingest([
      snapshot(
        2,
        running,
        agentWithReport,
        failed,
        { ...running, id: "three", status: "completed", task: "检查桌面端" },
        { ...running, id: "four", status: "interrupted" },
        { ...running, id: "five", status: "closed" },
        { ...running, id: "six", status: "unknown" },
        { ...running, id: "seven", status: "starting" },
      ),
    ]);
  });
  const toggle = screen.getByRole("button", { name: /原生子代理 7/ });
  for (const label of ["运行中 1", "已完成 1", "异常 2", "启动中 1", "已关闭 1", "状态未知 1"]) {
    expect(within(toggle).getByText(label)).toBeTruthy();
  }
  expect(screen.queryByText("检查桌面端")).toBeNull();
  fireEvent.click(toggle);
  const rows = screen.getAllByRole("listitem");
  expect(rows).toHaveLength(7);
  expect(rows[0]?.textContent).toContain("检查移动端布局运行中模型甲");
  expect(rows[1]?.textContent).toContain("任务未上报失败模型未上报");
  expect(screen.getByText("已中断")).toBeTruthy();
  expect(container.innerHTML).not.toMatch(/internal-thread-id|子线程回复原文|Hub 派发任务/);
  act(() => {
    ingest([snapshot(3, completed), snapshot(4, completed)]);
  });
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  expect(screen.getAllByRole("listitem")).toHaveLength(1);
  expect(screen.getByText("已完成")).toBeTruthy();
  fireEvent.click(toggle);
  expect(screen.queryByRole("listitem")).toBeNull();
  act(() => {
    ingest([snapshot(5)]);
  });
  expect(screen.queryByText(/原生子代理/)).toBeNull();
});

it("上翻时快照不点亮新消息；结束后只展示最后上报，不干扰过程折叠与答复定位", () => {
  const { container } = render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
  const box = container.querySelector<HTMLElement>('[class*="_scroll_"]');
  if (!box) throw new Error("缺少滚动区域");
  Object.defineProperty(box, "scrollHeight", { value: 1500 });
  fireEvent.scroll(box);
  act(() => {
    ingest([snapshot(2, running)]);
  });
  expect(screen.queryByText("新消息")).toBeNull();
  act(() => {
    ingest([env(3, { type: "thinking_delta", text: "核实" })]);
  });
  expect(screen.getByText("新消息")).toBeTruthy();
  act(() => {
    ingest([
      env(4, { type: "text_delta", text: "最终结论" }),
      snapshot(5, running),
      env(6, finish),
    ]);
  });
  const toggle = screen.getByRole("button", { name: /原生子代理 1.*最后上报/ });
  expect(within(toggle).getByText("当时运行中 1")).toBeTruthy();
  expect(screen.getByText("最终结论").closest("[data-reply-start]")).toBeTruthy();
  const steps = screen.getByRole("button", { name: /查看执行过程/ });
  fireEvent.click(toggle);
  expect(screen.getByText("当时运行中")).toBeTruthy();
  expect(screen.queryByText("运行中")).toBeNull();
  expect(steps.getAttribute("aria-expanded")).toBe("false");
});
