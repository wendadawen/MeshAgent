import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { parseLocalRecord, readLocalRawResult } from "../src/state/boundedStorage";
import {
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
  resetPersistedDraftsForTest,
} from "../src/state/draftPersistence";
import {
  restoreFailedNewChatDraft,
  stashCurrentNewChat,
  switchHubDrafts,
  syncHubDraftText,
} from "../src/state/drafts";
import { resolveCodeWrap, SIZE, usePrefs } from "../src/state/prefs";
import {
  flushQuestionDrafts,
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";

beforeEach(() => {
  window.localStorage.clear();
  resetPersistedDraftsForTest();
  resetQuestionDraftsForTest();
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("boundedStorage, draftPersistence, and questionDrafts", () => {
  it("V50-885: localStorage.getItem 瞬态 SecurityError 不清空内存草稿与提问草稿", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    persistHubDraft("h1", "s1", "keep-draft");
    patchQuestionDraft("h1", "s1", "q1", { singleDraft: "keep-question" });
    flushQuestionDrafts();

    const origGet = Storage.prototype.getItem;
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, k: string) {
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
  });

  it("V50-234: parseLocalRecord 拒绝顶层 JSON 数组", () => {
    expect(parseLocalRecord('[{"s1":{"text":"x","updatedAt":1}}]')).toBeNull();
    expect(parseLocalRecord('{"ok":true}')).toEqual({ ok: true });
  });

  it("V50-891: draftPersistence 键编码隔离含 \\0 的 hub/session", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    persistHubDraft("a\0b", "c", "first");
    vi.setSystemTime(10_010);
    persistHubDraft("a", "b\0c", "second");
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("a\0b", "c")).toBe("first");
    expect(loadPersistedHubDraft("a", "b\0c")).toBe("second");
  });

  it("V50-894: draftPersistence 限制远未来 updatedAt 不得永久置顶 LRU", () => {
    vi.useFakeTimers();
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

  it("V50-764: 标签 A 对已落盘草稿的防抖修改在标签 B 删除后不复活旧草稿", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    persistHubDraft("h1", "s1", "initial");
    // 防抖期内继续编辑（s1 已存在上一份磁盘快照中）
    vi.setSystemTime(10_050);
    persistHubDraft("h1", "s1", "stale-edit");
    // 标签 B 发送/清空 s1
    window.localStorage.setItem("meshagent:drafts:v1", JSON.stringify({}));
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("h1", "s1")).toBe("");
  });

  it("V50-021: 配额溢出截断落盘副本时保留完整内存活草稿", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    const origSet = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:drafts:v1" && v.length > 150) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      return origSet.call(this, k, v);
    });
    persistHubDraft("h1", "s1", "Z".repeat(500));
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("h1", "s1")).toHaveLength(500);
    const stored = JSON.parse(window.localStorage.getItem("meshagent:drafts:v1") ?? "{}") as {
      h1?: { s1?: { text: string } };
    };
    expect(stored.h1?.s1?.text.length ?? 0).toBeGreaterThan(0);
    expect(stored.h1?.s1?.text.length ?? 0).toBeLessThan(500);
  });

  it("V50-235: questionDrafts sanitizePicked 限制键数、元素数与单元素长度", () => {
    const hugePicked: Record<string, string[]> = {};
    for (let i = 0; i < 60; i += 1) {
      hugePicked[`k${i}`] = [
        "x".repeat(20_000),
        ...Array.from({ length: 60 }, (_, j) => `opt-${j}`),
      ];
    }
    patchQuestionDraft("h1", "s1", "q1", { picked: hugePicked });
    const draft = getQuestionDraft("h1", "s1", "q1");
    expect(Object.keys(draft.picked).length).toBeLessThanOrEqual(50);
    expect(draft.picked.k0?.length).toBeLessThanOrEqual(50);
    expect(draft.picked.k0?.every((id) => id.length <= 256)).toBe(true);
  });
});

describe("drafts prototype & lifecycle guards", () => {
  it("V50-016 & V50-888: hubId/sessionId 为原型键时不崩溃不泄漏", () => {
    const state = {
      hubId: "toString",
      hubs: [{ hubId: "toString" }],
      drafts: {},
      newChat: { key: "constructor", dir: null, noDir: true },
      hubDrafts: {},
    };
    expect(() => stashCurrentNewChat(state)).not.toThrow();
    expect(() => switchHubDrafts(state, "toString", "constructor")).not.toThrow();
    expect(() => syncHubDraftText(state, "toString", "constructor", "hi")).not.toThrow();
    expect(
      restoreFailedNewChatDraft(
        state,
        "toString",
        { key: "k1", dir: null, noDir: true },
        { text: "saved", images: [] },
      ),
    ).toBeDefined();
  });

  it("V50-551: 存在另一激活 NewChat(k2) 时 restoreFailedNewChatDraft(k1) 不被切会话误删", () => {
    const s = {
      hubId: "h1",
      hubs: [{ hubId: "h1" }],
      drafts: { k2: { text: "typing k2", images: [] } },
      newChat: { key: "k2", dir: null, noDir: true },
      hubDrafts: {},
    };
    const afterRestore = restoreFailedNewChatDraft(
      s,
      "h1",
      { key: "k1", dir: null, noDir: true },
      { text: "failed k1", images: [] },
    );
    const nextState = { ...s, ...afterRestore };
    const afterStash = stashCurrentNewChat(nextState);
    const finalDrafts: Record<string, { text: string; images: unknown[] }> =
      afterStash.drafts ?? nextState.drafts;
    expect(finalDrafts.k1?.text).toBe("failed k1");
    expect(finalDrafts.k2?.text).toBe("typing k2");
  });

  it("V50-024: switchHubDrafts 同 Hub 早返回保留 newChat", () => {
    const newChat = { key: "k1", dir: "/a", noDir: false };
    const s = {
      drafts: { k1: { text: "hello", images: [] } },
      newChat,
      hubDrafts: {},
    };
    const res = switchHubDrafts(s, "h1", "h1");
    expect(res.newChat).toBe(newChat);
    expect(res.drafts).toBe(s.drafts);
  });
});

describe("prefs hardening", () => {
  it("V50-254 & V50-886: setItem 写盘失败不污染 lastPersistedSnapshot", () => {
    usePrefs.setState({ theme: "light", lastHubId: "hub-1" });
    const origSet = Storage.prototype.setItem;
    let fail = true;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent.v4.prefs" && fail) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      return origSet.call(this, k, v);
    });
    usePrefs.getState().set({ lastHubId: "hub-2" });
    fail = false;
    usePrefs.getState().set({ theme: "dark" });
    const disk = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: { theme?: string; lastHubId?: string };
    };
    expect(disk.state?.theme).toBe("dark");
    expect(disk.state?.lastHubId).toBe("hub-2");
  });

  it("V50-763: 冷启动基线为空时仍按 DEFAULT_PERSISTED 与磁盘增量合并", () => {
    window.localStorage.removeItem("meshagent.v4.prefs");
    usePrefs.persist.rehydrate();
    // 模拟另一标签页先写入 theme: "dark"
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({ state: { theme: "dark", sendKey: "enter", fontScale: 1 }, version: 0 }),
    );
    usePrefs.getState().set({ fontScale: 1.25 });
    const disk = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: { theme?: string; fontScale?: number };
    };
    expect(disk.state?.theme).toBe("dark");
    expect(disk.state?.fontScale).toBe(1.25);
  });

  it("V50-887: 截断 JSON 或非零 version 不抛错且 hasHydrated 为 true", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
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
  });

  it("V50-611: 他窗删除的 lastByHub 键在修改无关字段时不复活", () => {
    usePrefs.getState().setLastForHub("hub-old", { permission: "ask", dir: "/old" });
    const disk = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state: Record<string, unknown>;
      version: number;
    };
    disk.state.lastByHub = {};
    window.localStorage.setItem("meshagent.v4.prefs", JSON.stringify(disk));
    usePrefs.getState().set({ fontScale: 1.1 });
    const after = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: { lastByHub?: Record<string, unknown> };
    };
    expect(after.state?.lastByHub?.["hub-old"]).toBeUndefined();
  });

  it("V50-765 & V50-259: rehydrate 保留 panelMaximized 且删键后重置内存态", () => {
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
  });

  it("V50-233 & V50-893: lastHubId 与 lastByHub 拒绝原型污染键", () => {
    const evilByHub = JSON.parse(
      '{"__proto__":{"permission":"ask","dir":"/evil"},"ok":{"permission":"auto","dir":"/ok"}}',
    ) as Record<string, { permission: "ask" | "auto"; dir: string | null }>;
    usePrefs.getState().set({ lastHubId: "__proto__", lastByHub: evilByHub });
    expect(usePrefs.getState().lastHubId).toBeNull();
    expect(Object.prototype.hasOwnProperty.call(usePrefs.getState().lastByHub, "__proto__")).toBe(
      false,
    );
    expect(usePrefs.getState().lastByHub.ok?.dir).toBe("/ok");
  });

  it("code reading prefs default values, resolveCodeWrap, and persistence sanitization", () => {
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

    usePrefs.getState().set({
      codeWrap: true,
      diffLayout: "unified",
      filesTreePinned: false,
    });
    const saved = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: { codeWrap?: boolean | null; diffLayout?: string; filesTreePinned?: boolean };
    };
    expect(saved.state?.codeWrap).toBe(true);
    expect(saved.state?.diffLayout).toBe("unified");
    expect(saved.state?.filesTreePinned).toBe(false);
  });
});
