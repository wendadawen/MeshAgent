// 第 4 轮前端安全与状态机回归：协议拒绝、Hub 重启中止、更新序号与路径越界。

import { beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { HubEntry, UpdateConfig, UpdateState } from "../src/bridge/interface";
import { splitStreamingBlocks } from "../src/components/markdownBlocks";
import { base64ToBytes, runWithConcurrency } from "../src/lib/utils";
import { isOnThisMachine, refreshLocalHubStatus, restartLocalHubWith } from "../src/state/localHub";
import {
  canOpenDownloadOnClient,
  handleMarkdownLink,
  resolveWorkspaceImageRef,
} from "../src/state/linkRouter";
import { useMesh } from "../src/state/store";
import {
  checkForUpdates,
  initUpdater,
  installUpdate,
  onUpdateEvent,
  saveUpdateConfig,
  useUpdater,
} from "../src/state/updater";
import { openNewChat, selectSession } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { clearComposerInsert, insertToComposer } from "../src/state/ui";
import { isInternalInfraProcess } from "../src/views/workspace/TaskItemRow";
import { normalizeDesktopBrowserUrl } from "../src/state/desktopBrowser";
import { createTestBridge } from "./fixtures/bridge";
import { deferred, resetMeshState } from "./fixtures/domain";

const IDLE_CONFIG: UpdateConfig = {
  mode: "direct",
  customUrl: "",
  autoCheck: false,
};

function hub(url: string): HubEntry {
  return { hubId: "hub", name: "Hub", lanUrls: [url], relayUrl: null, networkMode: "lan_only" };
}

describe("第 4 轮前端守卫", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub",
      hubs: [hub("ws://192.168.1.8:39771/ws")],
      sessions: [
        makeSession({
          id: "s1",
          title: "测试",
          provider: "agy",
          model: "gemini-2.5-pro",
          cwd: "/proj",
        }),
      ],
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
    expect(normalizeDesktopBrowserUrl("javascript:alert(1)")).toBeNull();
    expect(normalizeDesktopBrowserUrl("data:text/html,hi")).toBeNull();
    expect(normalizeDesktopBrowserUrl("file:///etc/passwd")).toBeNull();
    expect(normalizeDesktopBrowserUrl("chrome://settings")).toBeNull();
    expect(normalizeDesktopBrowserUrl("localhost:3000")).toBe("http://localhost:3000/");
    expect(normalizeDesktopBrowserUrl("localhost:5173")).toBe("http://localhost:5173/");
    expect(normalizeDesktopBrowserUrl("127.0.0.1:8080")).toBe("http://127.0.0.1:8080/");
    expect(normalizeDesktopBrowserUrl("example.com:8080/docs")).toBe(
      "https://example.com:8080/docs",
    );
    expect(normalizeDesktopBrowserUrl("https://example.com/a")).toBe("https://example.com/a");
  });

  it("不同节点即使含回环也不能重启，停机后保留已确认的本机节点", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canStartLocalHub: true },
      localHubStatus: async () => ({ supported: true, running: false, pairingCode: null }),
    });
    const stop = vi.fn();
    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "other" },
    });
    expect(isOnThisMachine(hub("ws://127.1.2.3:9/ws"))).toBe(false);
    await expect(restartLocalHubWith(bridge, stop, vi.fn(), () => true)).rejects.toMatchObject({
      code: "local_hub_start_failed",
    });
    expect(stop).not.toHaveBeenCalled();
    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "hub" },
    });
    await refreshLocalHubStatus(bridge, () => true);
    expect(isOnThisMachine(hub("ws://192.168.1.8:4132/ws"))).toBe(true);
  });

  it("旧 Hub 超时未退出时中止重启，查询失败保留原状态", async () => {
    useMesh.setState({
      localHub: { supported: true, running: true, pairingCode: null, nodeId: "hub" },
    });
    const start = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub",
      }),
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
      await vi.advanceTimersByTimeAsync(6_000);
      expect(useMesh.getState().localHubBusy).toBe(true);
      await vi.advanceTimersByTimeAsync(12_200);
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

  it("链接解码后再拦控制字符，跨目录相对路径还原绝对路径交 Hub 校验，非本机 file 不透传", () => {
    expect(resolveWorkspaceImageRef("notes/%00evil", "README.md")).toBeNull();
    useMesh.setState({ fileOpenRequest: null });
    handleMarkdownLink("s1", "notes/%00evil", "README.md");
    expect(useMesh.getState().fileOpenRequest).toBeNull();
    handleMarkdownLink("s1", "/proj/../shared/p900_exec.py");
    expect(useMesh.getState().fileOpenRequest?.path).toBe("/shared/p900_exec.py");

    useMesh.setState({ toasts: [], fileOpenRequest: null });
    handleMarkdownLink("s1", "../shared/p900_exec.py");
    expect(useMesh.getState().fileOpenRequest?.path).toBe("/shared/p900_exec.py");

    useMesh.setState({ toasts: [], fileOpenRequest: null });
    handleMarkdownLink("s1", "file://evil.com/etc/passwd");
    expect(useMesh.getState().fileOpenRequest).toBeNull();

    handleMarkdownLink("s1", "file://localhost/proj/readme.md");
    expect(useMesh.getState().fileOpenRequest?.path).toBe("readme.md");

    expect(canOpenDownloadOnClient("http://[::ffff:127.0.0.1]:8080/a.zip")).toBe(false);
    expect(canOpenDownloadOnClient("http://[::ffff:7f00:1]/a.zip")).toBe(false);
    expect(canOpenDownloadOnClient("http://[::ffff:8.8.8.8]/a.zip")).toBe(true);
  });

  it("Base64 非法字符失败，工作区图片路径与基础设施进程匹配收紧", () => {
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

    expect(isInternalInfraProcess("echo mcp-bridge")).toBe(false);
    expect(isInternalInfraProcess("node /opt/bg-mcp/index.js")).toBe(true);
    expect(isInternalInfraProcess("npx @playwright/mcp")).toBe(true);
    // `ps` 里看到的内置浏览器进程：直接启动，以及带内联适配脚本启动（换行显示为 \012）。
    const cli = "/home/u/.npm/_npx/9833/node_modules/@playwright/mcp/cli.js";
    expect(isInternalInfraProcess(`node ${cli} --config ***`)).toBe(true);
    expect(
      isInternalInfraProcess(
        `/usr/local/bin/node -e const fs = require("node:fs");\\012local(entry);\\012}\\012 ${cli} 0.0.41 --config ***`,
      ),
    ).toBe(true);
    const app = "/Applications/MeshAgent.app/Contents";
    expect(
      isInternalInfraProcess(
        `${app}/MacOS/MeshAgent ${app}/Resources/app/node_modules/@playwright/mcp/cli.js --config ***`,
      ),
    ).toBe(true);
    expect(isInternalInfraProcess(`grep -n version ${cli}`)).toBe(false);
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
      mode: "direct",
      customUrl: "https://a.example/x",
      autoCheck: false,
    });
    await vi.waitFor(() => expect(calls).toHaveLength(2));
    calls[1]?.({
      mode: "direct",
      customUrl: "https://b.example/y",
      autoCheck: false,
    });
    await Promise.all([first, second]);
    expect(useUpdater.getState().config.customUrl).toBe("https://b.example/y");
  });

  it("lastReleaseMeta 在退回 idle、未生效错误及跨版本下载/错误时彻底清理不串味", async () => {
    // 1. 跨版本 downloading 清空旧 protocolVersion；error 带不同 version 不继承旧协议号
    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "0.8.0",
      notes: null,
      protocolVersion: 3,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", version: "0.9.0", message: "mismatch" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "0.9.0",
      message: "mismatch",
    });

    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "0.8.0",
      notes: null,
      protocolVersion: 3,
    });
    onUpdateEvent({ status: "downloading", current: "0.7.0", version: "1.0.0", percent: 10 });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "net" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "1.0.0",
      message: "net",
    });

    // 2. isInstallNotAppliedError 清空 lastReleaseMeta
    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "1.1.0",
      notes: null,
      protocolVersion: 4,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "上次更新未生效" });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "其他错误" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "其他错误",
    });

    // 3. initUpdater 静默检查失败退回 idle 时清空 lastReleaseMeta
    onUpdateEvent({
      status: "ready",
      current: "0.7.0",
      version: "1.2.0",
      notes: null,
      protocolVersion: 5,
    });
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: true }),
      checkUpdate: async () => ({ status: "error", current: "0.7.0", message: "offline" }),
    });
    await initUpdater(bridge);
    expect(useUpdater.getState().state).toEqual({ status: "idle", current: "0.7.0" });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "boom" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "boom",
    });

    // 4. 显式 protocolVersion: null 不被旧数字覆写；error 跨版本清空 lastReleaseMeta；installUpdate 未生效清空元数据
    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "2.0.0",
      notes: null,
      protocolVersion: 7,
    });
    onUpdateEvent({
      status: "error",
      current: "0.7.0",
      version: "2.0.0",
      message: "no-proto",
      protocolVersion: null,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "retry" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "2.0.0",
      message: "retry",
      protocolVersion: null,
    });

    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "2.0.0",
      notes: null,
      protocolVersion: 7,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", version: "2.1.0", message: "other" });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "after-other" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "2.1.0",
      message: "after-other",
    });

    const failInstall = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
      getUpdateState: async () => ({
        status: "available",
        current: "0.7.0",
        version: "3.0.0",
        notes: null,
        protocolVersion: 9,
      }),
      installUpdate: async () => {
        throw new Error("上次更新未生效");
      },
    });
    await initUpdater(failInstall.bridge);
    onUpdateEvent({ status: "downloading", current: "0.7.0", version: "3.0.0", percent: 50 });
    await installUpdate();
    onUpdateEvent({ status: "error", current: "0.7.0", message: "later" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "later",
    });

    // 5. error 携新 version+protocolVersion 覆盖 lastReleaseMeta；无 version 的旧 error 不污染新版本；initUpdater 裸 error 不继承旧元数据
    onUpdateEvent({
      status: "error",
      current: "0.7.0",
      version: "4.0.0",
      message: "new-proto",
      protocolVersion: 11,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "follow" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "4.0.0",
      message: "follow",
      protocolVersion: 11,
    });

    useUpdater.setState({
      state: { status: "error", current: "0.7.0", message: "bare-old", protocolVersion: 3 },
    });
    onUpdateEvent({ status: "error", current: "0.7.0", version: "5.0.0", message: "fresh" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      version: "5.0.0",
      message: "fresh",
    });

    const reinitErr = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
      getUpdateState: async () => ({ status: "error", current: "0.7.0", message: "reinit-bare" }),
    });
    await initUpdater(reinitErr.bridge);
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "reinit-bare",
    });

    // 6. checkForUpdates 未推 checking 直接返回裸 error，以及缺 version 但带新 protocolVersion 的 error 均不继承旧版本
    const directErrBridge = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => IDLE_CONFIG,
      getUpdateState: async () => ({
        status: "available",
        current: "0.7.0",
        version: "0.9.0",
        notes: null,
        protocolVersion: 3,
      }),
      checkUpdate: async () => ({ status: "error", current: "0.7.0", message: "check-fail" }),
    });
    await initUpdater(directErrBridge.bridge);
    await checkForUpdates();
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "check-fail",
    });
    expect(useUpdater.getState().actionPhase).toBe("check");

    onUpdateEvent({
      status: "available",
      current: "0.7.0",
      version: "0.9.0",
      notes: null,
      protocolVersion: 3,
    });
    onUpdateEvent({
      status: "error",
      current: "0.7.0",
      message: "unknown-ver",
      protocolVersion: 9,
    });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "unknown-ver",
      protocolVersion: 9,
    });
    onUpdateEvent({ status: "error", current: "0.7.0", message: "after-unknown" });
    expect(useUpdater.getState().state).toEqual({
      status: "error",
      current: "0.7.0",
      message: "after-unknown",
    });
  });

  it("切会话、新建对话与停机均清理 pendingComposerInserts 防止幽灵弹出", () => {
    insertToComposer("s1", "a");
    insertToComposer("s-other", "b");
    selectSession("s-next");
    expect(useMesh.getState().composerInsert).toBeNull();
    insertToComposer("s3", "c");
    clearComposerInsert(useMesh.getState().composerInsert!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();

    insertToComposer("s1", "a");
    insertToComposer("s2", "b");
    openNewChat({ noDir: true });
    expect(useMesh.getState().composerInsert).toBeNull();
    insertToComposer("s3", "c");
    clearComposerInsert(useMesh.getState().composerInsert!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();

    const { bridge } = createTestBridge({ listHubs: async () => [] });
    const stop = startConnection(bridge);
    insertToComposer("s1", "x");
    insertToComposer("s2", "y");
    stop();
    insertToComposer("s3", "z");
    clearComposerInsert(useMesh.getState().composerInsert!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();
  });
});
