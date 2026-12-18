// 第 4 轮前端安全与状态机回归：协议拒绝、Hub 重启中止、更新序号与路径越界。

import { beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { HubEntry, UpdateConfig, UpdateState } from "../src/bridge/interface";
import { splitStreamingBlocks } from "../src/components/Markdown";
import { base64ToBytes } from "../src/state/bytes";
import { isOnThisMachine, refreshLocalHubStatus, restartLocalHubWith } from "../src/state/localHub";
import {
  canOpenDownloadOnClient,
  handleMarkdownLink,
  resolveRelativeWorkspacePath,
  resolveWorkspaceImageRef,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import {
  initUpdater,
  installUpdate,
  onUpdateEvent,
  saveUpdateConfig,
  useUpdater,
} from "../src/state/updater";
import { runWithConcurrency } from "../src/views/workspace/filesTreeHelpers";
import { filterDiffByFile } from "../src/views/workspace/gitGraph";
import { isInternalInfraProcess } from "../src/views/workspace/taskHelpers";
import { normalizeWebUrl } from "../src/views/workspace/webViewport";
import { createTestBridge } from "./fixtures/bridge";

const IDLE_CONFIG: UpdateConfig = {
  mode: "auto",
  customUrl: "",
  autoCheck: false,
  builtinMirrors: [],
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function hub(url: string): HubEntry {
  return { hubId: "hub", name: "Hub", lanUrls: [url], relayUrl: null, networkMode: "lan_only" };
}

describe("第 4 轮前端守卫", () => {
  beforeEach(() => {
    useMesh.setState({
      hubId: "hub",
      hubs: [hub("ws://192.168.1.8:39771/ws")],
      sessions: [
        makeSession({
          id: "s1",
          title: "测试",
          provider: "agy",
          model: "gemini-4-neon",
          cwd: "/proj",
        }),
      ],
      panels: {},
      toasts: [],
      fileOpenRequest: null,
      localHubBusy: false,
      localHub: { supported: true, running: true, pairingCode: null },
    });
    useUpdater.setState({
      supported: true,
      dismissedVersion: null,
      state: { status: "idle", current: "0.6.5" },
      config: IDLE_CONFIG,
    });
  });

  it("网页地址只放行 http(s)，回环补 http://", () => {
    expect(normalizeWebUrl("javascript:alert(1)")).toBeNull();
    expect(normalizeWebUrl("data:text/html,hi")).toBeNull();
    expect(normalizeWebUrl("file:///etc/passwd")).toBeNull();
    expect(normalizeWebUrl("chrome://settings")).toBeNull();
    expect(normalizeWebUrl("localhost:3000")).toBe("http://localhost:3000");
    expect(normalizeWebUrl("localhost:5173")).toBe("http://localhost:5173");
    expect(normalizeWebUrl("127.0.0.1:8080")).toBe("http://127.0.0.1:8080");
    expect(normalizeWebUrl("example.com:8080/docs")).toBe("https://example.com:8080/docs");
    expect(normalizeWebUrl("https://example.com/a")).toBe("https://example.com/a");
  });

  it("同机地址忽略大小写，并覆盖 127 网段与无端口回环", () => {
    expect(isOnThisMachine(hub("WS://LOCALHOST/ws"))).toBe(true);
    expect(isOnThisMachine(hub("ws://127.1.2.3:9/ws"))).toBe(true);
    expect(isOnThisMachine(hub("wss://[::1]/ws"))).toBe(true);
    expect(isOnThisMachine(hub("ws://192.168.1.8:39771/ws"))).toBe(false);
  });

  it("旧 Hub 超时未退出时中止重启，查询失败保留原状态", async () => {
    const start = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canStartLocalHub: true },
      localHubStatus: async () => ({ supported: true, running: true, pairingCode: null }),
      startLocalHub: start,
    });
    vi.useFakeTimers();
    try {
      const pending = restartLocalHubWith(
        bridge,
        async () => undefined,
        async () => undefined,
        () => true,
      );
      const settled = pending.then(
        () => {
          throw new Error("重启应当因超时中止");
        },
        (err: unknown) => err,
      );
      await vi.advanceTimersByTimeAsync(5_200);
      await expect(settled).resolves.toMatchObject({ code: "local_hub_start_failed" });
      expect(start).not.toHaveBeenCalled();
      expect(useMesh.getState().localHubBusy).toBe(false);
    } finally {
      vi.useRealTimers();
    }

    const previous = useMesh.getState().localHub;
    const broken = createTestBridge({
      capabilities: { canStartLocalHub: true },
      localHubStatus: async () => Promise.reject(new Error("状态不可用")),
    });
    await refreshLocalHubStatus(broken.bridge, () => true);
    expect(useMesh.getState().localHub).toEqual(previous);

    const restarted = createTestBridge({
      capabilities: { canStartLocalHub: true },
      localHubStatus: async () => ({ supported: true, running: false, pairingCode: null }),
      startLocalHub: start,
    });
    await restartLocalHubWith(
      restarted.bridge,
      async () => undefined,
      async () => undefined,
      () => true,
    );
    expect(start).toHaveBeenCalledOnce();
  });

  it("链接解码后再拦控制字符，越界与非本机 file 不透传", () => {
    expect(resolveRelativeWorkspacePath("notes/%00evil", "README.md")).toBeNull();
    handleMarkdownLink("s1", "/proj/../etc/passwd");
    expect(useMesh.getState().toasts.some((item) => item.text.includes("路径超出"))).toBe(true);
    expect(useMesh.getState().fileOpenRequest).toBeNull();

    useMesh.setState({ toasts: [], fileOpenRequest: null });
    handleMarkdownLink("s1", "file://evil.com/etc/passwd");
    expect(useMesh.getState().fileOpenRequest).toBeNull();

    handleMarkdownLink("s1", "file://localhost/proj/readme.md");
    expect(useMesh.getState().fileOpenRequest?.path).toBe("readme.md");

    expect(canOpenDownloadOnClient("http://[::ffff:127.0.0.1]:8080/a.zip")).toBe(false);
    expect(canOpenDownloadOnClient("http://[::ffff:7f00:1]/a.zip")).toBe(false);
    expect(canOpenDownloadOnClient("http://[::ffff:8.8.8.8]/a.zip")).toBe(true);
  });

  it("Base64 非法字符失败，Git 八进制路径与基础设施进程匹配收紧", () => {
    expect(Array.from(base64ToBytes("YQ=="))).toEqual([97]);
    expect(() => base64ToBytes("!!!!")).toThrow(/Base64/);
    expect(() => base64ToBytes("abc")).toThrow(/Base64/);
    expect(resolveWorkspaceImageRef("file://evil.com/a.png")).toBeNull();
    expect(resolveWorkspaceImageRef("images/%E4%B8%AD.png")).toBe("images/中.png");

    expect(resolveWorkspaceImageRef("assets/a%23b.png?ver=2", "docs/info.md")).toBe(
      "docs/assets/a#b.png",
    );
    expect(resolveWorkspaceImageRef("assets/a%2520b.jpg", "docs/info.md")).toBe(
      "docs/assets/a%20b.jpg",
    );
    expect(resolveWorkspaceImageRef("file:///tmp/%E5%9B%BE%20A.png")).toBe("/tmp/图 A.png");
    const spaced =
      "diff --git a/foo b/foo\n--- a/foo\n+++ b/foo\n@@\n+first\ndiff --git a/foo bar b/foo bar\n--- a/foo bar\n+++ b/foo bar\n@@\n+other";
    expect(filterDiffByFile(spaced, "foo")).toContain("+first");
    expect(filterDiffByFile(spaced, "foo")).not.toContain("+other");
    expect(filterDiffByFile(spaced, "foo bar")).toContain("+other");
    expect(filterDiffByFile('diff --git "a/é🚲.txt" "b/é🚲.txt"\n@@\n+ok', "é🚲.txt")).toContain(
      "+ok",
    );
    const octal = [
      'diff --git "a/docs/\\345\\267\\245\\344\\275\\234.md" "b/docs/\\345\\267\\245\\344\\275\\234.md"',
      "@@ -1 +1 @@",
      "-old",
      "+new",
    ].join("\n");
    expect(filterDiffByFile(octal, "docs/工作.md")).toContain("+new");

    const quoted = [
      'diff --git "a/src/my b/file.ts" "b/src/my b/file.ts"',
      "@@ -1 +1 @@",
      "-old",
      "+new",
    ].join("\n");
    expect(filterDiffByFile(quoted, "src/my b/file.ts")).toContain("+new");
    expect(filterDiffByFile(quoted, "src/other.ts")).toBeNull();

    expect(isInternalInfraProcess("echo mcp-bridge")).toBe(false);
    expect(isInternalInfraProcess("node /opt/bg-mcp/index.js")).toBe(true);
    expect(isInternalInfraProcess("npx @playwright/mcp")).toBe(true);
    expect(isInternalInfraProcess("meshagent mcp-bridge")).toBe(true);
    expect(isInternalInfraProcess("vite")).toBe(false);
  });

  it("流式分块跳过行内反引号里的 details，并按真实开闭次数计数", () => {
    expect(splitStreamingBlocks("see `<details>` then\n\nnext")).toEqual([
      "see `<details>` then",
      "next",
    ]);
    expect(splitStreamingBlocks("<details><details>\n\n</details></details>\n\nafter")).toEqual([
      "<details><details>\n\n</details></details>",
      "after",
    ]);
  });

  it("目录并发里单个失败不影响其余任务", async () => {
    const seen: string[] = [];
    await runWithConcurrency(
      ["a", "b", "c"],
      2,
      async (item) => {
        if (item === "b") throw new Error("失败");
        seen.push(item);
      },
      () => true,
    );
    expect(seen).toEqual(["a", "c"]);
  });

  it("更新事件序号挡住迟到状态，安装防重入，切桥重置提示", async () => {
    const stateGate = deferred<UpdateState>();
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: () => stateGate.promise,
      getUpdateConfig: async () => IDLE_CONFIG,
    });
    const pendingInit = initUpdater(bridge);
    onUpdateEvent({
      status: "available",
      current: "0.6.5",
      version: "9.9.9",
      notes: null,
    });
    stateGate.resolve({ status: "idle", current: "0.6.5" });
    await pendingInit;
    expect(useUpdater.getState().state).toMatchObject({ status: "available", version: "9.9.9" });

    let releaseInstall!: (value: string) => void;
    const installGate = new Promise<string>((resolve) => {
      releaseInstall = resolve;
    });
    const install = vi.fn(() => installGate);
    const installer = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
      installUpdate: install,
    });
    await initUpdater(installer.bridge);
    const first = installUpdate();
    const second = installUpdate();
    expect(install).toHaveBeenCalledOnce();
    const other = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
    });
    await initUpdater(other.bridge);
    releaseInstall("请重启");
    await Promise.all([first, second]);
    expect(useMesh.getState().toasts.some((item) => item.text.includes("请重启"))).toBe(false);
    expect(useUpdater.getState().dismissedVersion).toBeNull();

    useUpdater.setState({ dismissedVersion: "1.2.3" });
    await initUpdater(other.bridge);
    expect(useUpdater.getState().dismissedVersion).toBe("1.2.3");
  });

  it("配置保存按队列串行，不与初始化回包并行", async () => {
    const calls: Array<(value: UpdateConfig) => void> = [];
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
      setUpdateConfig: () =>
        new Promise<UpdateConfig>((resolve) => {
          calls.push(resolve);
        }),
    });
    await initUpdater(bridge);
    calls.length = 0;
    const first = saveUpdateConfig({ customUrl: "https://a.example/x" });
    const second = saveUpdateConfig({ customUrl: "https://b.example/y" });
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    calls[0]?.({
      mode: "auto",
      customUrl: "https://a.example/x",
      autoCheck: false,
      builtinMirrors: [],
    });
    await vi.waitFor(() => expect(calls).toHaveLength(2));
    calls[1]?.({
      mode: "auto",
      customUrl: "https://b.example/y",
      autoCheck: false,
      builtinMirrors: [],
    });
    await Promise.all([first, second]);
    expect(useUpdater.getState().config.customUrl).toBe("https://b.example/y");
  });
});
