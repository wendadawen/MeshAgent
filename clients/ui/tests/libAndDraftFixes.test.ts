// lib、草稿持久化、偏好与批注隔离回归单测（覆盖原型污染、数值/时间边界、配额淘汰与跨页同步）。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { writeClipboardText } from "../src/lib/clipboard";
import { runWithConcurrency } from "../src/lib/concurrency";
import {
  clock,
  compareSemver,
  dayLabel,
  duration,
  formatBytes,
  formatCacheSummary,
  formatFileMention,
  formatResetIn,
  formatTokRate,
  fullTime,
  homePath,
  idleCountdownText,
  limit,
  memorySize,
  nextDayLabelDelayMs,
  nextRelAgoDelayMs,
  normalizeRelayUrl,
  parseSafeHttpUrl,
  relAgo,
  relCompact,
  relShort,
  tailPath,
  tick,
  tokens,
  toolDuration,
  version,
} from "../src/lib/format";
import { parseSystemWakeMessage } from "../src/lib/systemMessage";
import {
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
  resetPersistedDraftsForTest,
  subscribePersistedDrafts,
} from "../src/state/draftPersistence";
import { switchHubDrafts } from "../src/state/drafts";
import { usePrefs } from "../src/state/prefs";
import {
  flushQuestionDrafts,
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import {
  addReviewAnnotation,
  clearReviewAnnotationsForHub,
  flushReviewAnnotationsToComposer,
  formatLineRangeLabel,
  listReviewAnnotations,
  nextLineSelection,
} from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";

describe("lib 纯工具边界与解析回归", () => {
  it("BUG-020/021/025/875/876: 时间与时长格式化防护 NaN、进位与自然日跨午夜", () => {
    expect(toolDuration(Number.NaN)).toBe("0.0s");
    expect(toolDuration(-500)).toBe("0.0s");
    expect(toolDuration(59_949)).toBe("59.9s");
    expect(toolDuration(59_950)).toBe("1m 0s");
    expect(toolDuration(119_500)).toBe("2m 0s");
    expect(toolDuration(Number.POSITIVE_INFINITY)).toBe("0.0s");

    expect(duration(Number.NaN)).toBe("0 秒");
    expect(duration(Number.POSITIVE_INFINITY)).toBe("0 秒");
    expect(tick(Number.NaN)).toBe("0:00");
    expect(tick(-1000)).toBe("0:00");
    expect(idleCountdownText("idle", Number.NaN, Date.now(), Number.NaN)).toBe("闲置 0 秒");

    expect(clock(Number.NaN)).toBe("—");
    expect(clock(Number.MAX_SAFE_INTEGER)).toBe("—");
    expect(fullTime(Number.NaN)).toBe("—");
    expect(dayLabel(Number.NaN, Date.now())).toBe("—");
    expect(nextDayLabelDelayMs(Number.NaN, Date.now())).toBeNull();
    expect(nextDayLabelDelayMs(Date.now(), Number.MAX_SAFE_INTEGER)).toBeNull();
    expect(formatResetIn(Date.now() + 120_000, Number.NaN)).toBeNull();
    expect(relCompact(Number.MAX_SAFE_INTEGER, 0)).toBe("—");

    const base = new Date(2026, 5, 10, 12, 0, 0).getTime();
    expect(relAgo(base, base + 3_569_000)).toBe("59 分钟前");
    expect(relAgo(base, base + 3_570_000)).toBe("1 小时前");
    const delayAt5930 = nextRelAgoDelayMs(base, base + 3_570_000);
    expect(delayAt5930).not.toBeNull();
    expect(relAgo(base, base + 3_570_000 + delayAt5930!)).toBe("2 小时前");

    // 26 小时前但跨了 2 个日历午夜（6 月 8 日 23:00 vs 6 月 10 日 01:00）不得误标「昨天」
    const twoCalDaysAgo = new Date(2026, 5, 8, 23, 0, 0).getTime();
    const afterMidnight = new Date(2026, 5, 10, 1, 0, 0).getTime();
    expect(relAgo(twoCalDaysAgo, afterMidnight)).toBe("2 天前");
    expect(relShort(twoCalDaysAgo, afterMidnight)).toBe("2 天");
    expect(relAgo(Number.NaN, afterMidnight)).toBe("—");
    expect(relShort(Number.MAX_SAFE_INTEGER, afterMidnight)).toBe("—");
  });

  it("BUG-133/508/510/775/877: SemVer 预发布排序与数值单位进位舍入边界", () => {
    expect(compareSemver("0.9.0", "0.9.0-rc.1")).toBeGreaterThan(0);
    expect(compareSemver("0.9.0-rc.1", "0.9.0")).toBeLessThan(0);
    expect(compareSemver("0.9.0-rc.2", "0.9.0-rc.10")).toBeLessThan(0);
    expect(compareSemver("0.9.0-alpha.1", "0.9.0-alpha.beta")).toBeLessThan(0);
    expect(compareSemver("0.9.0+build.1", "0.9.0+build.2")).toBe(0);

    expect(tokens(Number.NaN)).toBe("0");
    expect(tokens(-10)).toBe("0");
    expect(tokens(999_949)).toBe("999.9k");
    expect(tokens(999_950)).toBe("1M");
    expect(tokens(1_250_000)).toBe("1.25M");

    expect(limit(Number.NaN)).toBe("0");
    expect(limit(0)).toBe("0");
    expect(limit(500)).toBe("500");
    expect(limit(999_500)).toBe("1M");

    expect(formatBytes(Number.NaN)).toBe("0 B");
    expect(formatBytes(-1)).toBe("0 B");
    expect(formatBytes(1024 * 1024 - 1)).toBe("1.0 MB");

    expect(memorySize(Number.NaN)).toBe("—");
    expect(memorySize(1023.6 * 1024 * 1024)).toBe("1.0 GB");

    expect(formatTokRate(Number.NaN, false)).toBe("0.0t/s");
    expect(formatTokRate(9.96, false)).toBe("10t/s");
    expect(formatCacheSummary(Number.NaN, -5)).toBeNull();
    expect(formatCacheSummary(Number.NaN, 1200)).toBe("写 1.2k");
    expect(version("   ")).toBe("未知版本");
    expect(formatFileMention("a.ts", Number.NaN, 5)).toBe("@a.ts");
  });

  it("BUG-245/509/511/741: URL 规范化、安全校验与路径折叠", () => {
    expect(normalizeRelayUrl("wss://user:p@ss@relay.example.com/ws/?token=abc#frag")).toBe(
      "wss://relay.example.com/ws",
    );
    expect(normalizeRelayUrl("wss://relay.example.com/@org/ws/")).toBe(
      "wss://relay.example.com/@org/ws",
    );

    expect(parseSafeHttpUrl("https://../")).toBeNull();
    expect(parseSafeHttpUrl("https://.../")).toBeNull();
    expect(parseSafeHttpUrl("https://.example.com/")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com./")?.hostname).toBe("example.com.");

    expect(homePath("c:\\users\\alice\\repo")).toBe("~/repo");
    expect(tailPath("/a/b/c/d/", 2)).toBe("…/c/d");
    expect(tailPath("/a/b/c", 0)).toBe("…/c");
    expect(tailPath("C:\\", 2)).toBe("C:/");
  });

  it("BUG-022/708/497/512/787: 并发限流 NaN、剪贴板 false 回退与唤醒消息围栏/多 task_id", async () => {
    const visited: number[] = [];
    await runWithConcurrency([1, 2, 3], Number.NaN, async (item) => {
      visited.push(item);
    });
    expect(visited).toEqual([1, 2, 3]);

    const origClipboard = navigator.clipboard;
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    try {
      const ok = await writeClipboardText("hi", async () => false);
      expect(ok).toBe(true);
      expect(writeText).toHaveBeenCalledWith("hi");
    } finally {
      Object.defineProperty(navigator, "clipboard", { value: origClipboard, configurable: true });
    }

    const trailingNewline =
      "[后台任务完成] 「构建」（task_id: bg-1），状态：成功（退出码 0），耗时 2s。\n最近输出：\n```\nok\n```\n";
    expect(parseSystemWakeMessage(trailingNewline)?.detail).toBe("ok");

    const emptyFence =
      "[后台任务完成] 「空输出」（task_id: bg-2），状态：成功（退出码 0），耗时 1s。\n最近输出：\n```\n```\r\n";
    expect(parseSystemWakeMessage(emptyFence)?.detail).toBe("");

    const multiTaskBg =
      "[后台任务完成] 「真实任务」（task_id: bg-real），状态：成功（退出码 0），耗时 3s。正文中含「伪造」（task_id: bg-fake），状态：失败（退出码 1），耗时 9s。";
    expect(parseSystemWakeMessage(multiTaskBg)).toMatchObject({
      title: "真实任务",
      taskId: "bg-real",
      tone: "ok",
    });

    const multiTaskTimer =
      "[定时唤醒] 「真闹钟」（task_id: tmr-1）已到点：检查「子任务」（task_id: tmr-2）是否完成";
    expect(parseSystemWakeMessage(multiTaskTimer)).toMatchObject({
      title: "真闹钟",
      taskId: "tmr-1",
      detail: "检查「子任务」（task_id: tmr-2）是否完成",
    });
  });
});

describe("草稿持久化与提问草稿原型防护、配额淘汰与跨页同步", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    window.localStorage.clear();
    resetPersistedDraftsForTest();
    resetQuestionDraftsForTest();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    window.localStorage.clear();
    resetPersistedDraftsForTest();
    resetQuestionDraftsForTest();
  });

  it("BUG-294/297/962/903/729/904: draftPersistence 原型隔离、溢出时间戳、配额保护与孤儿清理", () => {
    const origToString = Object.prototype.toString;
    window.localStorage.setItem(
      "meshagent:drafts:v1",
      '{"__proto__":{"polluted":true},"hub-a":{"s1":{"text":"old","updatedAt":1e309}}}',
    );
    expect(({} as Record<string, unknown>).polluted).toBeUndefined();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("old");

    // hubId = "toString" 不得篡改 Object.prototype.toString
    persistHubDraft("toString", "s1", "safe");
    expect(Object.prototype.toString).toBe(origToString);
    expect(loadPersistedHubDraft("toString", "s1")).toBe("safe");

    // 跨窗 storage 事件触发订阅通知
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

    // 同毫秒配额淘汰保护当前刚编辑的草稿
    resetPersistedDraftsForTest();
    vi.setSystemTime(1_000_000);
    persistHubDraft("hub-a", "old-1", "a".repeat(200));
    persistHubDraft("hub-a", "old-2", "b".repeat(200));
    flushPersistedDrafts();
    const origSetItem = Storage.prototype.setItem;
    const setSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:drafts:v1" && v.length > 350) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      origSetItem.call(this, k, v);
    });
    persistHubDraft("hub-a", "new-active", "keep-me");
    flushPersistedDrafts();
    setSpy.mockRestore();
    expect(loadPersistedHubDraft("hub-a", "new-active")).toBe("keep-me");

    // switchHubDrafts 同步清除被覆盖的 prevNew.key 持久化条目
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

  it("BUG-023/295/298/728/905/966: questionDrafts 原型防护、保活内存、emoji 截断、上限保护与跨页同步", () => {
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

    // 配额降级不覆写活内存，也不写出 emoji 截断后的空串僵尸条目
    resetQuestionDraftsForTest();
    patchQuestionDraft("hub-a", "s1", "q-emoji", { customs: { a: "😀" } });
    vi.advanceTimersByTime(250);
    const setItem = Storage.prototype.setItem;
    const emojiQuotaSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:question_drafts:v1" && v.includes("😀")) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      setItem.call(this, k, v);
    });
    patchQuestionDraft("hub-a", "s1", "q-emoji", { customs: { a: "😀", b: "😀" } });
    flushQuestionDrafts();
    emojiQuotaSpy.mockRestore();
    const emojiRaw = window.localStorage.getItem("meshagent:question_drafts:v1") ?? "";
    expect(emojiRaw).not.toContain('"a":""');
    expect(emojiRaw).not.toContain('"b":""');
    expect(getQuestionDraft("hub-a", "s1", "q-emoji").customs.a).toBe("😀");

    resetQuestionDraftsForTest();
    const fullText = "答".repeat(120);
    patchQuestionDraft("hub-a", "s1", "q-big", { singleDraft: fullText });
    vi.advanceTimersByTime(250);
    const quotaSpy = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      k: string,
      v: string,
    ) {
      if (k === "meshagent:question_drafts:v1" && v.length > 180) {
        throw new DOMException("quota", "QuotaExceededError");
      }
      setItem.call(this, k, v);
    });
    patchQuestionDraft("hub-a", "s1", "q-big", { singleDraft: "答".repeat(200) });
    flushQuestionDrafts();
    quotaSpy.mockRestore();
    expect(getQuestionDraft("hub-a", "s1", "q-big").singleDraft.length).toBe(200);

    // 达 50 条上限时遭遇时钟回拨仍保护当前编辑键
    resetQuestionDraftsForTest();
    vi.setSystemTime(2_000_000);
    for (let i = 0; i < 50; i += 1) {
      patchQuestionDraft("hub-a", "s1", `q-${i}`, { singleDraft: `v-${i}` });
    }
    vi.setSystemTime(1_000_000);
    patchQuestionDraft("hub-a", "s1", "q-latest", { singleDraft: "must-keep" });
    expect(getQuestionDraft("hub-a", "s1", "q-latest").singleDraft).toBe("must-keep");

    // storage 事件同步外部修改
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

describe("prefs 校验/降级/增量合并与 reviewAnnotations 隔离", () => {
  beforeEach(() => {
    window.localStorage.clear();
    clearReviewAnnotationsForHub("hub-a");
    clearReviewAnnotationsForHub("hub-b");
    useMesh.setState({ hubId: "hub-a", drafts: {} });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    window.localStorage.clear();
  });

  it("BUG-219/292/727/967: prefs 校验损坏数据、吞 storage 异常、过滤原型键并增量合并跨页偏好", () => {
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

    // 他页修改 theme，本页只改 sendKey，磁盘上不得丢失他页 theme
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({
        state: {
          ...JSON.parse(window.localStorage.getItem("meshagent.v4.prefs")!).state,
          theme: "light",
        },
        version: 0,
      }),
    );
    usePrefs.getState().set({ sendKey: "mod" });
    const persisted = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs")!).state;
    expect(persisted.theme).toBe("light");
    expect(persisted.sendKey).toBe("mod");

    // QuotaExceededError / SecurityError 下不中断写入
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("blocked", "SecurityError");
    });
    expect(() => usePrefs.getState().set({ theme: "dark" })).not.toThrow();
    expect(usePrefs.getState().theme).toBe("dark");
  });

  it("BUG-024/906: reviewAnnotations 拒收双端 NaN 行号并阻止跨 Hub 注入输入框", () => {
    expect(
      addReviewAnnotation({
        hubId: "hub-a",
        sessionId: "s1",
        path: "src/app.ts",
        startLine: Number.NaN,
        endLine: Number.NaN,
        note: "坏行号",
      }),
    ).toBeNull();
    expect(formatLineRangeLabel("src/app.ts", Number.NaN, Number.NaN)).toBe("src/app.ts:L1");
    expect(formatLineRangeLabel("src/app.ts", 5, Number.NaN)).toBe("src/app.ts:L5");
    expect(nextLineSelection(null, "src/app.ts", Number.NaN, false)).toEqual({
      path: "src/app.ts",
      startLine: 1,
      endLine: 1,
    });

    addReviewAnnotation({
      hubId: "hub-a",
      sessionId: "same",
      path: "src/app.ts",
      startLine: 3,
      endLine: 5,
      note: "Hub A 批注",
    });
    useMesh.setState({ hubId: "hub-b", composerInsert: null });
    expect(flushReviewAnnotationsToComposer("same", "hub-a")).toBe(0);
    expect(useMesh.getState().composerInsert).toBeNull();
    expect(listReviewAnnotations("same", "hub-a")).toHaveLength(1);

    useMesh.setState({ hubId: "hub-a", composerInsert: null });
    expect(flushReviewAnnotationsToComposer("same", "hub-a")).toBe(1);
    expect(useMesh.getState().composerInsert?.text).toContain("@src/app.ts:L3-L5");
  });
});
