// 横幅更新状态机、桌面壳层 CSS 契约、favicon、Vite 构建插件与选择器回归单测。

import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { Plugin, ResolvedConfig } from "vite";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { compareSemver } from "../src/lib/format";
import { startConnection } from "../src/state/connection";
import { useHubStatus } from "../src/state/selectors";
import { useMesh } from "../src/state/store";
import {
  checkForUpdates,
  initUpdater,
  onUpdateEvent,
  stopUpdater,
  useUpdater,
} from "../src/state/updater";
import { UpdateBanner } from "../src/views/UpdateBanner";
import { ModelMenu } from "../src/views/composer/ModelMenu";
import { AboutPage } from "../src/views/settings/AboutPage";
import viteConfigFn from "../vite.config";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";

const uiRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function deferred<T>() {
  let resolvePromise!: (value: T | PromiseLike<T>) => void;
  let rejectPromise!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolvePromise = res;
    rejectPromise = rej;
  });
  return { promise, resolve: resolvePromise, reject: rejectPromise };
}

function getPdfAssetsPlugin(): Plugin {
  const cfg =
    typeof viteConfigFn === "function"
      ? viteConfigFn({ command: "build", mode: "production" })
      : viteConfigFn;
  const plugin = (cfg.plugins ?? []).find(
    (entry): entry is Plugin =>
      entry !== null &&
      entry !== false &&
      typeof entry === "object" &&
      "name" in entry &&
      entry.name === "mesh-pdf-assets",
  );
  if (!plugin) throw new Error("未找到 mesh-pdf-assets 插件");
  return plugin;
}

function callHook<Args extends unknown[]>(hook: unknown, ...args: Args) {
  if (typeof hook === "function") {
    return (hook as (...a: Args) => unknown)(...args);
  }
  if (hook && typeof hook === "object" && "handler" in hook && typeof hook.handler === "function") {
    return (hook.handler as (...a: Args) => unknown)(...args);
  }
  throw new Error("插件钩子不可调用");
}

function resetUpdater() {
  stopUpdater();
  useUpdater.setState({
    supported: true,
    state: { status: "idle", current: "0.8.46" },
    config: { mode: "auto", customUrl: "", autoCheck: false },
    dismissedVersion: null,
    checking: false,
    installing: false,
    actionPhase: null,
  });
}

beforeEach(() => {
  resetUpdater();
  useMesh.setState({
    hubId: "hub-1",
    hubs: [],
    sessions: [],
    providers: PROVIDERS,
    connection: testConnectedState("hub-1", "本机 Hub"),
    toasts: [],
  });
});

let stopConn: (() => void) | null = null;

afterEach(() => {
  cleanup();
  resetUpdater();
  stopConn?.();
  stopConn = null;
  vi.restoreAllMocks();
});

describe("壳层 CSS 契约、favicon 与 Vite 构建插件", () => {
  it("BUG-161/162/609: AppShell 使用 overflow: clip、守住三栏 300px 主区宽度与平板底部安全区", () => {
    const css = readFileSync(join(uiRoot, "src/views/AppShell.module.css"), "utf8");
    const appBlock = css.match(/\.app\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(appBlock).toMatch(/\boverflow:\s*clip\s*;/);
    expect(appBlock).not.toMatch(/\boverflow:\s*hidden\s*;/);
    expect(appBlock).toMatch(/--side-open-w:\s*var\(--side-w\)/);
    expect(appBlock).toMatch(
      /calc\(100vw - var\(--side-open-w\) - var\(--main-min-w, 300px\) - 8px\)/,
    );

    const threeColBlock =
      css.match(
        /\.app\[data-panel\]:not\(\[data-collapsed\]\):not\(\[data-panel-max\]\)\s*\{([^}]*)\}/,
      )?.[1] ?? "";
    expect(threeColBlock).toMatch(
      /calc\(100vw - var\(--panel-min-w, 280px\) - var\(--main-min-w, 300px\) - 8px\)/,
    );

    const collapsedBlock = css.match(/\.app\[data-collapsed\]\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(collapsedBlock).toMatch(/calc\(100vw - var\(--main-min-w, 300px\) - 16px\)/);

    const sideBlock = css.match(/(?:^|\n)\.side\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(sideBlock).toMatch(/bottom:\s*env\(safe-area-inset-bottom,\s*0px\)/);
    expect(sideBlock).toMatch(/width:\s*var\(--side-open-w\)/);

    const mainBlock = css.match(/(?:^|\n)\.main\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(mainBlock).toMatch(/max\(8px,\s*env\(safe-area-inset-bottom,\s*0px\)\)/);
    expect(mainBlock).toMatch(/margin:[^;]*var\(--side-open-w\)/);

    const panelBlock = css.match(/(?:^|\n)\.panel\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(panelBlock).toMatch(/bottom:\s*max\(8px,\s*env\(safe-area-inset-bottom,\s*0px\)\)/);

    // 校验 960px 桌面最小宽度下默认与最宽侧栏均保证主区 >= 300px。
    for (const sidePref of [268, 440]) {
      const sideOpen = Math.max(220, Math.min(sidePref, 960 - 280 - 300 - 8));
      const panelOpen = Math.max(280, Math.min(420, 960 - sideOpen - 300 - 8));
      const mainWidth = 960 - sideOpen - panelOpen - 8;
      expect(mainWidth).toBeGreaterThanOrEqual(300);
    }
  });

  it("BUG-165: index.html 内联 data:image/svg+xml favicon 消除 /favicon.ico 404", () => {
    const html = readFileSync(join(uiRoot, "index.html"), "utf8");
    expect(html).toMatch(/<link[^>]*rel=["']icon["'][^>]*href=["']data:image\/svg\+xml,/i);
  });

  it("BUG-645: mesh-pdf-assets 仅在正式构建成功时复制离线资源", () => {
    const tempRoot = mkdtempSync(join(tmpdir(), "mesh-pdf-plugin-"));
    const outDir = join(tempRoot, "dist");
    try {
      const plugin = getPdfAssetsPlugin();
      const fakeConfig = (command: "build" | "serve") =>
        ({
          command,
          root: tempRoot,
          build: { outDir: "dist" },
        }) as unknown as ResolvedConfig;

      // 开发态关闭时不写入 dist/pdfjs。
      callHook(plugin.configResolved, fakeConfig("serve"));
      callHook(plugin.closeBundle, undefined);
      expect(existsSync(join(outDir, "pdfjs"))).toBe(false);

      // 正式构建报错时不写入残留文件。
      callHook(plugin.configResolved, fakeConfig("build"));
      callHook(plugin.closeBundle, new Error("build failed"));
      expect(existsSync(join(outDir, "pdfjs"))).toBe(false);

      // 正式构建成功时正常写入 pdfjs 资源目录。
      callHook(plugin.closeBundle, undefined);
      expect(existsSync(join(outDir, "pdfjs/cmaps"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/standard_fonts"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/wasm"))).toBe(true);
      expect(existsSync(join(outDir, "pdfjs/iccs"))).toBe(true);
    } finally {
      rmSync(tempRoot, { recursive: true, force: true });
    }
  });
});

describe("更新横幅与状态机回归", () => {
  it("BUG-502: UpdateBanner 错误态重试按钮并发防重入，checkUpdate 仅触发一次", async () => {
    const pending = deferred<{ status: "up_to_date"; current: string }>();
    const checkUpdate = vi.fn(() => pending.promise);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({
        status: "error",
        current: "0.8.46",
        message: "network timeout",
      }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
      checkUpdate,
    });
    await initUpdater(bridge);

    render(<UpdateBanner />);
    const retryBtn = screen.getByRole("button", { name: "重试" }) as HTMLButtonElement;
    fireEvent.click(retryBtn);
    fireEvent.click(retryBtn);
    await act(async () => {
      await Promise.all([checkForUpdates(), checkForUpdates()]);
    });

    expect(checkUpdate).toHaveBeenCalledTimes(1);
    expect(useUpdater.getState().checking).toBe(true);
    expect(screen.getByRole("button", { name: "检查中…" })).toHaveProperty("disabled", true);

    await act(async () => {
      pending.resolve({ status: "up_to_date", current: "0.8.46" });
      await pending.promise;
    });
    expect(useUpdater.getState().checking).toBe(false);
    expect(useUpdater.getState().state).toEqual({ status: "up_to_date", current: "0.8.46" });
  });

  it("BUG-504: onUpdateEvent 新检查周期清理 dismissedVersion，同文案错误重新展示", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({
        status: "error",
        current: "0.8.46",
        message: "network timeout",
      }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
    });
    await initUpdater(bridge);

    render(<UpdateBanner />);
    expect(screen.getByText("检查更新失败：network timeout")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "稍后" }));
    expect(screen.queryByText("检查更新失败：network timeout")).toBeNull();
    expect(useUpdater.getState().dismissedVersion).toBe("network timeout");

    // 同一错误周期内重复推送 available 同版本不强行打扰；新 checking 周期必须清理屏蔽。
    act(() => {
      onUpdateEvent({ status: "checking", current: "0.8.46" });
    });
    expect(useUpdater.getState().dismissedVersion).toBeNull();

    act(() => {
      onUpdateEvent({ status: "error", current: "0.8.46", message: "network timeout" });
    });
    expect(screen.getByText("检查更新失败：network timeout")).toBeTruthy();
  });

  it("BUG-504: 重复推送已忽略的同版本 available 不重置 dismissedVersion", () => {
    useUpdater.setState({
      dismissedVersion: "0.9.0",
      state: { status: "available", current: "0.8.46", version: "0.9.0", notes: null },
    });
    onUpdateEvent({ status: "available", current: "0.8.46", version: "0.9.0", notes: null });
    expect(useUpdater.getState().dismissedVersion).toBe("0.9.0");
  });

  it("BUG-556: installUpdate 进入 downloading/installing 后 reject 复位为 error 并解锁 UI", async () => {
    let failMode: "downloading" | "installing" = "downloading";
    const installUpdate = vi.fn(async () => {
      if (failMode === "downloading") {
        onUpdateEvent({ status: "downloading", current: "0.8.46", version: "0.9.0", percent: 52 });
        throw new Error("socket closed");
      }
      onUpdateEvent({ status: "installing", current: "0.8.46", version: "0.9.0" });
      throw new Error("write denied");
    });
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({
        status: "available",
        current: "0.8.46",
        version: "0.9.0",
        notes: null,
      }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
      installUpdate,
    });
    await initUpdater(bridge);

    render(
      <>
        <UpdateBanner />
        <AboutPage />
      </>,
    );
    fireEvent.click(screen.getAllByRole("button", { name: "立即更新" })[0]!);
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "socket closed",
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("download");
    expect(screen.getByRole("combobox", { name: "更新源" })).toHaveProperty("disabled", false);
    expect(screen.getAllByRole("button", { name: "重试更新" }).length).toBeGreaterThanOrEqual(1);

    failMode = "installing";
    fireEvent.click(screen.getAllByRole("button", { name: "重试更新" })[0]!);
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "write denied",
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("install");
    expect(screen.getByRole("combobox", { name: "更新源" })).toHaveProperty("disabled", false);
  });

  it("BUG-556: checkForUpdates 进入 checking 后 reject 复位为 error 并解锁镜像设置", async () => {
    const checkUpdate = vi.fn(async () => {
      onUpdateEvent({ status: "checking", current: "0.8.46" });
      throw new Error("dns failed");
    });
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
      checkUpdate,
    });
    await initUpdater(bridge);

    render(<AboutPage />);
    fireEvent.click(screen.getByRole("button", { name: "检查更新" }));
    await waitFor(() =>
      expect(useUpdater.getState().state).toEqual({
        status: "error",
        current: "0.8.46",
        message: "dns failed",
      }),
    );
    expect(useUpdater.getState().actionPhase).toBe("check");
    expect(useUpdater.getState().checking).toBe(false);
    expect(screen.getByRole("button", { name: "检查更新" })).toHaveProperty("disabled", false);
    expect(screen.getByRole("combobox", { name: "更新源" })).toHaveProperty("disabled", false);
  });

  it("BUG-556: initUpdater 静默检查进入 checking 后 reject 复位为 idle", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: true }),
      checkUpdate: async () => {
        onUpdateEvent({ status: "checking", current: "0.8.46" });
        throw new Error("offline");
      },
    });
    await initUpdater(bridge);
    expect(useUpdater.getState().state).toEqual({ status: "idle", current: "0.8.46" });
    expect(useUpdater.getState().actionPhase).toBeNull();
  });

  it("BUG-559: 下载失败切同文案检查失败时立即收起确认重启更新条且阻断 installUpdate", async () => {
    const installUpdate = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
      installUpdate,
    });
    await initUpdater(bridge);
    useMesh.setState({
      sessions: [
        makeSession({
          id: "s1",
          title: "运行中任务",
          provider: "claude",
          model: "sonnet",
          status: "running",
        }),
      ],
    });
    act(() => {
      onUpdateEvent({ status: "downloading", current: "0.8.46", version: "0.9.0", percent: 30 });
      onUpdateEvent({ status: "error", current: "0.8.46", message: "network timeout" });
    });

    render(<UpdateBanner />);
    fireEvent.click(screen.getByRole("button", { name: "重试更新" }));
    expect(screen.getByRole("button", { name: "确认重启更新" })).toBeTruthy();

    // 切换为同文案的检查阶段错误后，确认条必须立即消失并切换为「重试」。
    act(() => {
      onUpdateEvent({ status: "checking", current: "0.8.46" });
      onUpdateEvent({ status: "error", current: "0.8.46", message: "network timeout" });
    });
    await waitFor(() => expect(screen.queryByRole("button", { name: "确认重启更新" })).toBeNull());
    expect(screen.getByText("检查更新失败：network timeout")).toBeTruthy();
    expect(screen.getByRole("button", { name: "重试" })).toBeTruthy();
    expect(installUpdate).not.toHaveBeenCalled();
  });
});

describe("选择器回归", () => {
  it("BUG-375: 跨 Agent 草稿期间目标厂商变为不可用后禁用确认切换按钮", () => {
    const session = makeSession({
      id: "draft-unavailable",
      title: "跨厂商草稿",
      provider: "codex",
      model: "gpt-5",
    });
    useMesh.setState({
      providers: PROVIDERS,
      sessions: [session],
      connection: testConnectedState("hub-1", "Hub"),
    });

    render(<ModelMenu session={session} busy={false} />);
    fireEvent.click(screen.getByRole("tab", { name: "Claude Code" }));
    expect(screen.getByRole("button", { name: "确认切换" })).toHaveProperty("disabled", false);

    act(() => {
      useMesh.setState({
        providers: PROVIDERS.map((p) => (p.kind === "claude" ? { ...p, available: false } : p)),
      });
    });
    expect(screen.getByRole("button", { name: "厂商不可用" })).toHaveProperty("disabled", true);
  });

  it("BUG-508: 正式版高于同号预发布版，localOutdated 正确检出落后本机 Hub", async () => {
    expect(compareSemver("0.8.46", "0.8.46-rc.1")).toBeGreaterThan(0);

    const { bridge } = createTestBridge({
      capabilities: { canStartLocalHub: true, canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.8.46" }),
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
    });
    stopConn = startConnection(bridge);
    await initUpdater(bridge);

    let result: ReturnType<typeof useHubStatus>["localOutdated"] = null;
    function Probe() {
      result = useHubStatus().localOutdated;
      return null;
    }

    useMesh.setState({
      hubId: "local-hub",
      hubs: [
        {
          hubId: "local-hub",
          name: "本机 Hub",
          lanUrls: ["ws://127.0.0.1:4200"],
          relayUrl: null,
          networkMode: "lan_only",
        },
      ],
      connection: {
        ...testConnectedState("local-hub", "本机 Hub"),
        server: {
          ...testConnectedState("local-hub", "本机 Hub").server,
          version: "0.8.46-rc.1",
        },
      },
    });
    render(<Probe />);
    expect(result).toEqual({ appVersion: "0.8.46", serverVersion: "0.8.46-rc.1" });
  });
});
