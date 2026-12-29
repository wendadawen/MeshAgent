// Hub 存储空间状态封装与「存储空间」卡片组件测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { HubStorageCleanupResult, HubStorageStats } from "../src/protocol";
import * as hubStorage from "../src/state/hubStorage";
import * as rpc from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import { HubServicePage } from "../src/views/settings/HubPages";
import { StorageCard } from "../src/views/settings/StorageCard";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { deferred } from "./fixtures/domain";

const sampleStats: HubStorageStats = {
  db_bytes: 2 * 1024 * 1024,
  browser_cache_bytes: 12 * 1024 * 1024,
  browser_output_bytes: 3 * 1024 * 1024,
  logs_bytes: 512 * 1024,
  other_bytes: 1024,
  total_bytes: 17 * 1024 * 1024 + 512 * 1024 + 1024,
};

const makeConnected = (hubId: string) =>
  testConnectedState(hubId, `Hub ${hubId}`, {
    server: testServerInfo(hubId, `Hub ${hubId}`, {
      version: "0.7.2",
      data_dir: "/tmp/mesh",
      log_path: "/tmp/mesh/server.log",
    }),
    latencyMs: 5,
  });

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useMesh.setState({ toasts: [] });
});

describe("hubStorage state helpers", () => {
  it("loadHubStorage 与 cleanupHubStorage 正确调用对应 RPC 并解包", async () => {
    const invokeSpy = vi
      .spyOn(rpc, "invoke")
      .mockResolvedValueOnce({
        type: "hub_storage",
        ...sampleStats,
      })
      .mockResolvedValueOnce({
        type: "hub_storage_cleanup",
        reclaimed_bytes: 15 * 1024 * 1024,
        purged_zombie_sessions: 2,
        storage: {
          ...sampleStats,
          browser_cache_bytes: 0,
          browser_output_bytes: 0,
          total_bytes: 2 * 1024 * 1024 + 512 * 1024 + 1024,
        },
      });

    const loaded = await hubStorage.loadHubStorage();
    expect(loaded).toEqual(sampleStats);
    expect(invokeSpy).toHaveBeenNthCalledWith(1, { type: "get_hub_storage" });

    const cleaned = await hubStorage.cleanupHubStorage();
    expect(cleaned.reclaimed_bytes).toBe(15 * 1024 * 1024);
    expect(cleaned.purged_zombie_sessions).toBe(2);
    expect(cleaned.storage.browser_cache_bytes).toBe(0);
    expect(invokeSpy).toHaveBeenNthCalledWith(2, { type: "cleanup_hub_storage" });
  });
});

describe("StorageCard", () => {
  it("离线时不发起请求且禁用一键瘦身按钮", () => {
    const loadSpy = vi.spyOn(hubStorage, "loadHubStorage");
    useMesh.setState({
      hubId: "h1",
      connection: { state: "disconnected", reason: null },
    });

    render(<StorageCard online={false} />);
    expect(screen.getByText("存储空间")).toBeTruthy();
    expect(screen.getByText("连接 Hub 后可查看占用与清理")).toBeTruthy();
    const btn = screen.getByRole("button", { name: "一键瘦身" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    expect(loadSpy).not.toHaveBeenCalled();
  });

  it("在线时展示分项体积，一键瘦身后更新快照并通过 toast 提示释放体积与清理僵尸会话", async () => {
    vi.spyOn(hubStorage, "loadHubStorage").mockResolvedValueOnce(sampleStats);
    const afterStats: HubStorageStats = {
      db_bytes: 1024 * 1024,
      browser_cache_bytes: 0,
      browser_output_bytes: 0,
      logs_bytes: 512 * 1024,
      other_bytes: 1024,
      total_bytes: 1024 * 1024 + 512 * 1024 + 1024,
    };
    const cleanupResult: HubStorageCleanupResult = {
      reclaimed_bytes: 16 * 1024 * 1024,
      purged_zombie_sessions: 3,
      storage: afterStats,
    };
    const cleanSpy = vi.spyOn(hubStorage, "cleanupHubStorage").mockResolvedValueOnce(cleanupResult);

    useMesh.setState({
      hubId: "h1",
      connection: makeConnected("h1"),
      toasts: [],
    });

    render(<StorageCard online={true} />);
    await screen.findByText("17.5 MB");
    expect(
      screen.getByText(
        "数据库 2.0 MB · 浏览器缓存 12.0 MB · 网页快照 3.0 MB · 日志 512.0 KB · 附件及其他 1.0 KB",
      ),
    ).toBeTruthy();
    expect(screen.getByText("仅清理缓存与网页快照并压缩数据库，保留对话与网页登录态")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "一键瘦身" }));
    await waitFor(() => expect(cleanSpy).toHaveBeenCalledTimes(1));
    await screen.findByText("1.5 MB");
    expect(
      screen.getByText(
        "数据库 1.0 MB · 浏览器缓存 0 B · 网页快照 0 B · 日志 512.0 KB · 附件及其他 1.0 KB",
      ),
    ).toBeTruthy();
    expect(
      useMesh.getState().toasts.some((t) => t.text === "已释放 16.0 MB · 清理 3 条无效会话"),
    ).toBe(true);
  });

  it("释放 0 字节时 toast 提示无需清理", async () => {
    const leanStats: HubStorageStats = {
      db_bytes: 1024,
      browser_cache_bytes: 0,
      browser_output_bytes: 0,
      logs_bytes: 1024,
      other_bytes: 0,
      total_bytes: 2048,
    };
    vi.spyOn(hubStorage, "loadHubStorage").mockResolvedValueOnce(leanStats);
    vi.spyOn(hubStorage, "cleanupHubStorage").mockResolvedValueOnce({
      reclaimed_bytes: 0,
      purged_zombie_sessions: 0,
      storage: leanStats,
    });
    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), toasts: [] });

    render(<StorageCard online={true} />);
    await screen.findByText("2.0 KB");
    fireEvent.click(screen.getByRole("button", { name: "一键瘦身" }));
    await waitFor(() =>
      expect(useMesh.getState().toasts.some((t) => t.text === "已完成清理，无多余缓存可释放")).toBe(
        true,
      ),
    );
  });

  it("读取失败时展示重试按钮，切换 Hub 时旧回包不覆盖新 Hub 数据", async () => {
    const slowH1 = deferred<HubStorageStats>();
    const h2Stats: HubStorageStats = {
      db_bytes: 1024,
      browser_cache_bytes: 2048,
      browser_output_bytes: 0,
      logs_bytes: 1024,
      other_bytes: 0,
      total_bytes: 4096,
    };
    const loadSpy = vi
      .spyOn(hubStorage, "loadHubStorage")
      .mockRejectedValueOnce(new Error("boom"))
      .mockImplementationOnce(() => slowH1.promise)
      .mockResolvedValueOnce(h2Stats);

    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), toasts: [] });
    render(<StorageCard online={true} />);
    await screen.findByText("读取存储占用失败");

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(loadSpy).toHaveBeenCalledTimes(2);

    act(() => {
      rpc.bumpHubEpoch();
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2") });
    });
    await screen.findByText("4.0 KB");

    await act(async () => {
      slowH1.resolve(sampleStats);
      await Promise.resolve();
    });
    expect(screen.queryByText("17.5 MB")).toBeNull();
    expect(screen.getByText("4.0 KB")).toBeTruthy();
  });

  it("HubServicePage 正常挂载存储空间卡片", async () => {
    vi.spyOn(hubStorage, "loadHubStorage").mockResolvedValueOnce(sampleStats);
    vi.spyOn(rpc, "invoke").mockResolvedValue({ type: "processes", processes: [] });
    useMesh.setState({
      hubId: "h1",
      hubName: "My Hub",
      idleMinutes: 15,
      connection: makeConnected("h1"),
      sessions: [],
      processes: [],
    });

    render(<HubServicePage />);
    expect(screen.getByText("存储空间")).toBeTruthy();
    expect(screen.getByRole("button", { name: "一键瘦身" })).toBeTruthy();
    await screen.findByText("17.5 MB");
  });
});
