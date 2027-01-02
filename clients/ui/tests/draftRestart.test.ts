// 进程被系统回收后重新打开：草稿文字、图片与新建会话的选项都还在。
import { cleanup, render, waitFor } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ImageAttachment, Reply } from "../src/protocol";
import { openNewChat, send, startChat } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { flushPersistedDrafts, resetPersistedDraftsForTest } from "../src/state/draftPersistence";
import { useMesh } from "../src/state/store";
import { draftOf, setDraft, updateNewChat } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

const disk = vi.hoisted(() => ({
  rows: new Map<string, { sessionId: string; images: ImageAttachment[] }>(),
  gate: Promise.resolve(),
}));
vi.mock("../src/state/draftImages", () => ({
  saveDraftImages: (hubId: string, sessionId: string, images: ImageAttachment[]) => {
    if (images.length > 0) disk.rows.set(`${hubId}/${sessionId}`, { sessionId, images });
    else disk.rows.delete(`${hubId}/${sessionId}`);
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

async function launch() {
  const t = createTestBridge({
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => testConnectedState("h", "H"),
    invoke: async (_h, c): Promise<Reply> => {
      if (c.type === "send_message") return onSend();
      if (c.type === "create_session") return { type: "session", ...s1, id: "created" };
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

it("图片还没读完就把草稿发了出去：图片不再冒出来", async () => {
  setDraft("s1", { text: "看图", images: [IMG] });
  const gate = deferred<void>();
  disk.gate = gate.promise;
  await restart();
  const draft = draftOf("s1");
  expect(draft).toEqual({ text: "看图", images: [] });
  await send("s1", draft.text, draft.images, false, draft);
  gate.resolve();
  await new Promise((r) => setTimeout(r));
  expect(draftOf("s1")).toEqual({ text: "", images: [] });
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

it("宽屏自动进入新建会话时，先等草稿图片读回，不覆盖保存的目录", async () => {
  openNewChat({ dir: "/picked" });
  setDraft(useMesh.getState().newChat!.key, { text: "", images: [IMG] });
  const gate = deferred<void>();
  disk.gate = gate.promise;
  await restart();
  useMesh.setState({ activeId: null });
  render(createElement(ChatView, { narrow: false, collapsed: false, onExpand: () => {} }));
  await new Promise((r) => setTimeout(r));
  expect(useMesh.getState().newChat).toBeNull();

  gate.resolve();
  await waitFor(() => expect(useMesh.getState().newChat?.dir).toBe("/picked"));
  expect(draftOf(useMesh.getState().newChat!.key).images).toEqual([IMG]);
});
