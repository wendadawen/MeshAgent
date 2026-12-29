// 本地持久化回归测试：覆盖 boundedStorage、draftPersistence、drafts、questionDrafts、prefs 与 modelPrefs。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { parseLocalRecord, readLocalRawResult } from "../src/state/boundedStorage";
import {
  clearPersistedDraftsForHub,
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
  resetPersistedDraftsForTest,
  subscribePersistedDrafts,
} from "../src/state/draftPersistence";
import {
  restoreFailedNewChatDraft,
  stashCurrentNewChat,
  switchHubDrafts,
  syncHubDraftText,
} from "../src/state/drafts";
import { normalizeModelPrefs } from "../src/state/modelPrefs";
import { resolveCodeWrap, SIZE, usePrefs } from "../src/state/prefs";
import {
  flushQuestionDrafts,
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { useMesh } from "../src/state/store";
import { draftOf, openWorkspaceTab } from "../src/state/ui";

beforeEach(() => {
  window.localStorage.clear();
  resetPersistedDraftsForTest();
  resetQuestionDraftsForTest();
  useMesh.setState({ hubId: "hub-a", drafts: {}, panels: {} });
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  window.localStorage.clear();
  resetPersistedDraftsForTest();
  resetQuestionDraftsForTest();
});

describe("boundedStorage 与 draftPersistence 回归", () => {
  it("瞬态 SecurityError 保留内存草稿、parseLocalRecord 拒数组、键编码隔离 \\0 与原型污染防护", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    persistHubDraft("h1", "s1", "keep-draft");
    patchQuestionDraft("h1", "s1", "q1", { singleDraft: "keep-question" });
    flushQuestionDrafts();

    const origGet = Storage.prototype.getItem;
    const getSpy = vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (
      this: Storage,
      k: string,
    ) {
      if (k === "meshagent:drafts:v1" || k === "meshagent:question_drafts:v1") {
        throw new DOMException("denied", "SecurityError");
      }
      return origGet.call(this, k);
    });
    expect(readLocalRawResult("meshagent:drafts:v1")).toEqual({ ok: false });
    expect(loadPersistedHubDraft("h1", "s1")).toBe("keep-draft");
    expect(getQuestionDraft("h1", "s1", "q1").singleDraft).toBe("keep-question");
    flushPersistedDrafts();
    flushQuestionDrafts();
    expect(loadPersistedHubDraft("h1", "s1")).toBe("keep-draft");
    expect(getQuestionDraft("h1", "s1", "q1").singleDraft).toBe("keep-question");
    getSpy.mockRestore();

    expect(parseLocalRecord('[{"s1":{"text":"x","updatedAt":1}}]')).toBeNull();
    expect(parseLocalRecord('{"ok":true}')).toEqual({ ok: true });

    // \0 键隔离与原型污染防护
    resetPersistedDraftsForTest();
    window.localStorage.clear();
    const origToString = Object.prototype.toString;
    window.localStorage.setItem(
      "meshagent:drafts:v1",
      '{"__proto__":{"polluted":true},"hub-a":{"s1":{"text":"old","updatedAt":1e309}}}',
    );
    expect(({} as Record<string, unknown>).polluted).toBeUndefined();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("old");

    persistHubDraft("toString", "s1", "safe");
    expect(Object.prototype.toString).toBe(origToString);
    expect(loadPersistedHubDraft("toString", "s1")).toBe("safe");

    persistHubDraft("a\0b", "c", "first");
    vi.setSystemTime(10_010);
    persistHubDraft("a", "b\0c", "second");
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("a\0b", "c")).toBe("first");
    expect(loadPersistedHubDraft("a", "b\0c")).toBe("second");

    // 限制远未来 updatedAt 不得永久置顶 LRU
    resetPersistedDraftsForTest();
    vi.setSystemTime(1_000_000);
    const seed: Record<string, Record<string, { text: string; updatedAt: number }>> = {
      h1: { "pinned-bad": { text: "bad", updatedAt: Number.MAX_VALUE } },
    };
    for (let i = 0; i < 30; i += 1) {
      seed.h1![`s${i}`] = { text: `t${i}`, updatedAt: 1_000_000 + i };
    }
    window.localStorage.setItem("meshagent:drafts:v1", JSON.stringify(seed));
    persistHubDraft("h1", "new-one", "fresh");
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("h1", "pinned-bad")).toBe("");
    expect(loadPersistedHubDraft("h1", "new-one")).toBe("fresh");
  });

  it("多标签不复活已删草稿、跨窗 storage 同步、配额截断保活内存与切 Hub 孤儿清理", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);

    // 1. 干净态 flush 不写盘、不复活外部已删草稿；已落盘草稿在防抖期被外部删除后不复活，未落盘新建保留
    persistHubDraft("hub-a", "s1", "已落盘 1");
    window.localStorage.removeItem("meshagent:drafts:v1");
    flushPersistedDrafts();
    expect(window.localStorage.getItem("meshagent:drafts:v1")).toBeNull();

    vi.setSystemTime(10_300);
    persistHubDraft("hub-a", "s1", "旧草稿 1");
    vi.setSystemTime(10_350);
    persistHubDraft("hub-a", "s1", "已落盘的防抖改动");
    vi.setSystemTime(10_400);
    persistHubDraft("hub-a", "s2", "本地未落盘编辑 2");
    window.localStorage.setItem("meshagent:drafts:v1", JSON.stringify({}));
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("");
    expect(loadPersistedHubDraft("hub-a", "s2")).toBe("本地未落盘编辑 2");

    clearPersistedDraftsForHub("hub-a");
    expect(loadPersistedHubDraft("hub-a", "s2")).toBe("");

    // 2. 跨窗 storage 事件触发订阅通知
    const listener = vi.fn();
    const off = subscribePersistedDrafts(listener);
    window.localStorage.setItem(
      "meshagent:drafts:v1",
      JSON.stringify({ "hub-a": { s1: { text: "from-other-tab", updatedAt: Date.now() + 100 } } }),
    );
    window.dispatchEvent(new StorageEvent("storage", { key: "meshagent:drafts:v1" }));
    expect(listener).toHaveBeenCalled();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("from-other-tab");
    off();

    // 3. 配额溢出截断落盘副本时保留完整内存活草稿，且同毫秒淘汰保护当前刚编辑草稿
    resetPersistedDraftsForTest();
    window.localStorage.clear();
    vi.setSystemTime(1_000_000);
    persistHubDraft("hub-a", "old-1", "a".repeat(200));
    persistHubDraft("hub-a", "old-2", "b".repeat(200));
    flushPersistedDrafts();
    const origSet = Storage.prototype.setItem;
    const setSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:drafts:v1" && v.length > 350) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      return origSet.call(this, k, v);
    });
    persistHubDraft("hub-a", "new-active", "keep-me");
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "new-active")).toBe("keep-me");

    resetPersistedDraftsForTest();
    window.localStorage.clear();
    setSpy.mockImplementation(function (this: Storage, k: string, v: string) {
      if (k === "meshagent:drafts:v1" && v.length > 150) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      return origSet.call(this, k, v);
    });
    persistHubDraft("h1", "s-big", "Z".repeat(500));
    flushPersistedDrafts();
    setSpy.mockRestore();
    expect(loadPersistedHubDraft("h1", "s-big")).toHaveLength(500);
    const stored = JSON.parse(window.localStorage.getItem("meshagent:drafts:v1") ?? "{}") as {
      h1?: { "s-big"?: { text: string } };
    };
    expect(stored.h1?.["s-big"]?.text.length ?? 0).toBeGreaterThan(0);
    expect(stored.h1?.["s-big"]?.text.length ?? 0).toBeLessThan(500);

    // 4. switchHubDrafts 同步清除被覆盖的 prevNew.key 持久化条目
    resetPersistedDraftsForTest();
    window.localStorage.clear();
    persistHubDraft("hub-a", "new-old", "orphan");
    persistHubDraft("hub-a", "new-cur", "active");
    flushPersistedDrafts();
    switchHubDrafts(
      {
        drafts: { "new-cur": { text: "active", images: [] } },
        newChat: { key: "new-cur", dir: null, noDir: false },
        hubDrafts: {
          "hub-a": { drafts: {}, newChat: { key: "new-old", dir: null, noDir: false } },
        },
      },
      "hub-a",
      null,
    );
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "new-old")).toBe("");
    expect(loadPersistedHubDraft("hub-a", "new-cur")).toBe("active");
  });
});

describe("drafts 内存生命周期与 ui 原型键防护", () => {
  it("原型键安全、恢复失败 NewChat 不被其他激活草稿误删、同 Hub 切回保引用", () => {
    const protoState = {
      hubId: "toString",
      hubs: [{ hubId: "toString" }],
      drafts: {},
      newChat: { key: "constructor", dir: null, noDir: true },
      hubDrafts: {},
    };
    expect(() => stashCurrentNewChat(protoState)).not.toThrow();
    expect(() => switchHubDrafts(protoState, "toString", "constructor")).not.toThrow();
    expect(() => syncHubDraftText(protoState, "toString", "constructor", "hi")).not.toThrow();
    expect(
      restoreFailedNewChatDraft(
        protoState,
        "toString",
        { key: "k1", dir: null, noDir: true },
        { text: "saved", images: [] },
      ),
    ).toBeDefined();
    expect(draftOf("constructor")).toEqual({ text: "", images: [] });
    expect(() => openWorkspaceTab("toString", "git")).not.toThrow();

    // 存在激活 k2 时恢复失败的 k1，切会话不误删 k1
    const s = {
      hubId: "h1",
      hubs: [{ hubId: "h1" }],
      drafts: { k2: { text: "typing k2", images: [] } },
      newChat: { key: "k2", dir: null, noDir: true },
      hubDrafts: {},
    };
    const nextState = {
      ...s,
      ...restoreFailedNewChatDraft(
        s,
        "h1",
        { key: "k1", dir: null, noDir: true },
        { text: "failed k1", images: [] },
      ),
    };
    const finalDrafts: Record<string, { text: string; images: unknown[] }> =
      stashCurrentNewChat(nextState).drafts ?? nextState.drafts;
    expect(finalDrafts.k1?.text).toBe("failed k1");
    expect(finalDrafts.k2?.text).toBe("typing k2");

    // 同 Hub 早返回保留 newChat 与 drafts 引用
    const newChat = { key: "k1", dir: "/a", noDir: false };
    const sameHubState = { drafts: { k1: { text: "hello", images: [] } }, newChat, hubDrafts: {} };
    const sameRes = switchHubDrafts(sameHubState, "h1", "h1");
    expect(sameRes.newChat).toBe(newChat);
    expect(sameRes.drafts).toBe(sameHubState.drafts);
  });
});

describe("questionDrafts 原型隔离、防抖刷盘、配额保护与上限淘汰", () => {
  it("sanitizePicked 限制规模、原型防护、防抖/pagehide/空库清定时器、emoji 配额保护与跨页同步", () => {
    vi.useFakeTimers();

    // 1. sanitizePicked 限制键数、元素数与单元素长度
    const hugePicked: Record<string, string[]> = {};
    for (let i = 0; i < 60; i += 1) {
      hugePicked[`k${i}`] = [
        "x".repeat(20_000),
        ...Array.from({ length: 60 }, (_, j) => `opt-${j}`),
      ];
    }
    patchQuestionDraft("h1", "s1", "q1", { picked: hugePicked });
    const bounded = getQuestionDraft("h1", "s1", "q1");
    expect(Object.keys(bounded.picked).length).toBeLessThanOrEqual(50);
    expect(bounded.picked.k0?.length).toBeLessThanOrEqual(50);
    expect(bounded.picked.k0?.every((id) => id.length <= 256)).toBe(true);

    // 2. 非有限 step、customs 8000 截断、200ms 尾防抖与 pagehide 刷盘
    resetQuestionDraftsForTest();
    window.localStorage.clear();
    patchQuestionDraft("hub-a", "s1", "q-deb", {
      step: Number.NaN,
      customs: { k1: "X".repeat(9_000) },
      singleDraft: "回答草稿",
    });
    expect(getQuestionDraft("hub-a", "s1", "q-deb").step).toBe(0);
    expect(getQuestionDraft("hub-a", "s1", "q-deb").customs.k1?.length).toBe(8_000);
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).toBeNull();
    window.dispatchEvent(new Event("pagehide"));
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).not.toBeNull();
    flushQuestionDrafts();

    // 3. 仅待删且外部已清空时同步清定时器与脏态
    patchQuestionDraft("hub-a", "s1", "q-only-del", { singleDraft: "temp" });
    vi.advanceTimersByTime(250);
    patchQuestionDraft("hub-a", "s1", "q-only-del", { singleDraft: "" });
    window.localStorage.clear();
    expect(getQuestionDraft("hub-a", "s1", "q-only-del").singleDraft).toBe("");
    vi.advanceTimersByTime(300);
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).toBeNull();

    // 4. __proto__ 防护
    resetQuestionDraftsForTest();
    window.localStorage.setItem(
      "meshagent:question_drafts:v1",
      JSON.stringify({
        '["hub-a","s1","q1"]': {
          value: {
            step: 0,
            picked: JSON.parse('{"__proto__":["evil"],"q1":["a"]}'),
            customs: JSON.parse('{"__proto__":"evil","q1":"ok"}'),
            singleDraft: "",
          },
          updatedAt: 100,
        },
      }),
    );
    const loaded = getQuestionDraft("hub-a", "s1", "q1");
    expect(Array.isArray(Object.getPrototypeOf(loaded.picked))).toBe(false);
    expect(loaded.picked.q1).toEqual(["a"]);
    expect(loaded.customs.q1).toBe("ok");

    // 5. 配额降级不写出 emoji 截断空串僵尸条目，且保留完整活内存
    const origSet = Storage.prototype.setItem;
    resetQuestionDraftsForTest();
    window.localStorage.clear();
    patchQuestionDraft("hub-a", "s1", "q-emoji", { customs: { a: "😀" } });
    vi.advanceTimersByTime(250);
    const emojiSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:question_drafts:v1" && v.includes("😀")) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      origSet.call(this, k, v);
    });
    patchQuestionDraft("hub-a", "s1", "q-emoji", { customs: { a: "😀", b: "😀" } });
    flushQuestionDrafts();
    emojiSpy.mockRestore();
    const emojiRaw = window.localStorage.getItem("meshagent:question_drafts:v1") ?? "";
    expect(emojiRaw).not.toContain('"a":""');
    expect(emojiRaw).not.toContain('"b":""');
    expect(getQuestionDraft("hub-a", "s1", "q-emoji").customs.a).toBe("😀");

    resetQuestionDraftsForTest();
    window.localStorage.clear();
    patchQuestionDraft("hub-a", "s1", "q-big", { singleDraft: "答".repeat(120) });
    vi.advanceTimersByTime(250);
    const quotaSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:question_drafts:v1" && v.length > 180) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      origSet.call(this, k, v);
    });
    patchQuestionDraft("hub-a", "s1", "q-big", { singleDraft: "答".repeat(200) });
    flushQuestionDrafts();
    quotaSpy.mockRestore();
    expect(getQuestionDraft("hub-a", "s1", "q-big").singleDraft.length).toBe(200);

    // 6. 50 条上限遭遇时钟回拨仍保护当前编辑键，并响应 storage 外部同步
    resetQuestionDraftsForTest();
    vi.setSystemTime(2_000_000);
    for (let i = 0; i < 50; i += 1) {
      patchQuestionDraft("hub-a", "s1", `q-${i}`, { singleDraft: `v-${i}` });
    }
    vi.setSystemTime(1_000_000);
    patchQuestionDraft("hub-a", "s1", "q-latest", { singleDraft: "must-keep" });
    expect(getQuestionDraft("hub-a", "s1", "q-latest").singleDraft).toBe("must-keep");

    window.localStorage.setItem(
      "meshagent:question_drafts:v1",
      JSON.stringify({
        '["hub-a","s1","q-sync"]': {
          value: { step: 1, picked: {}, customs: {}, singleDraft: "synced" },
          updatedAt: 3_000_000,
        },
      }),
    );
    window.dispatchEvent(new StorageEvent("storage", { key: "meshagent:question_drafts:v1" }));
    expect(getQuestionDraft("hub-a", "s1", "q-sync").singleDraft).toBe("synced");
  });
});

describe("prefs 与 modelPrefs 校验、增量合并与代码阅读偏好回归", () => {
  it("损坏数据校验、原型键过滤、写盘失败不污染基线、冷启动/跨页增量合并与删键重置", () => {
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({
        state: {
          theme: "dark",
          fontScale: 0,
          sideWidth: 9999,
          notify: { approval: "yes", done: false, failed: 1, sound: true },
          lastByHub: JSON.parse(
            '{"__proto__":{"permission":"ask","dir":"/x"},"hub-a":{"permission":"ask","dir":"/repo"}}',
          ),
        },
        version: 0,
      }),
    );
    void usePrefs.persist.rehydrate();
    const state = usePrefs.getState();
    expect(state.fontScale).toBe(1);
    expect(state.sideWidth).toBe(440);
    expect(state.notify).toEqual({ approval: true, done: false, failed: true, sound: true });
    expect(({} as Record<string, unknown>).permission).toBeUndefined();
    expect(state.lastByHub["hub-a"]).toEqual({ permission: "ask", dir: "/repo" });

    // lastHubId 与 lastByHub 拒绝原型污染键
    const evilByHub = JSON.parse(
      '{"__proto__":{"permission":"ask","dir":"/evil"},"ok":{"permission":"auto","dir":"/ok"}}',
    ) as Record<string, { permission: "ask" | "auto"; dir: string | null }>;
    usePrefs.getState().set({ lastHubId: "__proto__", lastByHub: evilByHub });
    expect(usePrefs.getState().lastHubId).toBeNull();
    expect(Object.prototype.hasOwnProperty.call(usePrefs.getState().lastByHub, "__proto__")).toBe(
      false,
    );
    expect(usePrefs.getState().lastByHub.ok?.dir).toBe("/ok");

    // 他页修改 theme、删除 lastByHub 键时，本页改无关字段增量合并且不复活删键
    usePrefs.getState().setLastForHub("hub-old", { permission: "ask", dir: "/old" });
    const disk = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state: Record<string, unknown>;
      version: number;
    };
    disk.state.theme = "light";
    disk.state.lastByHub = {};
    window.localStorage.setItem("meshagent.v4.prefs", JSON.stringify(disk));
    usePrefs.getState().set({ sendKey: "mod", fontScale: 1.1 });
    const merged = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: { theme?: string; sendKey?: string; lastByHub?: Record<string, unknown> };
    };
    expect(merged.state?.theme).toBe("light");
    expect(merged.state?.sendKey).toBe("mod");
    expect(merged.state?.lastByHub?.["hub-old"]).toBeUndefined();

    // 冷启动基线为空时按默认增量合并，截断 JSON / 非零 version 不抛错且 hasHydrated=true
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    window.localStorage.removeItem("meshagent.v4.prefs");
    usePrefs.persist.rehydrate();
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({ state: { theme: "dark", sendKey: "enter", fontScale: 1 }, version: 0 }),
    );
    usePrefs.getState().set({ fontScale: 1.25 });
    expect(JSON.parse(window.localStorage.getItem("meshagent.v4.prefs")!).state).toMatchObject({
      theme: "dark",
      fontScale: 1.25,
    });

    window.localStorage.setItem("meshagent.v4.prefs", '{"state":{"theme":"da');
    usePrefs.persist.rehydrate();
    expect(usePrefs.persist.hasHydrated()).toBe(true);
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({ state: { theme: "dark" }, version: 99 }),
    );
    usePrefs.persist.rehydrate();
    expect(usePrefs.persist.hasHydrated()).toBe(true);
    expect(errSpy).not.toHaveBeenCalled();

    // rehydrate 保留 panelMaximized 且删键后重置内存主题
    usePrefs.getState().set({ theme: "dark", panelMaximized: true });
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({ state: { theme: "light" }, version: 0 }),
    );
    usePrefs.persist.rehydrate();
    expect(usePrefs.getState().theme).toBe("light");
    expect(usePrefs.getState().panelMaximized).toBe(true);
    window.localStorage.removeItem("meshagent.v4.prefs");
    usePrefs.persist.rehydrate();
    expect(usePrefs.getState().theme).toBe("system");
    expect(usePrefs.getState().panelMaximized).toBe(true);

    // setItem 瞬时失败不污染 lastPersistedSnapshot 且 SecurityError 不抛错
    usePrefs.setState({ theme: "light", lastHubId: "hub-1" });
    const origSet = Storage.prototype.setItem;
    let fail = true;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent.v4.prefs" && fail) throw new DOMException("quota", "QuotaExceededError");
      return origSet.call(this, k, v);
    });
    expect(() => usePrefs.getState().set({ lastHubId: "hub-2" })).not.toThrow();
    fail = false;
    usePrefs.getState().set({ theme: "dark" });
    expect(JSON.parse(window.localStorage.getItem("meshagent.v4.prefs")!).state).toMatchObject({
      theme: "dark",
      lastHubId: "hub-2",
    });
  });

  it("代码阅读偏好默认值/resolveCodeWrap/清洗落盘，以及 normalizeModelPrefs 保留大小写与严格布尔校验", () => {
    expect(SIZE.panel.def).toBe(520);
    expect(SIZE.panel.min).toBe(280);
    expect(resolveCodeWrap(null, true)).toBe(true);
    expect(resolveCodeWrap(null, false)).toBe(false);
    expect(resolveCodeWrap(true, false)).toBe(true);
    expect(resolveCodeWrap(false, true)).toBe(false);

    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({
        state: { codeWrap: "bad", diffLayout: "invalid", filesTreePinned: 1 },
        version: 0,
      }),
    );
    usePrefs.persist.rehydrate();
    expect(usePrefs.getState().codeWrap).toBeNull();
    expect(usePrefs.getState().diffLayout).toBe("split");
    expect(usePrefs.getState().filesTreePinned).toBe(true);

    usePrefs.getState().set({ codeWrap: true, diffLayout: "unified", filesTreePinned: false });
    expect(JSON.parse(window.localStorage.getItem("meshagent.v4.prefs")!).state).toMatchObject({
      codeWrap: true,
      diffLayout: "unified",
      filesTreePinned: false,
    });

    const prefs = normalizeModelPrefs({
      by_provider: {
        claude: {
          model: "m1",
          context_tier: "1M",
          fast: "false" as unknown as boolean,
          thinking: "false" as unknown as boolean,
        },
      },
    });
    expect(prefs.by_provider.claude?.context_tier).toBe("1M");
    expect(prefs.by_provider.claude?.fast).toBe(false);
    expect(prefs.by_provider.claude?.thinking).toBe(false);
  });

  it("usePrefs.set 复用 sanitizePersistedFields 统一校验非法枚举、越界数值与异常嵌套字段", () => {
    usePrefs.getState().set({ panelMaximized: false });
    usePrefs.getState().set({
      theme: "bogus" as "dark",
      fontScale: 99,
      sendKey: "ctrl" as "enter",
      sideWidth: 10,
      panelWidth: 99999,
      inputMin: -20,
      sideCollapsed: "yes" as unknown as boolean,
      panelMaximized: "bad" as unknown as boolean,
      notify: { approval: "nope" as unknown as boolean, done: false, failed: true, sound: true },
      last: { permission: "root" as "auto", dir: 123 as unknown as string },
    });
    const st = usePrefs.getState();
    expect(st.theme).toBe("system");
    expect(st.fontScale).toBe(1.5);
    expect(st.sendKey).toBe("enter");
    expect(st.sideWidth).toBe(SIZE.side.min);
    expect(st.panelWidth).toBe(1600);
    expect(st.inputMin).toBe(0);
    expect(st.sideCollapsed).toBe(false);
    expect(st.panelMaximized).toBe(false);
    expect(st.notify).toEqual({ approval: true, done: false, failed: true, sound: true });
    expect(st.last).toEqual({ permission: "auto", dir: null });
  });
});
