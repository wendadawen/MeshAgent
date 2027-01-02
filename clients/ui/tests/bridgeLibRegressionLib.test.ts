// 纯工具函数（lib/format、systemMessage、bytes、clipboard、concurrency）与 linkRouter / errors 边界回归测试。

import { afterEach, describe, expect, it, vi } from "vitest";
import type { UpdateState } from "../src/bridge/interface";
import {
  base64ToBytes,
  isCanonicalBase64,
  runWithConcurrency,
  writeClipboardText,
} from "../src/lib/utils";
import { errorText, toError, unexpected } from "../src/state/errors";
import {
  handleMarkdownLink,
  openHtmlPreviewLocalLink,
  resolveWorkspaceImageRef,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import {
  checkForUpdates,
  initUpdater,
  installUpdate,
  onUpdateEvent,
  stopUpdater,
  useUpdater,
} from "../src/state/updater";
import { createTestBridge } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";
import {
  baseName,
  clock,
  compareSemver,
  dayLabel,
  describeModel,
  duration,
  formatBytes,
  formatCacheSummary,
  formatFileMention,
  formatResetIn,
  formatTokRate,
  fullTime,
  homePath,
  idleCountdownText,
  isNarrowViewport,
  limit,
  memorySize,
  modelLabel,
  nextDayLabelDelayMs,
  nextRelAgoDelayMs,
  nextRelCompactDelayMs,
  normalizeRelayUrl,
  parseSafeHttpUrl,
  relAgo,
  relCompact,
  relShort,
  sliceUtf16Safe,
  tailPath,
  tick,
  titleOf,
  tokens,
  toolDuration,
  version,
} from "../src/lib/format";
import { parseSystemWakeMessage } from "../src/lib/systemMessage";

describe("systemMessage 解析与 ReDoS 防护", () => {
  it("超长重复 task_id 保持线性耗时，兼容语言围栏/空围栏/尾换行并防多 task_id 与跨行注入", () => {
    const evil = `[后台任务完成] 「${"x（task_id: ".repeat(500)}」`;
    const start = performance.now();
    expect(parseSystemWakeMessage(evil)).toBeNull();
    expect(performance.now() - start).toBeLessThan(1_000);

    const withLang =
      "[后台任务完成] 「Build」（task_id: t1），状态：成功（退出码 0），耗时 2s。\n\n最近输出：\n\n```sh\nok line\n```";
    expect(parseSystemWakeMessage(withLang)?.detail).toBe("ok line");

    const trailingNewline =
      "[后台任务完成] 「构建」（task_id: bg-1），状态：成功（退出码 0），耗时 2s。\n最近输出：\n```\nok\n```\n";
    expect(parseSystemWakeMessage(trailingNewline)?.detail).toBe("ok");

    const emptyFence =
      "[后台任务完成] 「空输出」（task_id: bg-2），状态：成功（退出码 0），耗时 1s。\n最近输出：\n```\n```\r\n";
    expect(parseSystemWakeMessage(emptyFence)?.detail).toBe("");

    const unclosed =
      "[后台任务完成] 「Build」（task_id: t1），状态：成功（退出码 0），耗时 2s。\n最近输出：\n```\nhello\nworld```";
    expect(parseSystemWakeMessage(unclosed)?.detail).toBe("hello\nworld```");

    expect(parseSystemWakeMessage("[定时唤醒] 「T」（task_id: a\nb）已到点：\nhi")).toBeNull();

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

describe("bytes、clipboard 与 concurrency 边界", () => {
  it("严格校验 RFC 4648 §3.5 规范 Base64 填充低位归零", () => {
    expect(isCanonicalBase64("AQ==")).toBe(true);
    expect(isCanonicalBase64("Zg==")).toBe(true);
    expect(isCanonicalBase64("AB==")).toBe(false);
    expect(isCanonicalBase64("Zh==")).toBe(false);
    expect(isCanonicalBase64("AAB=")).toBe(false);
    expect(() => base64ToBytes("AB==")).toThrow();
  });

  it("writeClipboardText 支持原生失败回退、textarea 保留 CRLF 与焦点恢复", async () => {
    const origClip = navigator.clipboard;
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    try {
      expect(await writeClipboardText("hi", async () => false)).toBe(true);
      expect(writeText).toHaveBeenCalledWith("hi");
    } finally {
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: origClip });
    }

    Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    const input = document.createElement("input");
    document.body.appendChild(input);
    input.focus();

    let copied = "";
    const origExec = document.execCommand;
    document.execCommand = vi.fn(() => {
      const ev = new Event("copy", { bubbles: true, cancelable: true }) as ClipboardEvent;
      Object.defineProperty(ev, "clipboardData", {
        value: {
          setData: (_t: string, v: string) => {
            copied = v;
          },
        },
      });
      document.dispatchEvent(ev);
      return true;
    });
    try {
      expect(await writeClipboardText("a\r\nb\rc")).toBe(true);
      expect(copied).toBe("a\r\nb\rc");
      expect(document.activeElement).toBe(input);
    } finally {
      document.execCommand = origExec;
      input.remove();
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: origClip });
    }
  });

  it("runWithConcurrency 防护 NaN 并发度且在 shouldContinue 抛错时不 reject", async () => {
    const visited: number[] = [];
    await runWithConcurrency([1, 2, 3], Number.NaN, async (item) => {
      visited.push(item);
    });
    expect(visited).toEqual([1, 2, 3]);

    await expect(
      runWithConcurrency(
        [1, 2, 3],
        2,
        async () => undefined,
        () => {
          throw new Error("boom");
        },
      ),
    ).resolves.toBeUndefined();
  });
});

describe("format 时间、数值、SemVer、URL、路径与 UTF-16 边界", () => {
  it("时间/时长/relCompact 与跨午夜自然日边界精确且防 NaN 与 32 位定时溢出", () => {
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
    expect(idleCountdownText("idle", 1000, 2000, 1e308)).toBe("闲置 1 秒");

    expect(clock(Number.NaN)).toBe("—");
    expect(clock(Number.MAX_SAFE_INTEGER)).toBe("—");
    expect(fullTime(Number.NaN)).toBe("—");
    const year50 = new Date(0);
    year50.setFullYear(50, 0, 2);
    expect(fullTime(year50.getTime())).toMatch(/^0050-/);
    expect(dayLabel(Number.NaN, Date.now())).toBe("—");
    expect(nextDayLabelDelayMs(Number.NaN, Date.now())).toBeNull();
    expect(nextDayLabelDelayMs(Date.now(), Number.MAX_SAFE_INTEGER)).toBeNull();
    expect(formatResetIn(1_000, 5_000)).toBeNull();
    expect(formatResetIn(Number.MAX_SAFE_INTEGER, 1000)).toBeNull();
    expect(formatResetIn(Date.now() + 120_000, Number.NaN)).toBeNull();

    const now = 10_000_000_000;
    expect(relCompact(Number.MAX_SAFE_INTEGER, 0)).toBe("—");
    expect(relCompact(now + 5_000, now)).toBe("<1m");
    expect(relCompact(now - 59_000, now)).toBe("<1m");
    expect(relCompact(now - 60_000, now)).toBe("1m");
    expect(relCompact(now - 59 * 60_000, now)).toBe("59m");
    expect(relCompact(now - 3_600_000, now)).toBe("1h");
    expect(relCompact(now - 23 * 3_600_000, now)).toBe("23h");
    expect(relCompact(now - 86_400_000, now)).toBe("1d");
    expect(relCompact(now - 29 * 86_400_000, now)).toBe("29d");
    expect(relCompact(now - 30 * 86_400_000, now)).toBe("1mo");
    expect(relCompact(now - 95 * 86_400_000, now)).toBe("3mo");

    expect(nextRelCompactDelayMs(now - 10_000, now)).toBe(50_050);
    expect(nextRelCompactDelayMs(now - 90_000, now)).toBe(30_050);
    expect(nextRelCompactDelayMs(now - 30 * 86_400_000, now)).toBeLessThanOrEqual(2_147_483_647);
    expect(nextRelCompactDelayMs(Number.NaN, now)).toBeNull();
    expect(nextRelCompactDelayMs(now, Number.POSITIVE_INFINITY)).toBeNull();
    expect(nextRelAgoDelayMs(Number.NaN, now)).toBeNull();
    expect(nextRelCompactDelayMs(now + 5_000, now)).toBe(65_050);
    expect(nextRelAgoDelayMs(now + 5_000, now)).toBe(50_050);

    const base = new Date(2026, 5, 10, 12, 0, 0).getTime();
    expect(relAgo(base, base + 3_569_000)).toBe("59 分钟前");
    expect(relAgo(base, base + 3_570_000)).toBe("1 小时前");
    const delayAt5930 = nextRelAgoDelayMs(base, base + 3_570_000);
    expect(delayAt5930).not.toBeNull();
    expect(relAgo(base, base + 3_570_000 + delayAt5930!)).toBe("2 小时前");

    // 26 小时前但跨 2 个自然日午夜不得误标「昨天」；同一天不跨 2 个午夜不得标「2 天前」
    const twoCalDaysAgo = new Date(2026, 5, 8, 23, 0, 0).getTime();
    const afterMidnight = new Date(2026, 5, 10, 1, 0, 0).getTime();
    expect(relAgo(twoCalDaysAgo, afterMidnight)).toBe("2 天前");
    expect(relShort(twoCalDaysAgo, afterMidnight)).toBe("2 天");
    expect(relAgo(Date.UTC(2026, 0, 1, 0, 10), Date.UTC(2026, 0, 1, 0, 10) + 89_400_000)).not.toBe(
      "2 天前",
    );
    expect(
      relShort(Date.UTC(2026, 0, 1, 0, 10), Date.UTC(2026, 0, 1, 0, 10) + 89_400_000),
    ).not.toBe("2 天");
    expect(relAgo(Number.NaN, afterMidnight)).toBe("—");
    expect(relShort(Number.MAX_SAFE_INTEGER, afterMidnight)).toBe("—");
  });

  it("SemVer 预发布与大数比较、数值进位、URL/路径安全校验、标签展示与 sliceUtf16Safe", () => {
    expect(compareSemver("0.9.0", "0.9.0-rc.1")).toBeGreaterThan(0);
    expect(compareSemver("0.9.0-rc.1", "0.9.0")).toBeLessThan(0);
    expect(compareSemver("0.9.0-rc.2", "0.9.0-rc.10")).toBeLessThan(0);
    expect(compareSemver("0.9.0-alpha.1", "0.9.0-alpha.beta")).toBeLessThan(0);
    expect(compareSemver("0.9.0+build.1", "0.9.0+build.2")).toBe(0);
    expect(compareSemver("1.0.0-9007199254740993", "1.0.0-9007199254740992")).toBe(1);
    for (const bad of ["1.0.0-", "vv1.0.0", "1.2abc.0", "1.-2.0"]) {
      expect(Number.isNaN(compareSemver(bad, "1.0.0"))).toBe(true);
    }

    expect(tokens(Number.NaN)).toBe("0");
    expect(tokens(-10)).toBe("0");
    expect(tokens(999_949)).toBe("999.9k");
    expect(tokens(999_950)).toBe("1M");
    expect(tokens(1_250_000)).toBe("1.25M");
    expect(tokens(1e22)).toBe("≥1P");

    expect(limit(Number.NaN)).toBe("0");
    expect(limit(0)).toBe("0");
    expect(limit(500)).toBe("500");
    expect(limit(999.6)).toBe("1k");
    expect(limit(999_500)).toBe("1M");

    expect(formatBytes(Number.NaN)).toBe("0 B");
    expect(formatBytes(-1)).toBe("0 B");
    expect(formatBytes(1023.6)).toBe("1.0 KB");
    expect(formatBytes(1024 * 1024 - 1)).toBe("1.0 MB");

    expect(memorySize(Number.NaN)).toBe("—");
    expect(memorySize(1023.6 * 1024)).toBe("1 MB");
    expect(memorySize(1023.6 * 1024 * 1024)).toBe("1.0 GB");

    expect(formatTokRate(Number.NaN, false)).toBe("0.0t/s");
    expect(formatTokRate(9.96, false)).toBe("10t/s");
    expect(formatCacheSummary(Number.NaN, -5)).toBeNull();
    expect(formatCacheSummary(0.4, 0.4, "long")).toBeNull();
    expect(formatCacheSummary(Number.NaN, 1200)).toBe("写 1.2k");
    expect(formatFileMention("a.ts", Number.NaN, 5)).toBe("@a.ts");
    expect(formatFileMention("a.ts", 0.5)).toBe("@a.ts");
    expect(version("   ")).toBe("未知版本");
    expect(version("v1.2.3-beta.1")).toBe("v1.2.3-beta.1");
    expect(version("V2")).toBe("v2");
    expect(version("unknown")).toBe("unknown");
    expect(modelLabel([], "demo", "high", false, false, "   ")).toBe("demo · high");
    expect(describeModel([], "demo · 256K · high · Thinking · Fast")).toBe(
      "demo · 256K · high · Thinking · Fast",
    );
    expect(titleOf({ title: "   " })).toBe("新会话");

    // URL 规范化与安全校验
    expect(normalizeRelayUrl("wss://user:p@ss@relay.example.com/ws/?token=abc#frag")).toBe(
      "wss://relay.example.com/ws",
    );
    expect(normalizeRelayUrl("wss://relay.example.com/@org/ws/")).toBe(
      "wss://relay.example.com/@org/ws",
    );
    expect(normalizeRelayUrl("wss://user:secret@relay.example.com\\@evil.com/ws")).toBe("");
    expect(normalizeRelayUrl("WSS://relay.example.com:8443/ws/")).toBe(
      "wss://relay.example.com:8443/ws",
    );
    expect(normalizeRelayUrl("https://relay.example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com:0/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com:65536/ws")).toBe("");
    expect(normalizeRelayUrl("wss://[invalid]/ws")).toBe("");
    expect(normalizeRelayUrl("wss://.relay.example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay..example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com./ws")).toBe("wss://relay.example.com./ws");
    expect(normalizeRelayUrl("wss://relay.example.com\\path/ws")).toBe("");
    expect(normalizeRelayUrl("wss://中文.example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://bad!host/ws")).toBe("");
    expect(normalizeRelayUrl("wss://bad^host/ws")).toBe("");
    expect(normalizeRelayUrl("wss://bad`host/ws")).toBe("");
    expect(normalizeRelayUrl("wss://bad{host}/ws")).toBe("");
    expect(normalizeRelayUrl("wss://bad%20host/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com/bad path")).toBe("");
    expect(normalizeRelayUrl("ws://relay.example.com/ws")).toBe("");
    expect(normalizeRelayUrl("ws://localhost./ws")).toBe("");
    expect(normalizeRelayUrl("ws://127.0.0.1./ws")).toBe("");
    expect(normalizeRelayUrl("wss://localhost./ws")).toBe("wss://localhost./ws");
    expect(normalizeRelayUrl("wss://relay.example.com/中文")).toBe("");
    expect(normalizeRelayUrl("ws://127.0.0.1:0080/ws/")).toBe("ws://127.0.0.1/ws");
    expect(normalizeRelayUrl("wss://relay.example.com:08443/ws")).toBe(
      "wss://relay.example.com:8443/ws",
    );
    expect(normalizeRelayUrl("\u00a0wss://relay.example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com/ws\u3000")).toBe("");
    expect(normalizeRelayUrl("wss://relay example.com/ws")).toBe("");
    expect(normalizeRelayUrl("wss://///")).toBe("");
    expect(normalizeRelayUrl("wss://user:pass@/ws")).toBe("");
    expect(normalizeRelayUrl("wss://   /ws")).toBe("");
    expect(normalizeRelayUrl("wss://user:pass@:443/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com:/ws")).toBe("");
    expect(normalizeRelayUrl("wss://[::1]:/ws")).toBe("");
    expect(normalizeRelayUrl("wss://relay.example.com\u200b/ws")).toBe("");
    expect(normalizeRelayUrl("wss://[::1]:443/ws/")).toBe("wss://[::1]/ws");
    expect(parseSafeHttpUrl(" \n https://example.com/a \r\t ")?.href).toBe("https://example.com/a");
    expect(parseSafeHttpUrl("https://example.com/\u000b")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\ufeff")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\u2061")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\u2064")).toBeNull();
    for (const badUrl of [
      "https://../",
      "https://.../",
      "https://.example.com/",
      "https://:@example.com/",
      "https://example.com../a",
      "https://example.com:0/a",
      "https://example.com:",
      "https://[::1]:/a",
      "https://example.com/\na",
      "https://example.com/\u0085",
      "https://example.com/\u202e",
      "https://\\@evil.com",
      "https:///@evil.com",
      "https:evil.com",
      "https:/evil.com",
      "https:\\@evil.com",
      "https:@evil.com",
      "https://example.com/\u00ad",
      "https://example.com/\u061c",
      "https://example.com/\u200b",
      "https://example.com/\u200c",
      "https://example.com/\u200d",
      "https://example.com/\u2028",
      "https://example.com/\u2029",
      "https://example.com/\u2060",
      "https://example.com/\ufeff",
    ]) {
      expect(parseSafeHttpUrl(badUrl)).toBeNull();
    }
    expect(
      formatFileMention("a\u00ad\u061c\u200b\u200c\u200d\u2028\u2029\u2060\u2061\u2064\ufeffb.ts"),
    ).toBe("@ab.ts");
    expect(parseSafeHttpUrl("https://example.com./")?.hostname).toBe("example.com.");
    expect(parseSafeHttpUrl("https://example.com/ok")?.hostname).toBe("example.com");

    // 路径规范化与根目录
    expect(homePath("c:\\users\\alice\\repo")).toBe("~/repo");
    expect(homePath("/Users/alice/code")).toBe("~/code");
    expect(homePath("/Users/../etc/passwd")).toBe("/Users/../etc/passwd");
    expect(homePath("C:\\Users\\..\\Windows\\System32")).toBe("C:/Users/../Windows/System32");
    expect(tailPath("/a/b/c/d/", 2)).toBe("…/c/d");
    expect(tailPath("/a/b/c", 0)).toBe("…/c");
    expect(tailPath("C:\\", 2)).toBe("C:/");
    expect(tailPath("//host/share/a/b/c", 2)).toBe("…/b/c");
    expect(tailPath("/a//b///c", Number.POSITIVE_INFINITY)).toBe("/a/b/c");
    expect(baseName("///")).toBe("/");
    expect(baseName("C:\\")).toBe("C:\\");

    // sliceUtf16Safe 不劈断 Emoji 代理对
    const emojis = "😀😀😀";
    expect(sliceUtf16Safe(emojis, 1)).toBe("");
    expect(sliceUtf16Safe(emojis, 3)).toBe("😀");
    expect(sliceUtf16Safe(emojis, 4)).toBe("😀😀");
    expect(sliceUtf16Safe(`a${emojis}`, 2)).toBe("a");
    expect(sliceUtf16Safe(`a${emojis}`, 3)).toBe("a😀");

    const origMm = window.matchMedia;
    window.matchMedia = (() => undefined) as unknown as typeof window.matchMedia;
    try {
      expect(isNarrowViewport()).toBe(false);
    } finally {
      window.matchMedia = origMm;
    }
  });
});

describe("linkRouter 与 errors 归一化回归", () => {
  it("safeDecode 保留字面 %、Windows 盘符大小写归一、锚点与中文文件名解析，并复检 HTML 本地链接协议", () => {
    resetMeshState({
      hubId: "h1",
      sessions: [testSession({ id: "s1", cwd: "C:\\repo" })],
      activeId: "s1",
    });
    expect(resolveWorkspaceImageRef("%E8%BF%9B%E5%BA%A6%20100%.png")).toBe("进度 100%.png");

    handleMarkdownLink("s1", "file:///c:/repo/src/app.ts:12");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "src/app.ts",
      line: 12,
    });

    handleMarkdownLink("s1", "README.md:42#overview");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({ path: "README.md", line: 42 });

    handleMarkdownLink("s1", "src/app.ts:10:5-20:8");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      path: "src/app.ts",
      line: 10,
      endLine: 20,
    });

    handleMarkdownLink("s1", "中文文档.md:10");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({ path: "中文文档.md", line: 10 });

    expect(openHtmlPreviewLocalLink("s1", "javascript%3Aalert(1)", "docs/index.html")).toBe(false);
    expect(openHtmlPreviewLocalLink("s1", "%20https://evil.example", "docs/index.html")).toBe(
      false,
    );
    expect(openHtmlPreviewLocalLink("s1", "sub/page.html", "docs/index.html")).toBe(true);
  });

  it("toError 保留未知错误码 detail 且不因无原型对象抛错", () => {
    const nullProto = Object.create(null) as Record<string, unknown>;
    nullProto.detail = "null proto boom";
    expect(toError({ code: "invalid_input", detail: null })).toEqual({
      code: "invalid_input",
      detail: "",
    });
    expect(toError({})).toEqual({ code: "unknown", detail: "" });
    expect(unexpected(null).code).toBe("unknown");
    expect(toError(nullProto)).toEqual({ code: "unknown", detail: "null proto boom" });
    expect(toError({ code: "future_code", detail: "新错误详情" })).toEqual({
      code: "unknown",
      detail: "新错误详情 (future_code)",
    });
    expect(errorText({ code: "future_code", detail: "x" })).toBeTruthy();
  });
});

describe("updater 状态机与桥接契约回归", () => {
  afterEach(() => {
    stopUpdater();
    vi.restoreAllMocks();
  });

  it("getUpdateConfig 失败不偷偷自动检查；迟到 check 不覆盖 downloading，ready 清除 dismissedVersion", async () => {
    const autoCheckSpy = vi.fn(async (): Promise<UpdateState> => ({
      status: "up_to_date",
      current: "0.7.0",
    }));
    await initUpdater(
      createTestBridge({
        capabilities: { canAutoUpdate: true },
        getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
        getUpdateConfig: async () => Promise.reject(new Error("config read failed")),
        checkUpdate: autoCheckSpy,
      }).bridge,
    );
    expect(autoCheckSpy).not.toHaveBeenCalled();
    expect(useUpdater.getState().state.status).toBe("idle");

    const [checkGate, installGate] = [
      deferred<{ status: "up_to_date"; current: string }>(),
      deferred<void>(),
    ];
    await initUpdater(
      createTestBridge({
        capabilities: { canAutoUpdate: true },
        getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
        getUpdateState: async () => ({ status: "idle", current: "0.8.50" }),
        checkUpdate: () => checkGate.promise,
        installUpdate: () => installGate.promise,
      }).bridge,
    );
    const checking = checkForUpdates();
    onUpdateEvent({ status: "downloading", current: "0.8.50", version: "0.8.51", percent: 10 });
    const installing = installUpdate();
    checkGate.resolve({ status: "up_to_date", current: "0.8.50" });
    await checking;
    expect(useUpdater.getState().state.status).toBe("downloading");
    installGate.resolve();
    await installing;

    useUpdater.setState({ dismissedVersion: "0.8.51" });
    onUpdateEvent({ status: "ready", current: "0.8.50", version: "0.8.51", notes: null });
    expect(useUpdater.getState().dismissedVersion).toBeNull();
  });
});
