// 看着它答完再离开即已读；没在看、或被系统通知带走的不算。
import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it } from "vitest";
import type { Command, Reply } from "../src/protocol";
import { openNewChat, selectSession } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { usePrefs } from "../src/state/prefs";
import { openLightbox, openSettings } from "../src/state/ui";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testDetail, testEnvelope, testSession } from "./fixtures/domain";

const a = testSession({ id: "a" });
const b = testSession({ id: "b" });
let stop: (() => void) | null = null;
let read: string[];
let emit: ReturnType<typeof createTestBridge>["emit"];
const setHidden = (hidden: boolean) =>
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });

beforeEach(async () => {
  resetMeshState();
  setHidden(false);
  read = [];
  const t = createTestBridge({
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => testConnectedState("h", "H"),
    invoke: async (_h, c: Command): Promise<Reply> => {
      if (c.type === "mark_session_read") read.push(c.session_id);
      if (c.type === "get_session") return testDetail(c.session_id === "a" ? a : b);
      return defaultHubReply(c, { sessions: [a, b], name: "H" });
    },
  });
  emit = t.emit;
  stop = startConnection(t.bridge);
  await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));
  selectSession("a");
  await waitFor(() => expect(useMesh.getState().timelines.a?.loaded).toBe(true));
  // 停在会话里，它答完变成未读；用户没有点击或按键。
  emit({
    kind: "envelope_batch",
    hubId: "h",
    envelopes: [
      testEnvelope(9, "a", {
        type: "session_updated",
        session: { ...a, unread: true, updated_at: a.updated_at + 1 },
      }),
    ],
  });
  await waitFor(() => expect(unread()).toBe(true));
  expect(read).toEqual([]);
});
afterEach(() => {
  stop?.();
  stop = null;
  Reflect.deleteProperty(document, "hidden");
});
const unread = () => useMesh.getState().sessions.find((s) => s.id === "a")?.unread;

it.each([
  ["点别的会话", () => selectSession("b")],
  ["新建会话", () => openNewChat({ noDir: true })],
  ["进设置", () => openSettings()],
])("看完直接%s：原会话变已读并同步到另一端", async (_name, leave) => {
  leave();
  expect(unread()).toBe(false);
  await waitFor(() => expect(read).toEqual(["a"]));
});

it("在设置页时完成的会话，切到别的会话不算看过", async () => {
  useMesh.setState({ mode: "settings" });
  selectSession("b");
  expect(unread()).toBe(true);
  expect(read).toEqual([]);
});

it.each([
  [
    "右侧面板最大化挡住了对话",
    () => {
      usePrefs.getState().set({ panelMaximized: true });
      useMesh.setState({ panels: { a: { open: true, tab: "files" } } });
    },
  ],
  ["图片预览挡住了对话", () => openLightbox("data:image/png;base64,AAAA")],
])("%s时切走：原会话仍是未读", (_name, cover) => {
  cover();
  selectSession("b");
  expect(unread()).toBe(true);
  expect(read).toEqual([]);
});

it("点系统通知跳去别的会话，原会话仍是未读", async () => {
  emit({ kind: "notification_clicked", target: { hubId: "h", sessionId: "b", kind: "done" } });
  await waitFor(() => expect(useMesh.getState().activeId).toBe("b"));
  expect(unread()).toBe(true);
  expect(read).toEqual([]);
});
