// 回答与审批：两端一致、闪断不误报、超时有提示。断言用户看得见的卡片与提示。
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it } from "vitest";
import type { Command, Event, QuestionRequest, Reply } from "../src/protocol";
import { selectSession } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { DecisionDock } from "../src/views/chat/DecisionDock";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testDetail, testEnvelope, testSession } from "./fixtures/domain";

type Respond = Extract<Command, { type: "respond_question" | "respond_approval" }>;
const a = testSession({ id: "a", status: "running" });
const b = testSession({ id: "b" });
const question: QuestionRequest = {
  id: "q1",
  session_id: "a",
  items: [
    {
      id: "i",
      prompt: "选哪个方案",
      options: [
        { id: "o1", label: "方案A" },
        { id: "o2", label: "方案B" },
      ],
      multi_select: false,
      required: true,
      allow_text: false,
    },
  ],
  deferred: true,
  awaiting_parent: false,
  created_at: 1,
};
let stop: (() => void) | null = null;
let onRespond: (c: Respond) => Promise<Reply>;
let pending: QuestionRequest[];
let emit: ReturnType<typeof createTestBridge>["emit"];
let seq = 10;
const push = (...events: Event[]) =>
  emit({
    kind: "envelope_batch",
    hubId: "h",
    envelopes: events.map((event) => testEnvelope((seq += 1), "a", event)),
  });
const conn = (connGen: number) => testConnectedState("h", "H", { latestSeq: seq, connGen });

const toasts = () => useMesh.getState().toasts.map((t) => t.text);

function Dock() {
  const active = useMesh((s) => s.sessions.find((x) => x.id === s.activeId));
  return active ? <DecisionDock session={active} /> : null;
}

beforeEach(async () => {
  resetMeshState();
  seq = 10;
  pending = [question];
  const t = createTestBridge({
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => conn(1),
    invoke: async (_h, c): Promise<Reply> => {
      if (c.type === "respond_question" || c.type === "respond_approval") return onRespond(c);
      if (c.type === "get_session")
        return testDetail(c.session_id === "a" ? a : b, [], {
          pending_questions: c.session_id === "a" ? pending : [],
        });
      if (c.type === "list_pending") return { type: "pending", approvals: [], questions: pending };
      return defaultHubReply(c, { sessions: [a, b], name: "H" });
    },
  });
  emit = t.emit;
  stop = startConnection(t.bridge);
  await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));
  act(() => selectSession("a"));
  render(<Dock />);
  await screen.findByText("选哪个方案");
});
afterEach(() => {
  cleanup();
  stop?.();
  stop = null;
});

it("回答进了排队：切走再回来、另一端都不再要求重答；排队被撤回才重新出现", async () => {
  onRespond = async () => {
    pending = [];
    push({ type: "answer_pending", question_id: "q1", pending: true });
    return { type: "ok" };
  };
  fireEvent.click(screen.getByText("方案A"));
  await waitFor(() => expect(screen.queryByText("选哪个方案")).toBeNull());
  act(() => selectSession("b"));
  await waitFor(() => expect(useMesh.getState().timelines.b?.loaded).toBe(true));
  act(() => selectSession("a"));
  await waitFor(() => expect(useMesh.getState().timelines.a?.loaded).toBe(true));
  expect(screen.queryByText("选哪个方案")).toBeNull();

  pending = [question];
  act(() => push({ type: "answer_pending", question_id: "q1", pending: false }));
  expect(await screen.findByText("选哪个方案")).toBeTruthy();
});

it("点提交的瞬间闪断、Hub 其实已受理：恢复后补发沿用同一个键，不弹「内容不存在」", async () => {
  const keys: unknown[] = [];
  const done = new Map<unknown, Reply>();
  onRespond = async (c) => {
    keys.push(c.idempotency_key);
    const known = done.get(c.idempotency_key);
    if (known) return known;
    done.set(c.idempotency_key, { type: "ok" });
    pending = [];
    queueMicrotask(() => {
      emit({
        kind: "state_changed",
        hubId: "h",
        connection: { state: "reconnecting", attempt: 1 },
      });
      queueMicrotask(() => {
        emit({ kind: "state_changed", hubId: "h", connection: conn(2) });
        push({
          type: "question_resolved",
          question_id: "q1",
          answer: "方案A",
          resolved_by: "human",
        });
      });
    });
    return Promise.reject({ code: "disconnected", detail: "" });
  };
  fireEvent.click(screen.getByText("方案A"));
  await waitFor(() => expect(keys).toHaveLength(2));
  expect(keys[0]).toBeTruthy();
  expect(keys[1]).toBe(keys[0]);
  await waitFor(() => expect(screen.queryByText("选哪个方案")).toBeNull());
  expect(toasts()).toEqual([]);
});

it("在线却一直没回包：给出提示，卡片恢复可点，再点是一次新的提交", async () => {
  const keys: unknown[] = [];
  onRespond = async (c) => {
    keys.push(c.idempotency_key);
    return Promise.reject({ code: "timeout", detail: "" });
  };
  for (const n of [1, 2]) {
    const choice = screen.getByText("方案A").closest("button")!;
    await waitFor(() => expect(choice.disabled).toBe(false));
    fireEvent.click(choice);
    await waitFor(() => expect(keys).toHaveLength(n));
    await waitFor(() => expect(toasts()).toEqual(["请求超时"]));
  }
  expect(keys[1]).not.toBe(keys[0]);
});
