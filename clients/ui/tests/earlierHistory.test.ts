// 往上翻出的旧消息在切会话、切后台、断线后仍在；离开期间没有变化就不重拉。
import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it } from "vitest";
import type { Event, EventEnvelope, Reply } from "../src/protocol";
import { ensureLoaded, loadEarlier, selectSession } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  resetMeshState,
  testDetail,
  testEnvelope,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

const PAGE = 8;
const a = testSession({ id: "a" });
const b = testSession({ id: "b" });
/** 第 n 轮占 4 个序号：提问、开始、回答、结束。 */
const round = (sid: string, n: number): EventEnvelope[] => {
  const at = n * 4;
  const events: Event[] = [
    { type: "user_message", text: `问${n}`, images: [] },
    { type: "turn_started", turn_id: `${sid}${n}`, kind: "chat" },
    { type: "text_delta", text: `答${n}` },
    testTurnFinished(`${sid}${n}`),
  ];
  return events.map((event, i) => testEnvelope(at + i, sid, event));
};
const rounds = (sid: string, from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, i) => round(sid, from + i)).flat();

let stop: (() => void) | null = null;
let history: Record<string, EventEnvelope[]>;
let requests: string[];
let lastSent: number;
let emit: ReturnType<typeof createTestBridge>["emit"];

const setHidden = (hidden: boolean) => {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  document.dispatchEvent(new Event("visibilitychange"));
};
const conn = (connGen: number) => testConnectedState("h", "H", { latestSeq: lastSent, connGen });

beforeEach(async () => {
  resetMeshState();
  setHidden(false);
  history = { a: rounds("a", 1, 6), b: rounds("b", 1, 1) };
  requests = [];
  lastSent = 0;
  const t = createTestBridge({
    capabilities: { nativeBackgroundNotify: true },
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => conn(1),
    invoke: async (_h, c): Promise<Reply> => {
      if (c.type === "set_focus") return { type: "focused", seq: lastSent };
      if (c.type === "get_session") {
        requests.push(`最新 ${c.session_id}`);
        const all = history[c.session_id]!;
        const events = all.slice(-PAGE);
        const session = c.session_id === "a" ? a : b;
        return testDetail(session, events, { has_more: all.length > PAGE });
      }
      if (c.type === "get_session_history") {
        requests.push(`更早 ${c.session_id}`);
        const all = history[c.session_id]!.filter((e) => e.seq < c.before_seq);
        const events = all.slice(-PAGE);
        return { type: "session_history_page", events, has_more: all.length > PAGE };
      }
      return defaultHubReply(c, { sessions: [a, b], name: "H" });
    },
  });
  emit = t.emit;
  stop = startConnection(t.bridge);
  await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));
  await open("a");
  await loadEarlier("a");
  await loadEarlier("a");
  expect(shown("a")).toEqual(said(1, 6));
  requests = [];
});
afterEach(() => {
  stop?.();
  stop = null;
  Reflect.deleteProperty(document, "hidden");
});

const loaded = (sid: string) =>
  waitFor(async () => {
    await ensureLoaded(sid);
    expect(useMesh.getState().timelines[sid]?.loaded).toBe(true);
  });
const open = async (sid: string) => {
  selectSession(sid);
  await loaded(sid);
};
const said = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, i) => [`问${from + i}`, `答${from + i}`]).flat();
const shown = (sid: string) =>
  useMesh
    .getState()
    .timelines[sid]!.entries.flatMap((e) =>
      e.kind === "user"
        ? [e.text]
        : e.kind === "turn"
          ? e.parts.flatMap((p) => (p.kind === "text" ? [p.text] : []))
          : [],
    );
/** Hub 只把正文推给正在看的会话。 */
const live = (events: EventEnvelope[], watched: boolean) => {
  history.a!.push(...events);
  lastSent = events.at(-1)!.seq;
  const pushed = watched ? events : events.filter((e) => e.event.type !== "text_delta");
  emit({ kind: "envelope_batch", hubId: "h", envelopes: pushed });
};

it("切走再切回、切后台再回来：没有新内容时原样保留，一次请求都不发", async () => {
  await open("b");
  expect(requests).toEqual(["最新 b"]);
  await open("a");
  setHidden(true);
  await new Promise((r) => setTimeout(r));
  setHidden(false);
  await loaded("a");
  expect(requests).toEqual(["最新 b"]);
  expect(shown("a")).toEqual(said(1, 6));
});

it("离开期间多了一轮：重拉最新一段，翻出的旧消息接在前面且不重复", async () => {
  await open("b");
  live(round("a", 7), false);
  requests = [];
  await open("a");
  expect(requests).toEqual(["最新 a"]);
  expect(shown("a")).toEqual(said(1, 7));
  // 接好后继续实时更新和往上翻都正常。
  live(round("a", 8), true);
  await waitFor(() => expect(shown("a")).toEqual(said(1, 8)));
  expect(useMesh.getState().timelines.a).toMatchObject({ hasMore: false, open: null });
});

it("离开期间新增跨多页：往前补到衔接为止", async () => {
  await open("b");
  for (let n = 7; n <= 11; n += 1) live(round("a", n), false);
  requests = [];
  await open("a");
  expect(requests).toEqual(["最新 a", "更早 a", "更早 a"]);
  expect(shown("a")).toEqual(said(1, 11));
});

it("离开时正在回答、离开期间答完：那一轮的正文完整且只有一份", async () => {
  const [ask, start, answer, done] = round("a", 7) as [
    EventEnvelope,
    EventEnvelope,
    EventEnvelope,
    EventEnvelope,
  ];
  live([ask, start], true);
  await waitFor(() => expect(useMesh.getState().timelines.a?.open).not.toBeNull());
  await open("b");
  live([answer, done], false);
  await open("a");
  expect(shown("a")).toEqual(said(1, 7));
  expect(useMesh.getState().timelines.a?.open).toBeNull();
});

it("新增太多接不上时只显示最新的，不留中间的空洞，仍可继续往上翻", async () => {
  await open("b");
  for (let n = 7; n <= 40; n += 1) live(round("a", n), false);
  await open("a");
  const first = Number(shown("a")[0]!.slice(1));
  expect(shown("a")).toEqual(said(first, 40));
  expect(first).toBeGreaterThan(7);
  await loadEarlier("a");
  expect(shown("a")).toEqual(said(first - 2, 40));
});

it("换订阅的空档里才推到的半截事件不会折叠成空回答", async () => {
  await open("b");
  const events = round("a", 7);
  history.a!.push(...events);
  lastSent = events.at(-1)!.seq;
  selectSession("a");
  // 旧过滤下发出的事件晚于订阅确认才到界面。
  await new Promise((r) => setTimeout(r));
  emit({
    kind: "envelope_batch",
    hubId: "h",
    envelopes: events.filter((e) => e.event.type !== "text_delta"),
  });
  await waitFor(async () => {
    await ensureLoaded("a");
    expect(shown("a")).toEqual(said(1, 7));
  });
});

it("断线重连由续传补齐，正在看的会话不重拉；离开后又断过线的会话回来时补齐", async () => {
  const [ask, start, answer, done] = round("a", 7) as [
    EventEnvelope,
    EventEnvelope,
    EventEnvelope,
    EventEnvelope,
  ];
  live([ask, start], true);
  await waitFor(() => expect(useMesh.getState().timelines.a?.open).not.toBeNull());
  requests = [];
  const reconnect = (gen: number) => {
    emit({ kind: "state_changed", hubId: "h", connection: { state: "reconnecting", attempt: 1 } });
    emit({ kind: "state_changed", hubId: "h", connection: conn(gen) });
  };
  reconnect(2);
  live([answer], true);
  await waitFor(() => expect(shown("a")).toEqual(said(1, 7)));
  expect(requests).toEqual([]);

  await open("b");
  reconnect(3);
  live([done], false);
  await open("a");
  expect(shown("a")).toEqual(said(1, 7));
  expect(useMesh.getState().timelines.a?.open).toBeNull();
});

it("离线快照里被截短的旧内容不拼进重拉结果", async () => {
  const cached = foldEvents(rounds("a", 3, 5), EMPTY_TIMELINE);
  useMesh.setState({ timelines: { a: { ...cached, fromCache: true } } });
  await open("a");
  expect(shown("a")).toEqual(said(5, 6));
  expect(useMesh.getState().timelines.a?.hasMore).toBe(true);
});
