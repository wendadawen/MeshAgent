// 跨主机切换、通知跳转、新建暂离、移除配对、排队撤回与并发收尾下的本机内存草稿保护测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubEntry, NotifyTarget } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, ImageAttachment, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession, send, startChat } from "../src/state/actions";
import * as connection from "../src/state/connection";
import { connectHub, pairHub, removeHub, startConnection } from "../src/state/connection";
import { flushPersistedDrafts, loadPersistedHubDraft } from "../src/state/draftPersistence";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { draftOf, setDraft } from "../src/state/ui";
import { Composer } from "../src/views/composer/Composer";
import { isLikelyPostSendGhost } from "../src/views/composer/useComposerDraft";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testDetail } from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const BASE_TS = 1_700_000_000_000;
const SESSION_BASE = { provider: "agy", model: "gemini-2.5-pro" } as const;
const testSession = (id: string, title: string, at: number, extra?: Partial<Session>) =>
  makeSession({ id, title, ...SESSION_BASE, created_at: at - 1_000, updated_at: at, ...extra });

const makeHub = (hubId: string, name: string): HubEntry =>
  testHub(hubId, name, { lanUrls: ["ws://127.0.0.1:9000"] });

const IMG_A: ImageAttachment = { name: "a.png", mime_type: "image/png", data_base64: "QUFB" };
const IMG_NEW_A: ImageAttachment = { name: "n.png", mime_type: "image/png", data_base64: "TkVX" };
const IMG_B: ImageAttachment = { name: "b.jpg", mime_type: "image/jpeg", data_base64: "QkJC" };

interface HubFixture {
  entry: HubEntry;
  sessions: Session[];
  pendingList?: ReturnType<typeof deferred<Reply>>;
  onInvoke?: (command: Command) => Promise<Reply> | Reply | undefined;
}

function createHarness(fixtures: HubFixture[]) {
  const map = new Map(fixtures.map((f) => [f.entry.hubId, f]));
  const h = createMultiHubHarness({
    hubs: fixtures.map((f) => f.entry),
    providers: PROVIDERS,
    connectState: (hubId, entry) => testConnectedState(hubId, entry.name, { latencyMs: 2 }),
    settingsByHub: Object.fromEntries(fixtures.map((f) => [f.entry.hubId, { idle_minutes: 0 }])),
    pairHub: (code) => map.get(code)?.entry ?? makeHub(code, code),
    onInvoke: (hubId, command) => {
      const fix = map.get(hubId);
      const custom = fix?.onInvoke?.(command);
      if (custom !== undefined) return custom;
      if (command.type === "list_sessions") {
        return fix?.pendingList
          ? fix.pendingList.promise
          : { type: "sessions", sessions: fix?.sessions ?? [] };
      }
      if (command.type === "get_session") {
        return testDetail(
          fix?.sessions.find((s) => s.id === command.session_id) ??
            testSession(command.session_id, "默认会话", BASE_TS),
        );
      }
      return undefined;
    },
  });
  const tap = (target: NotifyTarget) => act(() => h.emit({ kind: "notification_clicked", target }));
  return { bridge: h.bridge, map, invoked: h.invoked, tap };
}

describe("draftReturn 草稿往返保护", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    window.localStorage.clear();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    resetMeshState();
    resetNotificationTarget();
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    resetNotificationTarget();
    cleanup();
  });

  const boot = (fixtures: HubFixture[]) => {
    stopConn?.();
    const h = createHarness(fixtures);
    stopConn = startConnection(h.bridge);
    return h;
  };
  const mutations = (invoked: Array<{ command: Command }>) =>
    invoked.filter(
      ({ command }) => command.type === "send_message" || command.type === "create_session",
    );

  it("同 Hub 切会话、即时与待决通知跳离新建后，回原会话和新建都能恢复文字图片且不自动发送", async () => {
    const s1 = testSession("s1", "会话1", BASE_TS + 2_000, { cwd: "/repo-a" });
    const s2 = testSession("s2", "会话2", BASE_TS + 1_000, { cwd: "/repo-a" });
    const h = boot([{ entry: makeHub("hub-a", "Hub A"), sessions: [s1, s2] }]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));

    setDraft("s1", { text: "原有草稿", images: [IMG_A] });
    openNewChat({ dir: "/repo-a", noDir: false });
    const firstKey = useMesh.getState().newChat!.key;
    setDraft(firstKey, { text: "新建草稿", images: [IMG_NEW_A] });

    h.tap({ hubId: "hub-a", sessionId: "s2", kind: "approval", requestId: "req-1" });
    expect(useMesh.getState().activeId).toBe("s2");
    expect(useMesh.getState().newChat).toBeNull();

    selectSession("s1");
    expect(draftOf("s1")).toEqual({ text: "原有草稿", images: [IMG_A] });
    openNewChat();
    expect(useMesh.getState().newChat).toEqual({ key: firstKey, dir: "/repo-a", noDir: false });
    expect(draftOf(firstKey)).toEqual({ text: "新建草稿", images: [IMG_NEW_A] });

    selectSession("s2");
    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(firstKey);

    const pendingList = deferred<Reply>();
    h.map.get("hub-a")!.pendingList = pendingList;
    await connectHub("hub-a");
    h.tap({ hubId: "hub-a", sessionId: "s2", kind: "done", turnId: "t1" });
    pendingList.resolve({ type: "sessions", sessions: [s1, s2] });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s2"));

    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(firstKey);
    expect(draftOf(firstKey)).toEqual({ text: "新建草稿", images: [IMG_NEW_A] });
    expect(mutations(h.invoked)).toHaveLength(0);
  });

  it("A→B→A 手动与通知切换均恢复文字图片，同 ID 不串台、不落盘且移除配对即清理不复活", async () => {
    const h = boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [
          testSession("same-id", "A 同名", BASE_TS + 2_000, { cwd: "/a" }),
          testSession("sa2", "A2", BASE_TS + 1_000, { cwd: "/a" }),
        ],
      },
      {
        entry: makeHub("hub-b", "Hub B"),
        sessions: [
          testSession("same-id", "B 同名", BASE_TS + 2_000, { cwd: "/b" }),
          testSession("sb2", "B2", BASE_TS + 1_000, { cwd: "/b" }),
        ],
      },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));

    setDraft("same-id", { text: "A 草稿", images: [IMG_A] });
    openNewChat({ dir: "/a", noDir: false });
    const keyA = useMesh.getState().newChat!.key;
    setDraft(keyA, { text: "A 新建", images: [IMG_NEW_A] });
    // 图片 base64 绝不写入 localStorage，仅文本按 Hub 分桶持久化。
    expect(JSON.stringify(window.localStorage)).not.toContain(IMG_A.data_base64);

    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
    setDraft("same-id", { text: "B 草稿", images: [IMG_B] });

    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "A 草稿", images: [IMG_A] });
    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(keyA);

    h.tap({ hubId: "hub-b", sessionId: "sb2", kind: "approval", requestId: "ap-b" });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sb2"));
    expect(draftOf("same-id")).toEqual({ text: "B 草稿", images: [IMG_B] });

    h.tap({ hubId: "hub-a", sessionId: "sa2", kind: "done", turnId: "t-a" });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sa2"));
    expect(draftOf("same-id")).toEqual({ text: "A 草稿", images: [IMG_A] });
    expect(mutations(h.invoked)).toHaveLength(0);

    await removeHub("hub-b");
    expect(draftOf("same-id")).toEqual({ text: "A 草稿", images: [IMG_A] });
    await pairHub("hub-b");
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
    setDraft("same-id", { text: "B 新留存", images: [IMG_B] });

    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    await removeHub("hub-a");
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    expect(JSON.stringify(window.localStorage)).not.toContain("A 草稿");
    expect(draftOf("same-id")).toEqual({ text: "B 新留存", images: [IMG_B] });

    await pairHub("hub-a");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
    openNewChat();
    expect(useMesh.getState().newChat?.key).not.toBe(keyA);
  });

  it("跨主机在途发送成功不复活/失败保留，新建并发去重且切走不补发，排队撤回还原原 Hub 且移除不复活", async () => {
    const sA = testSession("same-id", "A", BASE_TS + 1_000);
    const createdA = testSession("created-a", "新建A", BASE_TS + 2_000);
    let sendD = deferred<Reply>();
    let createD = deferred<Reply>();
    let cancelD = deferred<Reply>();

    const h = boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [sA],
        onInvoke: (cmd) =>
          cmd.type === "send_message"
            ? sendD.promise
            : cmd.type === "create_session"
              ? createD.promise
              : cmd.type === "cancel_queued_message"
                ? cancelD.promise
                : undefined,
      },
      {
        entry: makeHub("hub-b", "Hub B"),
        sessions: [testSession("same-id", "B", BASE_TS + 1_000)],
      },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));

    // 1. 在途发送成功：不误清 B 同名草稿，切回 A 不复活。
    setDraft("same-id", { text: "相同文案", images: [] });
    const snapOk = draftOf("same-id");
    const pOk = send("same-id", snapOk.text, snapOk.images, false, snapOk);
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    setDraft("same-id", { text: "相同文案", images: [] });
    sendD.resolve({ type: "ok" });
    expect(await pOk).toBe(true);
    expect(draftOf("same-id").text).toBe("相同文案");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });

    // 2. 在途发送失败：切回 A 草稿仍在且不自动重发。
    sendD = deferred<Reply>();
    setDraft("same-id", { text: "失败留存", images: [IMG_A] });
    const snapFail = draftOf("same-id");
    const pFail = send("same-id", snapFail.text, snapFail.images, false, snapFail);
    await connectHub("hub-b");
    sendD.reject(new Error("断线"));
    expect(await pFail).toBe(false);
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "失败留存", images: [IMG_A] });

    // 3. 排队删除在途切到 B：不写入 B 同名会话草稿，也不覆盖原 Hub A 草稿。
    useMesh.setState({
      queues: { "same-id": [{ id: "q1", text: "待删除内容", images: [IMG_NEW_A], queued_at: 1 }] },
    });
    const view = render(<Composer session={sA} />);
    fireEvent.click(screen.getByTitle("删除排队消息"));
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    cancelD.resolve({
      type: "queued_message",
      message: { id: "q1", text: "待删除内容", images: [IMG_NEW_A], queued_at: 1 },
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(draftOf("same-id")).toEqual({ text: "相同文案", images: [] });
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({
      text: "失败留存",
      images: [IMG_A],
    });
    view.unmount();

    // 4. 新建并发去重，在途切到 B 后建会话成功不后台发消息，回 A 落入新会话不复活旧 key。
    openNewChat({ noDir: true });
    const newKey = useMesh.getState().newChat!.key;
    setDraft(newKey, { text: "首发待发", images: [IMG_NEW_A] });
    const newDraft = draftOf(newKey);
    const input = {
      provider: "codex" as const,
      model: "mock",
      effort: null,
      fast: false,
      thinking: false,
      dir: null,
      permission: "ask" as const,
    };
    const c1 = startChat(newKey, input, newDraft);
    const c2 = startChat(newKey, input, newDraft);
    expect(await c2).toBe(false);
    expect(h.invoked.filter(({ command }) => command.type === "create_session")).toHaveLength(1);
    await connectHub("hub-b");
    const sendsBefore = h.invoked.filter(({ command }) => command.type === "send_message").length;
    createD.resolve({ type: "session", ...createdA });
    expect(await c1).toBe(false);
    expect(h.invoked.filter(({ command }) => command.type === "send_message")).toHaveLength(
      sendsBefore,
    );
    h.map.get("hub-a")!.sessions = [createdA, sA];
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("created-a"));
    expect(draftOf("created-a")).toEqual(newDraft);
    openNewChat();
    expect(useMesh.getState().newChat?.key).not.toBe(newKey);

    // 5. 删除在途移除原 Hub：回包成功绝不复活旧草稿。
    cancelD = deferred<Reply>();
    selectSession("same-id");
    useMesh.setState({
      queues: { "same-id": [{ id: "q2", text: "已删主机排队", images: [], queued_at: 2 }] },
    });
    render(<Composer session={sA} />);
    fireEvent.click(screen.getByTitle("删除排队消息"));
    await removeHub("hub-a");
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    expect(JSON.stringify(window.localStorage)).not.toContain("A 草稿");
    cancelD.resolve({
      type: "queued_message",
      message: { id: "q2", text: "已删主机排队", images: [], queued_at: 2 },
    });
    await Promise.resolve();
    await Promise.resolve();
    await pairHub("hub-a");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("created-a"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
  });

  it("发消息瞬间乐观清空不粘连新输入；失败无损前置回填，已删主机失败不复活", async () => {
    const s1 = testSession("s1", "主会话", BASE_TS + 1_000);
    let sendD = deferred<Reply>();
    boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [s1],
        onInvoke: (cmd) => (cmd.type === "send_message" ? sendD.promise : undefined),
      },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));

    // 1. 发出瞬间立即清空，等待期间新打的字在成功回包后原样保留、不粘连旧文本。
    setDraft("s1", { text: "第一句", images: [IMG_A] });
    const snap1 = draftOf("s1");
    const p1 = send("s1", snap1.text, snap1.images, false, snap1);
    expect(draftOf("s1")).toEqual({ text: "", images: [] });
    setDraft("s1", { text: "等待期间新输入", images: [IMG_B] });
    sendD.resolve({ type: "ok" });
    expect(await p1).toBe(true);
    expect(draftOf("s1")).toEqual({ text: "等待期间新输入", images: [IMG_B] });

    // 2. RPC 失败时无损前置还原文字和图片，绝不覆盖用户新敲内容。
    sendD = deferred<Reply>();
    setDraft("s1", { text: "发送失败文本", images: [IMG_A] });
    const snap2 = draftOf("s1");
    const p2 = send("s1", snap2.text, snap2.images, false, snap2);
    expect(draftOf("s1")).toEqual({ text: "", images: [] });
    setDraft("s1", { text: "后续新敲文字", images: [IMG_B] });
    sendD.reject(new Error("网络超时"));
    expect(await p2).toBe(false);
    expect(draftOf("s1")).toEqual({
      text: "发送失败文本\n后续新敲文字",
      images: [IMG_A, IMG_B],
    });

    // 3. 在途发送期间移除并重配 Hub：旧周期发送失败绝不污染新周期草稿。
    sendD = deferred<Reply>();
    setDraft("s1", { text: "旧周期失败草稿", images: [IMG_A] });
    const snap3 = draftOf("s1");
    const p3 = send("s1", snap3.text, snap3.images, false, snap3);
    await removeHub("hub-a");
    await pairHub("hub-a");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
    sendD.reject(new Error("旧周期断线"));
    expect(await p3).toBe(false);
    expect(draftOf("s1")).toEqual({ text: "", images: [] });
  });

  it("startConnection 下切 Hub 绝不跨写或清空旧 Hub localStorage 草稿，且 200ms 防抖窗口内切 Hub 保留末段输入", async () => {
    const sA = testSession("sA", "A 会话", BASE_TS + 2_000);
    const sB = testSession("sB", "B 会话", BASE_TS + 1_000);
    boot([
      { entry: makeHub("hub-a", "Hub A"), sessions: [sA] },
      { entry: makeHub("hub-b", "Hub B"), sessions: [sB] },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sA"));

    // 先分别在 Hub A 与 Hub B 写入草稿，确保两主机持久化分桶互不干扰。
    setDraft("sA", { text: "Hub A 专属草稿", images: [] });
    flushPersistedDrafts();
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sB"));
    setDraft("sB", { text: "Hub B 专属草稿", images: [] });
    flushPersistedDrafts();

    // 切回 Hub A 后再切 Hub B：验证 Hub A 原草稿未被清空，也未混入 Hub B 的 sB 草稿。
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sA"));
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sB"));
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "sA")).toBe("Hub A 专属草稿");
    expect(loadPersistedHubDraft("hub-a", "sB")).toBe("");
    expect(loadPersistedHubDraft("hub-b", "sB")).toBe("Hub B 专属草稿");
    expect(loadPersistedHubDraft("hub-b", "sA")).toBe("");

    // 切回 Hub A 并在 Composer 的 200ms 防抖窗口内连续输入后立即切 Hub B，末段输入必须落回 Hub A 内存与持久化分桶。
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sA"));
    const view = render(<Composer session={sA} />);
    const input = view.getByRole("textbox") as HTMLTextAreaElement;
    expect(input.value).toBe("Hub A 专属草稿");
    fireEvent.change(input, { target: { value: "Hub A 专属草稿+200ms末段" } });
    // 仍在 200ms 防抖窗口内立即切往 Hub B 并切换展示的 session。
    await act(async () => {
      await connectHub("hub-b");
    });
    view.rerender(<Composer session={sB} />);
    flushPersistedDrafts();
    expect(useMesh.getState().hubDrafts["hub-a"]?.drafts["sA"]?.text).toBe(
      "Hub A 专属草稿+200ms末段",
    );
    expect(loadPersistedHubDraft("hub-a", "sA")).toBe("Hub A 专属草稿+200ms末段");
    expect(input.value).toBe("Hub B 专属草稿");

    // 200ms 窗口内移除当前 Hub B 时，卸载/切换清理绝不得把草稿复活回 localStorage。
    fireEvent.change(input, { target: { value: "Hub B 即将删除的末段" } });
    await act(async () => {
      await removeHub("hub-b");
    });
    view.unmount();
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-b", "sB")).toBe("");
    expect(useMesh.getState().hubDrafts["hub-b"]).toBeUndefined();
  });

  it("移动端发送后立即清空失焦并拦截语音输入法延迟润色回填，但不误杀新输入、粘贴与失败回填", async () => {
    const s1 = testSession("s1", "语音输入回归", BASE_TS + 1_000);
    let failNext = false;
    boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [s1],
        onInvoke: (cmd) => {
          if (cmd.type === "send_message" && failNext) {
            return Promise.reject(new Error("网络波动"));
          }
          return undefined;
        },
      },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
    const capsSpy = vi
      .spyOn(connection, "capabilities")
      .mockReturnValue(testCaps({ platform: "android", hasHardwareKeyboard: false }));
    try {
      const sent =
        "我想知道软件测试是怎么测试的呀？因为我们不是写的是 RTL 吗？你软件测试能测试什么？";
      const polished =
        "我想知道，软件测试是怎么测试的呀？因为我们不是写的是 RTL 吗？软件测试能测试什么？";
      expect(
        isLikelyPostSendGhost(sent, polished, {
          elapsedMs: 400,
          source: "change",
          hadComposing: false,
        }),
      ).toBe(true);
      expect(
        isLikelyPostSendGhost(sent, "那单元测试怎么写呢", {
          elapsedMs: 400,
          source: "change",
          hadComposing: false,
        }),
      ).toBe(false);

      const view = render(<Composer session={s1} />);
      const input = view.getByRole("textbox") as HTMLTextAreaElement;
      vi.useFakeTimers();
      try {
        input.focus();
        fireEvent.change(input, { target: { value: sent } });
        fireEvent.click(view.getByTitle("发送"));

        // 发送瞬间 DOM 与 store 同步清空并失焦，断掉 Android 语音输入法残留连接。
        expect(input.value).toBe("");
        expect(document.activeElement).not.toBe(input);
        expect(draftOf("s1").text).toBe("");

        // 模拟 Android 语音输入法在发送后 400ms 延迟补发标点/删字润色版 onChange 与 compositionend：必须全部拦截清空。
        act(() => {
          vi.advanceTimersByTime(400);
        });
        fireEvent.change(input, { target: { value: polished } });
        expect(input.value).toBe("");
        expect(draftOf("s1").text).toBe("");
        fireEvent.compositionEnd(input, { data: polished, target: { value: polished } });
        expect(input.value).toBe("");
        flushPersistedDrafts();
        expect(loadPersistedHubDraft("hub-a", "s1")).toBe("");

        // 用户真正输入新消息不被误杀。
        fireEvent.change(input, { target: { value: "换个问题继续问" } });
        expect(input.value).toBe("换个问题继续问");

        // 跨过 500ms 防误连击冷却后再次发送，并验证用户主动粘贴原句重发同样不被误杀。
        act(() => {
          vi.advanceTimersByTime(600);
        });
        fireEvent.click(view.getByTitle("发送"));
        expect(input.value).toBe("");
        fireEvent.paste(input, {
          clipboardData: { files: [], items: [], getData: () => "换个问题继续问" },
        });
        fireEvent.change(input, { target: { value: "换个问题继续问" } });
        expect(input.value).toBe("换个问题继续问");

        // 发送失败时 prependHubDraft 必须正常回填原草稿且解除幽灵拦截。
        act(() => {
          vi.advanceTimersByTime(600);
        });
        failNext = true;
        fireEvent.click(view.getByTitle("发送"));
        await act(async () => {
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(input.value).toBe("换个问题继续问");
      } finally {
        vi.useRealTimers();
      }
    } finally {
      capsSpy.mockRestore();
    }
  });

  it("桌面端 IME 组词中点击发送会重置组词态且不被同步 compositionend 复活草稿", async () => {
    const s1 = testSession("s1", "桌面组词发送", BASE_TS + 1_000);
    boot([{ entry: makeHub("hub-a", "Hub A"), sessions: [s1] }]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
    const view = render(<Composer session={s1} />);
    const input = view.getByRole("textbox") as HTMLTextAreaElement;
    input.focus();
    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "正在组词的话" } });
    fireEvent.click(view.getByTitle("发送"));
    expect(input.value).toBe("");
    fireEvent.compositionEnd(input, { data: "正在组词的话", target: { value: "正在组词的话" } });
    expect(input.value).toBe("");
    expect(draftOf("s1").text).toBe("");
  });
});
