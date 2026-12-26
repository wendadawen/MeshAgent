// bridge/、linkRouter、ConnBanner、tokens 与剩余 state/ 模块回归测试。

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  copyAndroidText,
  createAndroidKeepAliveTracker,
  getAndroidDeviceModel,
  registerAndroidBackHandler,
  saveAndroidFile,
  type AndroidWebMessageBridge,
  type AndroidWebMessageEvent,
} from "../src/bridge/androidNative";
import { createMockBridge } from "../src/bridge/mock";
import { createMockHub, mockHistoryPage } from "../src/bridge/mockHub";
import { createAlertBatcher } from "../src/state/alertBatch";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { errorText, toError } from "../src/state/errors";
import {
  applyHubSettingsReply,
  claimSyncSeq,
  hydrateHubOffline,
  nextSyncSeq,
} from "../src/state/hubSync";
import {
  handleMarkdownLink,
  openHtmlPreviewLocalLink,
  resolveWorkspaceImageRef,
} from "../src/state/linkRouter";
import {
  addPendingSend,
  computePendingImageDigest,
  consumePendingSend,
  hasPendingSends,
  removePendingSend,
  schedulePendingSendCleanup,
  clearAllPendingSends,
} from "../src/state/pendingSends";
import {
  clearNotificationTarget,
  hasPendingNotification,
  receiveNotificationClick,
  resetNotificationTarget,
  resolveBootstrapNotification,
} from "../src/state/notificationTarget";
import { dismissToast, toast, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { appendStream, reconcilePending, rollbackTurn } from "../src/state/timelineHelpers";
import { testConnectedState } from "./fixtures/bridge";
import { testEnvelope, testSession, testTurnFinished } from "./fixtures/domain";

type BridgeWin = Window & {
  MeshAndroidBridge?: AndroidWebMessageBridge;
  __meshHandleBack?: () => boolean;
};

function createFakeAndroidBridge(
  onCall: (req: { id: number; method: string; args: Record<string, unknown> }) => unknown,
  opts: { throwOnRemove?: boolean } = {},
) {
  const listeners = new Set<(event: AndroidWebMessageEvent) => void>();
  const notices: Array<{ method: string; args: Record<string, unknown> }> = [];
  const bridge: AndroidWebMessageBridge = {
    postMessage(raw: string) {
      const req = JSON.parse(raw) as { id: number; method: string; args: Record<string, unknown> };
      if (req.id === 0) {
        notices.push({ method: req.method, args: req.args });
        return;
      }
      const res = onCall(req);
      if (res === undefined) return;
      queueMicrotask(() => {
        const event: AndroidWebMessageEvent = {
          data: JSON.stringify({ id: req.id, ...(res as Record<string, unknown>) }),
        };
        for (const fn of [...listeners]) fn(event);
      });
    },
    addEventListener(_type, fn) {
      listeners.add(fn);
    },
    removeEventListener(_type, fn) {
      if (opts.throwOnRemove) throw new Error("remove failed");
      listeners.delete(fn);
    },
  };
  return { bridge, notices, listeners };
}

beforeEach(() => {
  vi.useFakeTimers();
  clearAllPendingSends();
  resetNotificationTarget();
  useMesh.setState({
    hubId: "h1",
    hubs: [
      {
        hubId: "h1",
        name: "H1",
        lanUrls: ["ws://127.0.0.1:1/ws"],
        relayUrl: null,
        networkMode: "auto",
      },
      {
        hubId: "h2",
        name: "H2",
        lanUrls: ["ws://127.0.0.1:2/ws"],
        relayUrl: null,
        networkMode: "auto",
      },
    ],
    connection: testConnectedState("h1", "H1"),
    sessions: [testSession({ id: "s1", cwd: "C:\\repo" })],
    activeId: "s1",
    mode: "chat",
    settingsPage: null,
    narrowView: "chat",
    dialog: null,
    lightbox: null,
    fileOpenRequest: null,
    timelines: {},
    toasts: [],
  });
});

afterEach(() => {
  delete (window as BridgeWin).MeshAndroidBridge;
  delete (window as BridgeWin).__meshHandleBack;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("androidNative 与 mock 桥修复", () => {
  it("BUG-139/439/705: registerAndroidBackHandler 栈式维护并在旧处理器注销时保留新处理器", () => {
    const win = window as BridgeWin;
    const h1 = vi.fn(() => true);
    const h2 = vi.fn(() => true);
    const off1 = registerAndroidBackHandler(h1);
    const off2 = registerAndroidBackHandler(h2);

    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h2).toHaveBeenCalledTimes(1);
    expect(h1).not.toHaveBeenCalled();

    off1();
    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h2).toHaveBeenCalledTimes(2);

    off2();
    expect(win.__meshHandleBack).toBeUndefined();
  });

  it("BUG-139/705: 注销栈顶处理器后自动恢复前序处理器", () => {
    const win = window as BridgeWin;
    const h1 = vi.fn(() => true);
    const h2 = vi.fn(() => true);
    const off1 = registerAndroidBackHandler(h1);
    const off2 = registerAndroidBackHandler(h2);
    off2();
    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h1).toHaveBeenCalledTimes(1);
    off1();
  });

  it("BUG-140/439/719: saveAndroidFile 拒收空 token 与非字符串分片回包", async () => {
    const win = window as BridgeWin;
    const { bridge: emptyTokenBridge } = createFakeAndroidBridge((req) => {
      if (req.method === "beginSaveFile") return { ok: true, value: "ok:" };
      return { ok: true, value: "" };
    });
    win.MeshAndroidBridge = emptyTokenBridge;
    await expect(
      saveAndroidFile({
        fileName: "a.txt",
        mimeType: "text/plain",
        chunks: (async function* () {
          yield "YQ==";
        })(),
      }),
    ).rejects.toMatchObject({ localHost: true });

    const { bridge: badChunkBridge, notices } = createFakeAndroidBridge((req) => {
      if (req.method === "beginSaveFile") return { ok: true, value: "ok:tok-1" };
      if (req.method === "writeSaveFileChunk") return { ok: true, value: null };
      return { ok: true, value: "ok:a.txt" };
    });
    win.MeshAndroidBridge = badChunkBridge;
    await expect(
      saveAndroidFile({
        fileName: "a.txt",
        mimeType: "text/plain",
        chunks: (async function* () {
          yield "YQ==";
        })(),
      }),
    ).rejects.toMatchObject({ localHost: true });
    expect(notices.some((n) => n.method === "abortSaveFile")).toBe(true);
  });

  it("BUG-217: createAndroidKeepAliveTracker 仅在发送成功后写入 lastNotice", () => {
    const win = window as BridgeWin;
    let failFirst = true;
    const notices: string[] = [];
    win.MeshAndroidBridge = {
      postMessage(raw: string) {
        const req = JSON.parse(raw) as { method: string };
        if (failFirst) {
          failFirst = false;
          throw new Error("channel busy");
        }
        notices.push(req.method);
      },
    };
    const tracker = createAndroidKeepAliveTracker();
    tracker.onState("h1", testConnectedState("h1", "主机A"));
    expect(notices).toEqual([]);
    tracker.onState("h1", testConnectedState("h1", "主机A"));
    expect(notices).toEqual(["startKeepAlive"]);
  });

  it("BUG-436/438/708: detachCurrentBridge 容错 removeEventListener，切桥失效设备型号缓存，copyAndroidText 失败返回 null", async () => {
    const win = window as BridgeWin;
    const { bridge: b1 } = createFakeAndroidBridge(
      (req) =>
        req.method === "deviceModel"
          ? { ok: true, value: "Model-A" }
          : { ok: false, error: "fail" },
      { throwOnRemove: true },
    );
    win.MeshAndroidBridge = b1;
    await expect(getAndroidDeviceModel()).resolves.toBe("Model-A");
    await expect(copyAndroidText("x")).resolves.toBeNull();

    const { bridge: b2 } = createFakeAndroidBridge((req) =>
      req.method === "deviceModel" ? { ok: true, value: "Model-B" } : { ok: true, value: true },
    );
    win.MeshAndroidBridge = b2;
    await expect(getAndroidDeviceModel()).resolves.toBe("Model-B");
  });

  it("BUG-715/716/717: mock 桥隔离监听器异常、校验 networkMode/relayUrl、处理 limit<=0", async () => {
    const onChange = vi.fn();
    const hub = createMockHub(onChange);
    hub.pairHub("ma1-test");
    expect(() => hub.updateHubNetwork("mock-hub", { relayUrl: "javascript:alert(1)" })).toThrow();
    hub.updateHubNetwork("mock-hub", { networkMode: "relay_only" });
    expect(onChange).toHaveBeenCalledTimes(1);

    expect(
      mockHistoryPage([testEnvelope(1, "s1", { type: "text_delta", text: "a" })], "s1", null, 0),
    ).toEqual({
      events: [],
      has_more: false,
    });

    const mock = createMockBridge();
    await mock.connect("mock-hub");
    const calls: string[] = [];
    const off1 = mock.subscribe(() => {
      calls.push("bad");
      mock.subscribe(() => calls.push("late"));
      throw new Error("boom");
    });
    const off2 = mock.subscribe(() => calls.push("ok"));
    await mock.disconnect("mock-hub");
    expect(calls).toEqual(["bad", "ok"]);
    off1();
    off2();
  });
});

describe("linkRouter、errors、back 与 tokens 修复", () => {
  it("BUG-016: safeDecode 保留字面 % 并解码中文/空格编码", () => {
    expect(resolveWorkspaceImageRef("%E8%BF%9B%E5%BA%A6%20100%.png")).toBe("进度 100%.png");
  });

  it("BUG-017: Windows 盘符大小写不一致时仍归一为工作区相对路径", () => {
    handleMarkdownLink("s1", "file:///c:/repo/src/app.ts:12");
    expect(useMesh.getState().fileOpenRequest).toMatchObject({
      sessionId: "s1",
      path: "src/app.ts",
      line: 12,
    });
  });

  it("BUG-018/027: README.md:42#overview 与 line:col-endLine:endCol / 中文文件名正确解析", () => {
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
  });

  it("BUG-019: openHtmlPreviewLocalLink 解码后复检协议前缀", () => {
    expect(openHtmlPreviewLocalLink("s1", "javascript%3Aalert(1)", "docs/index.html")).toBe(false);
    expect(openHtmlPreviewLocalLink("s1", "%20https://evil.example", "docs/index.html")).toBe(
      false,
    );
    expect(openHtmlPreviewLocalLink("s1", "sub/page.html", "docs/index.html")).toBe(true);
  });

  it("BUG-447/513/709: toError 保留未知错误码 detail 且不因无原型对象抛错", () => {
    const nullProto = Object.create(null) as Record<string, unknown>;
    nullProto.detail = "null proto boom";
    expect(toError(nullProto)).toEqual({ code: "unknown", detail: "null proto boom" });
    expect(toError({ code: "future_code", detail: "新错误详情" })).toEqual({
      code: "unknown",
      detail: "新错误详情 (future_code)",
    });
    expect(errorText({ code: "future_code", detail: "x" })).toBeTruthy();
  });

  it("BUG-099: 背景 Select 浮层叠加前景模态 Dialog 时优先关闭前景 Dialog", () => {
    document.body.innerHTML = `<div data-ss-pop></div><div role="dialog" aria-modal="true"></div>`;
    const closeModal = vi.fn(() => true);
    const off = registerBackHandler(closeModal, BACK_PRIORITY.modal);
    expect(dispatchBack()).toBe(true);
    expect(closeModal).toHaveBeenCalledTimes(1);
    off();
    document.body.innerHTML = "";
  });

  it("BUG-524/869: tokens.css 亮暗主题对比度令牌已达 WCAG AA", () => {
    const css = readFileSync(resolve(__dirname, "../src/styles/tokens.css"), "utf8");
    expect(css).toContain("--color-text-4: #626268;");
    expect(css).toContain("--color-text-4: #94949a;");
    expect(css).toContain("--color-ok-fg: #116631;");
    expect(css).toContain("--syn-comment: #5c6270;");
    expect(css).toContain("--syn-type: #016895;");
  });
});

describe("timeline、pendingSends、store、alertBatch、notificationTarget 与 hubSync 修复", () => {
  it("BUG-469: 空页或全重叠页强制收口 hasMore 防止无限分页", () => {
    const cur = foldEvents([
      testEnvelope(10, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
    ]);
    const res = prependOlderEvents([], true, { ...cur, hasMore: true });
    expect(res.hasMore).toBe(false);
    expect(res.firstSeq).toBe(10);
  });

  it("BUG-470: 空 text_delta 不新建空 Part，不阻断跨通道 thinking 回滚", () => {
    const t0 = appendStream([], "think", "草稿思考", 1, 100);
    const t1 = appendStream(t0.parts, "text", "", 2, 110);
    expect(t1.parts).toHaveLength(1);
    const rolled = rollbackTurn(
      {
        ...EMPTY_TIMELINE.entries[0],
        kind: "turn",
        key: "t1",
        ts: 100,
        parts: t1.parts,
        state: "live",
        error: null,
        finishedAt: null,
        durationMs: 0,
        waitMs: 0,
        provider: null,
        model: null,
        usage: null,
        retry: null,
        compactFrom: null,
        genMs: 0,
        genEstTokens: 0,
        lastStreamAt: null,
        streamSamples: [],
      },
      "think",
      4,
    );
    expect(rolled.parts).toHaveLength(0);
  });

  it("BUG-471/473/712: 错配 turn_finished 不误杀活跃回合、compact note 防双算、乱序与 NaN seq 安全处理", () => {
    const tl = foldEvents([
      testEnvelope(Number.NaN, "s1", { type: "text_delta", text: "bad" }),
      testEnvelope(3, "s1", { type: "text_delta", text: "hi" }),
      testEnvelope(1, "s1", { type: "turn_started", turn_id: "live-1", kind: "chat" }),
      testEnvelope(4, "s1", testTurnFinished("old-0", true)),
    ]);
    expect(tl.open).toBe(0);
    expect(tl.entries[0]).toMatchObject({ kind: "turn", turnId: "live-1", state: "live" });
    expect(tl.lastSeq).toBe(4);

    const compact = foldEvents([
      testEnvelope(1, "s1", { type: "turn_started", turn_id: "c1", kind: "compact" }),
      testEnvelope(2, "s1", testTurnFinished("c1", true)),
      testEnvelope(3, "s1", testTurnFinished("c1", true)),
    ]);
    expect(compact.turnCount).toBe(1);
  });

  it("BUG-044: reconcilePending 不把早于活跃回合的异步提问注入新 live 回合", () => {
    const tl = foldEvents([
      testEnvelope(5, "s1", { type: "turn_started", turn_id: "t-new", kind: "chat" }, 5000),
    ]);
    const next = reconcilePending(
      tl,
      [],
      [
        {
          id: "q-old",
          session_id: "s1",
          items: [],
          deferred: true,
          awaiting_parent: false,
          created_at: 1000,
        },
      ],
    );
    expect(next.entries).toHaveLength(2);
    expect(next.entries[0]).toMatchObject({ kind: "turn", state: "done" });
    expect(next.entries[1]).toMatchObject({ kind: "turn", turnId: "t-new", state: "live" });
    expect(next.open).toBe(1);
  });

  it("BUG-210/953: pendingSends 按图片指纹精准消费且不为已移除项创建孤儿定时器", () => {
    const imgA = [{ mime_type: "image/png", name: "a.png", data_base64: "AAAA1111" }];
    const imgB = [{ mime_type: "image/png", name: "b.png", data_base64: "BBBB2222" }];
    addPendingSend({ key: "k1", sessionId: "s1", text: "", images: imgA, ts: 1 });
    addPendingSend({ key: "k2", sessionId: "s1", text: "", images: imgB, ts: 2 });
    consumePendingSend("s1", "", 1, undefined, computePendingImageDigest(imgB));
    expect(hasPendingSends("s1")).toBe(true);
    removePendingSend("s1", "k1");
    schedulePendingSendCleanup("s1", "k1", 3000);
    expect(hasPendingSends("s1")).toBe(false);
  });

  it("BUG-958: toast 在主动 dismiss 与超上限淘汰时清理定时器", () => {
    const clearSpy = vi.spyOn(window, "clearTimeout");
    const t1 = toast("one");
    dismissToast(t1);
    expect(clearSpy).toHaveBeenCalled();

    clearSpy.mockClear();
    toast("a");
    toast("b");
    toast("c");
    toast("d");
    expect(clearSpy).toHaveBeenCalled();
  });

  it("BUG-480: alertBatch 离开未收敛补齐时同步回退 handledTurns，防止重放复活僵尸审批", () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("h1", 20, true);
    const ap = {
      id: "ap-1",
      session_id: "s1",
      tool_name: "bash",
      summary: "rm",
      detail: null,
      created_at: 1,
    };
    const res1 = batcher.processBatch(
      "h1",
      [
        testEnvelope(5, "s1", { type: "approval_requested", request: ap }),
        testEnvelope(6, "s1", testTurnFinished("t1", true, { interrupted: true })),
      ],
      [
        {
          title: "s1",
          kind: "approval",
          error: null,
          away: true,
          target: { hubId: "h1", sessionId: "s1", kind: "approval", requestId: "ap-1" },
        },
      ],
    );
    expect(res1).toEqual([]);
    batcher.leaveHub("h1");
    batcher.onConnected("h1", 20, true);
    const res2 = batcher.processBatch(
      "h1",
      [
        testEnvelope(5, "s1", { type: "approval_requested", request: ap }),
        testEnvelope(6, "s1", testTurnFinished("t1", true, { interrupted: true })),
        testEnvelope(20, "s1", { type: "text_delta", text: "done" }),
      ],
      [
        {
          title: "s1",
          kind: "approval",
          error: null,
          away: true,
          target: { hubId: "h1", sessionId: "s1", kind: "approval", requestId: "ap-1" },
        },
      ],
    );
    expect(res2).toEqual([]);
  });

  it("BUG-047/050/137: notificationTarget 在瞬时断连可重试、设置页可带回且暴露 hasPendingNotification", () => {
    const connectHub = vi.fn(async () => undefined);
    resolveBootstrapNotification(null, connectHub, () => 1);
    useMesh.setState({
      connection: { state: "disconnected", reason: { code: "transport", detail: "" } },
    });
    const target = { hubId: "h1", sessionId: "s1", kind: "done" as const, turnId: "t1" };
    expect(receiveNotificationClick(target, connectHub, () => 1)).toBe(true);
    expect(hasPendingNotification("h1")).toBe(true);
    // 再次点击同目标应触发重试而不是死锁。
    expect(receiveNotificationClick(target, connectHub, () => 1)).toBe(true);
    expect(connectHub).toHaveBeenCalledTimes(2);
    clearNotificationTarget();

    useMesh.setState({
      mode: "settings",
      notificationTarget: { id: 9, ...target },
    });
    expect(receiveNotificationClick(target, connectHub, () => 1)).toBe(true);
    expect(useMesh.getState().mode).toBe("chat");
  });

  it("BUG-562/984: 并发旧读先返回不丢弃较早领取 seq 的已提交写回包", () => {
    const writeSeq = nextSyncSeq();
    const readSeq = nextSyncSeq();
    expect(readSeq).toBeGreaterThan(writeSeq);
    applyHubSettingsReply(
      "h1",
      {
        type: "hub_settings",
        name: "旧名称",
        idle_minutes: 10,
        delegated_models: {},
        relay_url: null,
        auto_compact: {},
        browser_mcp_enabled: true,
        model_prefs: { by_provider: {} },
      },
      true,
      readSeq,
    );
    expect(useMesh.getState().hubName).toBe("旧名称");
    applyHubSettingsReply(
      "h1",
      {
        type: "hub_settings",
        name: "新名称",
        idle_minutes: 10,
        delegated_models: {},
        relay_url: null,
        auto_compact: {},
        browser_mcp_enabled: true,
        model_prefs: { by_provider: {} },
      },
      false,
      writeSeq,
    );
    expect(useMesh.getState().hubName).toBe("新名称");
    expect(claimSyncSeq("links", nextSyncSeq())).toBe(true);
  });

  it("BUG-296: hydrateHubOffline 在缓存为空时安全无异常", async () => {
    await expect(hydrateHubOffline("h1", 1)).resolves.toBeUndefined();
  });
});
