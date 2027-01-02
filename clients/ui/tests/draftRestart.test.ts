// 进程被系统回收后重新打开：草稿文字、图片与新建会话的选项都还在。
import { act, cleanup, render, waitFor } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ImageAttachment, Reply } from "../src/protocol";
import { openNewChat, selectSession, send, startChat } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { flushPersistedDrafts, resetPersistedDraftsForTest } from "../src/state/draftPersistence";
import { useMesh } from "../src/state/store";
import { draftOf, setDraft, updateNewChat } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

type Row = { hubId: string; sessionId: string; images: ImageAttachment[] };
const disk = vi.hoisted(() => ({
  rows: new Map<string, Row>(),
  writes: [] as string[],
  gate: Promise.resolve(),
}));
vi.mock("../src/state/draftImages", () => ({
  saveDraftImages: (hubId: string, sessionId: string, images: ImageAttachment[]) => {
    const key = `${hubId}/${sessionId}`;
    if (images.length > 0) {
      disk.writes.push(key);
      disk.rows.set(key, { hubId, sessionId, images });
    } else disk.rows.delete(key);
  },
  loadDraftImages: async () => {
    const rows = [...disk.rows.values()];
    await disk.gate;
    return rows;
  },
  clearDraftImages: () => disk.rows.clear(),
}));

const IMG = { name: "a.png", mime_type: "image/png", data_base64: "AAAA" };
const s1 = testSession({ id: "s1", cwd: "/default" });
let stop: (() => void) | null = null;
let onSend: () => Promise<Reply>;
let onCreate: () => Promise<Reply>;

async function launch() {
  const t = createTestBridge({
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => testConnectedState("h", "H"),
    invoke: async (_h, c): Promise<Reply> => {
      if (c.type === "send_message") return onSend();
      if (c.type === "create_session") return onCreate();
      return defaultHubReply(c, { sessions: [s1], name: "H" });
    },
  });
  stop = startConnection(t.bridge);
  await waitFor(() => expect(useMesh.getState().sessions.length).toBeGreaterThan(0));
}
async function restart() {
  window.dispatchEvent(new Event("pagehide"));
  const text = window.localStorage.getItem("meshagent:drafts:v1");
  stop?.();
  resetMeshState();
  resetPersistedDraftsForTest();
  if (text) window.localStorage.setItem("meshagent:drafts:v1", text);
  await launch();
}

beforeEach(async () => {
  window.localStorage.clear();
  resetPersistedDraftsForTest();
  disk.rows.clear();
  disk.gate = Promise.resolve();
  onSend = async () => ({ type: "message_accepted", queued: false });
  onCreate = async () => ({ type: "session", ...s1, id: "created" });
  resetMeshState();
  await launch();
});
afterEach(() => {
  cleanup();
  stop?.();
  stop = null;
});

it("新建会话与已有会话的草稿、图片和所选项重启后都还在，发出后不再复活", async () => {
  const selected = {
    provider: "codex" as const,
    model: "gpt-5",
    effort: "high",
    fast: true,
    thinking: false,
    context_tier: null,
  };
  openNewChat({ dir: "/picked" });
  const { key, id } = useMesh.getState().newChat!;
  updateNewChat(id, { selected, permission: "ask" });
  setDraft(key, { text: "写了一半", images: [IMG] });
  setDraft("s1", { text: "", images: [IMG] });

  await restart();
  expect(draftOf("s1").images).toEqual([IMG]);
  openNewChat();
  expect(draftOf(key)).toEqual({ text: "写了一半", images: [IMG] });
  const restored = useMesh.getState().newChat!;
  expect(restored).toMatchObject({ dir: "/picked", noDir: false, selected, permission: "ask" });

  const input = { ...selected, dir: "/picked", permission: "ask" as const };
  expect(await startChat(restored.id, input, draftOf(key))).toBe(true);
  await restart();
  openNewChat();
  expect(draftOf(key)).toEqual({ text: "", images: [] });
  expect(useMesh.getState().newChat?.dir).toBe("/picked");
  expect(useMesh.getState().newChat?.selected).toBeUndefined();
});

it("只贴了图的新建草稿：图片读完之前不连 Hub，连上后图片和所选项都还在，也不重写图片", async () => {
  openNewChat({ dir: "/picked" });
  const { key, id } = useMesh.getState().newChat!;
  updateNewChat(id, { permission: "ask" });
  setDraft(key, { text: "", images: [IMG] });

  const gate = deferred<void>();
  disk.gate = gate.promise;
  disk.writes.length = 0;
  const booting = restart();
  await new Promise((r) => setTimeout(r));
  expect(useMesh.getState().hubId).toBeNull();
  gate.resolve();
  await booting;

  openNewChat();
  expect(draftOf(key).images).toEqual([IMG]);
  expect(useMesh.getState().newChat).toMatchObject({ dir: "/picked", permission: "ask" });
  // 读出来的图片原样放回；重写会刷新时间戳，挤掉别的 Hub 更新的草稿图片。
  expect(disk.writes).toEqual([]);
});

it("超时未确认的草稿重启后仍认得原来的发送键，原样重发由 Hub 去重", async () => {
  onSend = async () => Promise.reject({ code: "timeout", detail: "" });
  setDraft("s1", { text: "你好", images: [] });
  const first = draftOf("s1");
  await send("s1", first.text, first.images, false, first);
  const key = draftOf("s1").unsent?.key;
  expect(key).toBeTruthy();
  flushPersistedDrafts();
  await restart();
  expect(draftOf("s1")).toMatchObject({ text: "你好", unsent: { key } });
});

it("读图片慢时重启：宽屏自动进入的新建会话仍带着原来的目录和图片", async () => {
  openNewChat({ dir: "/picked" });
  setDraft(useMesh.getState().newChat!.key, { text: "", images: [IMG] });
  const gate = deferred<void>();
  disk.gate = gate.promise;
  const ready = restart();
  render(createElement(ChatView, { narrow: false, collapsed: false, onExpand: () => {} }));
  gate.resolve();
  await ready;
  act(() => useMesh.setState({ activeId: null }));
  await waitFor(() => expect(useMesh.getState().newChat?.dir).toBe("/picked"));
  expect(draftOf(useMesh.getState().newChat!.key).images).toEqual([IMG]);
});

it("只发图片超时后重启：图片和发送键都还在，原样重发由 Hub 去重", async () => {
  onSend = async () => Promise.reject({ code: "timeout", detail: "" });
  setDraft("s1", { text: "", images: [IMG] });
  const first = draftOf("s1");
  await send("s1", first.text, first.images, false, first);
  const key = draftOf("s1").unsent?.key;
  expect(key).toBeTruthy();
  await restart();
  expect(draftOf("s1")).toEqual({
    text: "",
    images: [IMG],
    unsent: { key, chars: 0, images: 1 },
  });
});

it("首条消息还在建会话时另开一页新建又切走：第二份草稿不被第一个会话吞掉", async () => {
  const created = deferred<Reply>();
  onCreate = () => created.promise;
  openNewChat({ noDir: true });
  const { key, id } = useMesh.getState().newChat!;
  setDraft(key, { text: "第一条", images: [] });
  const first = startChat(
    id,
    {
      provider: "codex",
      model: "mock",
      effort: null,
      fast: false,
      thinking: false,
      dir: null,
      permission: "ask",
    },
    draftOf(key),
  );
  selectSession("s1");
  openNewChat({ noDir: true });
  setDraft(key, { text: "第二份", images: [] });
  selectSession("s1");
  created.resolve({ type: "session", ...s1, id: "created" });
  expect(await first).toBe(true);
  expect(draftOf(key).text).toBe("第二份");
  expect(draftOf("created").text).toBe("");
});

it("首条消息还在建会话时切走又回到新建页续写：续写的内容跟着新会话", async () => {
  const created = deferred<Reply>();
  onCreate = () => created.promise;
  openNewChat({ noDir: true });
  const { key, id } = useMesh.getState().newChat!;
  setDraft(key, { text: "第一条", images: [] });
  const first = startChat(
    id,
    {
      provider: "codex",
      model: "mock",
      effort: null,
      fast: false,
      thinking: false,
      dir: null,
      permission: "ask",
    },
    draftOf(key),
  );
  setDraft(key, { text: "续写", images: [] });
  selectSession("s1");
  created.resolve({ type: "session", ...s1, id: "created" });
  expect(await first).toBe(true);
  expect(draftOf("created").text).toBe("续写");
  expect(draftOf(key).text).toBe("");
});
