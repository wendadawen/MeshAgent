import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  createAndroidKeepAliveTracker,
  hasAndroidBridge,
  requestAndroidCamera,
  saveAndroidFile,
} from "../src/bridge/androidNative";
import { createMockBridge } from "../src/bridge/mock";
import { ERROR_MESSAGES } from "../src/protocol";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: tauriMocks.listen,
}));

import { createTauriBridge } from "../src/bridge/tauri";

const deferred = <T = void>() => {
  let resolve!: (v: T | PromiseLike<T>) => void;
  let reject!: (err?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

beforeEach(() => {
  tauriMocks.invoke.mockReset();
  tauriMocks.listen.mockReset();
});

afterEach(() => {
  delete (window as unknown as { MeshAndroidBridge?: unknown }).MeshAndroidBridge;
  vi.restoreAllMocks();
});

describe("tauri bridge hardening", () => {
  it("V50-023: openWorkspaceEditor/startLocalHub/updateHubNetwork 包装为 localHostError", async () => {
    const bridge = createTauriBridge();
    tauriMocks.invoke.mockRejectedValueOnce({ code: "timeout", detail: "timed out" });
    await expect(bridge.updateHubNetwork("h1", { networkMode: "auto" })).rejects.toMatchObject({
      localHost: true,
      code: "timeout",
    });

    tauriMocks.invoke.mockRejectedValueOnce({ code: "transport", detail: "boom" });
    await expect(bridge.startLocalHub()).rejects.toMatchObject({
      localHost: true,
      code: "transport",
    });

    tauriMocks.invoke.mockRejectedValueOnce({ code: "disconnected", detail: "lost" });
    await expect(bridge.openWorkspaceEditor?.("h1", "s1", "a.ts")).rejects.toMatchObject({
      localHost: true,
      code: "disconnected",
    });
  });

  it("V50-248: wrapLocalHostError 拒绝未知 code 的 localHost 对象并保留 message", async () => {
    const bridge = createTauriBridge();
    tauriMocks.invoke.mockRejectedValueOnce({
      localHost: true,
      code: "bogus_code",
      detail: "",
      message: "real reason",
    });
    try {
      await bridge.getUpdateState();
      expect.unreachable("should throw");
    } catch (err) {
      expect((err as { localHost: boolean }).localHost).toBe(true);
      expect((err as { code: string }).code in ERROR_MESSAGES).toBe(true);
      expect((err as { code: string; detail: string }).code).toBe("unknown");
      expect((err as { code: string; detail: string }).detail).toContain("real reason");
    }
  });

  it("V50-994: iOS openExternal 不因 window.open 返回 null 误报弹窗被拦截", async () => {
    const origUa = navigator.userAgent;
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)",
    });
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      const bridge = createTauriBridge();
      await expect(bridge.openExternal("https://example.com")).resolves.toBeUndefined();
      expect(openSpy).toHaveBeenCalledWith("https://example.com/", "_blank", "noopener,noreferrer");
    } finally {
      Object.defineProperty(navigator, "userAgent", { configurable: true, value: origUa });
    }
  });

  it("V50-996: listen() 瞬时失败后 connect/takePendingNotification/checkUpdate 不静默放行", async () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    tauriMocks.listen.mockRejectedValueOnce(new Error("listen failed"));
    const bridge = createTauriBridge();
    bridge.subscribe(() => undefined);
    await expect(bridge.connect("h1")).rejects.toMatchObject({ localHost: true });
    await expect(bridge.takePendingNotification()).rejects.toMatchObject({ localHost: true });
    await expect(bridge.checkUpdate()).rejects.toMatchObject({ localHost: true });
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
    expect(errSpy).toHaveBeenCalled();
  });

  it("V50-997: StrictMode 双订阅下 connect 等待活跃 Pass-2 listen 就绪", async () => {
    const l1 = deferred<() => void>();
    const l2 = deferred<() => void>();
    const order: string[] = [];
    tauriMocks.listen.mockReturnValueOnce(l1.promise).mockReturnValueOnce(l2.promise);
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      order.push(`invoke:${cmd}`);
    });

    const bridge = createTauriBridge();
    const un1 = bridge.subscribe(() => undefined);
    const connectPromise = bridge.connect("h1");
    un1();
    bridge.subscribe(() => undefined);
    l1.resolve(() => order.push("unlisten1"));
    await Promise.resolve();
    await Promise.resolve();
    expect(order).not.toContain("invoke:mesh_connect");
    l2.resolve(() => undefined);
    await connectPromise;
    expect(order).toContain("invoke:mesh_connect");
  });

  it("V50-999: mesh_list_hubs 首次失败不锁定 initialKeepAliveReconciled", async () => {
    (window as unknown as { MeshAndroidBridge: unknown }).MeshAndroidBridge = {
      postMessage: vi.fn(),
    };
    tauriMocks.listen.mockResolvedValue(() => undefined);
    tauriMocks.invoke.mockRejectedValueOnce(new Error("temp fail"));
    const bridge = createTauriBridge();
    const un1 = bridge.subscribe(() => undefined);
    await Promise.resolve();
    await Promise.resolve();
    un1();

    tauriMocks.invoke.mockResolvedValueOnce([]);
    bridge.subscribe(() => undefined);
    await Promise.resolve();
    await Promise.resolve();
    const listCalls = tauriMocks.invoke.mock.calls.filter((c) => c[0] === "mesh_list_hubs");
    expect(listCalls.length).toBeGreaterThanOrEqual(2);
  });
});

describe("androidNative hardening", () => {
  it("V50-1001: 原生桥移除后 hasAndroidBridge 立即 detach 并结束挂起相机请求", async () => {
    const postMessage = vi.fn();
    (window as unknown as { MeshAndroidBridge: unknown }).MeshAndroidBridge = { postMessage };
    const camPromise = requestAndroidCamera();
    delete (window as unknown as { MeshAndroidBridge?: unknown }).MeshAndroidBridge;
    expect(hasAndroidBridge()).toBe(false);
    expect(await camPromise).toBe(false);
  });

  it("V50-1002: saveAndroidFile 对 'ok:   ' 回退 fileName", async () => {
    let listener: ((e: { data: unknown }) => void) | null = null;
    (window as unknown as { MeshAndroidBridge: unknown }).MeshAndroidBridge = {
      addEventListener: (_t: string, fn: (e: { data: unknown }) => void) => {
        listener = fn;
      },
      removeEventListener: vi.fn(),
      postMessage: (msg: string) => {
        const parsed = JSON.parse(msg) as { id: number; method: string };
        queueMicrotask(() => {
          if (parsed.method === "beginSaveFile") {
            listener?.({ data: JSON.stringify({ id: parsed.id, ok: true, value: "ok:tok-1" }) });
          } else if (parsed.method === "finishSaveFile") {
            listener?.({ data: JSON.stringify({ id: parsed.id, ok: true, value: "ok:   " }) });
          }
        });
      },
    };
    async function* empty() {
      // no chunks
    }
    const saved = await saveAndroidFile({
      fileName: "report.pdf",
      mimeType: "application/pdf",
      chunks: empty(),
    });
    expect(saved).toBe("report.pdf");
  });

  it("V50-1004: stopKeepAlive 抛错后清空 lastNotice，重连同名 Hub 再次 startKeepAlive", () => {
    const calls: string[] = [];
    let throwStop = true;
    (window as unknown as { MeshAndroidBridge: unknown }).MeshAndroidBridge = {
      postMessage: (msg: string) => {
        const parsed = JSON.parse(msg) as { method: string };
        calls.push(parsed.method);
        if (parsed.method === "stopKeepAlive" && throwStop) {
          throwStop = false;
          throw new Error("stop failed");
        }
      },
    };
    const tracker = createAndroidKeepAliveTracker();
    const conn = {
      state: "connected" as const,
      server: {
        node_id: "h1",
        name: "MyHub",
        version: "0.8.50",
        platform: "macos" as const,
        data_dir: "/d",
        log_path: "/l",
      },
      link: {
        id: "l1",
        name: "L",
        platform: "android",
        created_at: 1,
        last_seen_at: 1,
        current: true,
      },
      latestSeq: 1,
      latencyMs: 1,
      via: "lan" as const,
    };
    tracker.onState("h1", conn);
    tracker.removeHub("h1");
    tracker.onState("h1", conn);
    expect(calls).toEqual(["startKeepAlive", "stopKeepAlive", "startKeepAlive"]);
  });
});

describe("mock bridge contract & safety", () => {
  it("V50-022 & V50-250 & V50-1003: mock 契约一致、多条插队不丢、拒绝 javascript: URL", async () => {
    const bridge = createMockBridge();
    await bridge.connect("mock");
    const list = await bridge.invoke("mock", {
      type: "list_sessions",
      include_archived: true,
      query: null,
    });
    expect(list.type).toBe("sessions");
    const active =
      list.type === "sessions" ? list.sessions.find((s) => !s.archived && !s.parent_id) : undefined;
    expect(active).toBeTruthy();
    const sid = active!.id;

    expect(
      (await bridge.invoke("mock", { type: "rename_session", session_id: sid, title: "New" })).type,
    ).toBe("session");
    expect(
      (
        await bridge.invoke("mock", {
          type: "set_session_permission",
          session_id: sid,
          permission: "auto",
        })
      ).type,
    ).toBe("session");
    expect(
      (await bridge.invoke("mock", { type: "pin_session", session_id: sid, pinned: true })).type,
    ).toBe("session");
    await expect(
      bridge.invoke("mock", { type: "pin_session", session_id: "missing", pinned: true }),
    ).rejects.toMatchObject({ code: "not_found" });
    await expect(
      bridge.invoke("mock", { type: "workspace_read_file", session_id: sid, path: "nope.txt" }),
    ).rejects.toMatchObject({ code: "path_not_found" });

    // archive + sleep
    await bridge.invoke("mock", { type: "archive_session", session_id: sid, archived: true });
    await expect(
      bridge.invoke("mock", { type: "sleep_session", session_id: sid }),
    ).rejects.toMatchObject({ code: "session_archived" });

    // javascript: URL rejected
    await expect(bridge.openExternal("javascript:alert(1)")).rejects.toMatchObject({
      localHost: true,
      code: "invalid_input",
    });

    // create_pairing_code + redeem_pairing_code
    const paired = await bridge.pairHub("ma1-mock-first");
    expect(paired.hubId).toBeTruthy();
    const createdCode = await bridge.invoke("mock", { type: "create_pairing_code" });
    expect(createdCode.type).toBe("pairing_code");
    if (createdCode.type === "pairing_code") {
      const redeemed = await bridge.invoke("mock", {
        type: "redeem_pairing_code",
        code: createdCode.code,
        link_name: "Test",
      });
      expect(redeemed.type).toBe("paired");
    }
  });

  it("V50-022: 连续两次 promote_queued_message 不丢弃首条插队消息", async () => {
    const bridge = createMockBridge();
    const seenUserTexts: string[] = [];
    bridge.subscribe((ev) => {
      if (ev.kind === "envelope_batch") {
        for (const env of ev.envelopes) {
          if (env.event.type === "user_message") seenUserTexts.push(env.event.text);
        }
      }
    });
    await bridge.connect("mock");
    const created = await bridge.invoke("mock", {
      type: "create_session",
      provider: "codex",
      cwd: null,
      title: "promote-test",
      permission: "auto",
      model: null,
      effort: null,
      fast: false,
      thinking: false,
    });
    if (created.type !== "session") throw new Error("expected session");
    const sid = created.id;
    await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "initial",
      images: [],
      steer: false,
    });
    const q1 = await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "promoted-1",
      images: [],
      steer: false,
    });
    const q2 = await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "promoted-2",
      images: [],
      steer: false,
    });
    if (q1.type !== "message_accepted" || !q1.queue_id) throw new Error("expected q1");
    if (q2.type !== "message_accepted" || !q2.queue_id) throw new Error("expected q2");
    await bridge.invoke("mock", {
      type: "promote_queued_message",
      session_id: sid,
      queue_id: q1.queue_id,
    });
    await bridge.invoke("mock", {
      type: "promote_queued_message",
      session_id: sid,
      queue_id: q2.queue_id,
    });
    await vi.waitFor(
      () => {
        expect(seenUserTexts).toContain("promoted-1");
        expect(seenUserTexts).toContain("promoted-2");
      },
      { timeout: 1000 },
    );
  });
});
