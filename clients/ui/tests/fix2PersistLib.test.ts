import { describe, expect, it, vi } from "vitest";
import { base64ToBytes, isCanonicalBase64 } from "../src/lib/bytes";
import { writeClipboardText } from "../src/lib/clipboard";
import { runWithConcurrency } from "../src/lib/concurrency";
import {
  baseName,
  compareSemver,
  describeModel,
  formatBytes,
  formatCacheSummary,
  formatFileMention,
  formatResetIn,
  fullTime,
  homePath,
  idleCountdownText,
  isNarrowViewport,
  limit,
  memorySize,
  modelLabel,
  normalizeRelayUrl,
  parseSafeHttpUrl,
  relAgo,
  relShort,
  tailPath,
  titleOf,
  tokens,
  version,
} from "../src/lib/format";
import { parseSystemWakeMessage } from "../src/lib/systemMessage";

describe("systemMessage ReDoS & fence hardening", () => {
  it("V50-530: 超长重复 task_id 文本保持线性耗时不发生 ReDoS", () => {
    const evil = `[后台任务完成] 「${"x（task_id: ".repeat(500)}」`;
    const start = performance.now();
    expect(parseSystemWakeMessage(evil)).toBeNull();
    expect(performance.now() - start).toBeLessThan(50);
  });

  it("V50-542: 兼容带语言围栏与多余空行、保留未闭合围栏并拒绝跨行 task_id", () => {
    const withLang =
      "[后台任务完成] 「Build」（task_id: t1），状态：成功（退出码 0），耗时 2s。\n\n最近输出：\n\n```sh\nok line\n```";
    const parsed = parseSystemWakeMessage(withLang);
    expect(parsed?.detail).toBe("ok line");

    const unclosed =
      "[后台任务完成] 「Build」（task_id: t1），状态：成功（退出码 0），耗时 2s。\n最近输出：\n```\nhello\nworld```";
    expect(parseSystemWakeMessage(unclosed)?.detail).toBe("hello\nworld```");

    const injected = "[定时唤醒] 「T」（task_id: a\nb）已到点：\nhi";
    expect(parseSystemWakeMessage(injected)).toBeNull();
  });
});

describe("bytes, clipboard, concurrency", () => {
  it("V50-533: 严格校验 RFC 4648 §3.5 规范 Base64 填充低位归零", () => {
    expect(isCanonicalBase64("AQ==")).toBe(true);
    expect(isCanonicalBase64("Zg==")).toBe(true);
    expect(isCanonicalBase64("AB==")).toBe(false);
    expect(isCanonicalBase64("Zh==")).toBe(false);
    expect(isCanonicalBase64("AAB=")).toBe(false);
    expect(() => base64ToBytes("AB==")).toThrow();
  });

  it("V50-534: textarea 回退保留 CRLF、恢复焦点且防已脱离节点抛错", async () => {
    const origClip = navigator.clipboard;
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

  it("V50-535: shouldContinue 抛错时 runWithConcurrency 不 reject", async () => {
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

describe("format hardening", () => {
  it("V50-531: normalizeRelayUrl 将反斜杠视为 authority 终止符并拒空 authority", () => {
    expect(normalizeRelayUrl("wss://user:secret@relay.example.com\\@evil.com/ws")).toBe(
      "wss://relay.example.com\\@evil.com/ws",
    );
    expect(normalizeRelayUrl("wss://///")).toBe("");
  });

  it("V50-532 & V50-980: parseSafeHttpUrl 拒绝空凭证、尾双点、控制符与 BiDi 符", () => {
    expect(parseSafeHttpUrl("https://:@example.com/")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com../a")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\n")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\u0085")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/\u202e")).toBeNull();
    expect(parseSafeHttpUrl("https://example.com/ok")?.hostname).toBe("example.com");
  });

  it("V50-523 & V50-536 & V50-548: 时间与日期边界", () => {
    expect(formatResetIn(1_000, 5_000)).toBeNull();
    expect(formatResetIn(Number.MAX_SAFE_INTEGER, 1000)).toBeNull();
    expect(relAgo(Date.UTC(2026, 0, 1, 0, 10), Date.UTC(2026, 0, 1, 0, 10) + 89_400_000)).not.toBe(
      "2 天前",
    );
    expect(
      relShort(Date.UTC(2026, 0, 1, 0, 10), Date.UTC(2026, 0, 1, 0, 10) + 89_400_000),
    ).not.toBe("2 天");
    const year50 = new Date(0);
    year50.setFullYear(50, 0, 2);
    expect(fullTime(year50.getTime())).toMatch(/^0050-/);
  });

  it("V50-537: compareSemver 精确比较大数预发布并拒绝畸形版本", () => {
    expect(compareSemver("1.0.0-9007199254740993", "1.0.0-9007199254740992")).toBe(1);
    expect(Number.isNaN(compareSemver("1.0.0-", "1.0.0"))).toBe(true);
    expect(Number.isNaN(compareSemver("vv1.0.0", "1.0.0"))).toBe(true);
    expect(Number.isNaN(compareSemver("1.2abc.0", "1.0.0"))).toBe(true);
    expect(Number.isNaN(compareSemver("1.-2.0", "1.0.0"))).toBe(true);
  });

  it("V50-538 & V50-539 & V50-547 & V50-977: 路径规范化与根目录", () => {
    expect(homePath("/Users/../etc/passwd")).toBe("/Users/../etc/passwd");
    expect(homePath("C:\\Users\\..\\Windows\\System32")).toBe("C:/Users/../Windows/System32");
    expect(homePath("/Users/alice/code")).toBe("~/code");
    expect(tailPath("//host/share/a/b/c", 2)).toBe("…/b/c");
    expect(tailPath("/a//b///c", Number.POSITIVE_INFINITY)).toBe("/a/b/c");
    expect(baseName("///")).toBe("/");
    expect(baseName("C:\\")).toBe("C:\\");
  });

  it("V50-540 & V50-541 & V50-543 & V50-544 & V50-545 & V50-546 & V50-549 & V50-868", () => {
    expect(formatBytes(1023.6)).toBe("1.0 KB");
    expect(memorySize(1023.6 * 1024)).toBe("1 MB");
    expect(limit(999.6)).toBe("1k");
    expect(tokens(1e22)).toBe("≥1P");
    expect(formatFileMention("a.ts", 0.5)).toBe("@a.ts");
    expect(idleCountdownText("idle", 1000, 2000, 1e308)).toBe("闲置 1 秒");
    expect(formatCacheSummary(0.4, 0.4, "long")).toBeNull();
    expect(version("v1.2.3-beta.1")).toBe("v1.2.3-beta.1");
    expect(version("V2")).toBe("v2");
    expect(version("unknown")).toBe("unknown");
    expect(modelLabel([], "demo", "high", false, false, "   ")).toBe("demo · high");
    expect(describeModel([], "demo · 256K · high · Thinking · Fast")).toBe(
      "demo · 256K · high · Thinking · Fast",
    );
    expect(titleOf({ title: "   " })).toBe("新会话");
    const origMm = window.matchMedia;
    window.matchMedia = (() => undefined) as unknown as typeof window.matchMedia;
    try {
      expect(isNarrowViewport()).toBe(false);
    } finally {
      window.matchMedia = origMm;
    }
  });
});
