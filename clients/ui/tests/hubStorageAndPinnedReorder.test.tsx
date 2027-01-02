// Hub 存储空间状态/瘦身卡片与侧栏精简/置顶会话拖拽重排综合回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubStorageCleanupResult, HubStorageStats } from "../src/protocol";
import * as rpc from "../src/state/rpc";
import { clearPinnedTop } from "../src/state/sessionIndex";
import { reorderPinned } from "../src/state/sessionOps";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import * as hubStorage from "../src/state/workspace";
import { HubServicePage } from "../src/views/settings/HubPages";
import { StorageCard } from "../src/views/settings/HubServicePage";
import { moveItem, resolveDropIndex } from "../src/views/sidebar/PinnedList";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";

describe("Hub 存储空间状态与 StorageCard", () => {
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

  it("loadHubStorage 与 cleanupHubStorage 正确调用对应 RPC 并解包", async () => {
    const invokeSpy = stubInvoke()
      .mockResolvedValueOnce({ type: "hub_storage", ...sampleStats })
      .mockResolvedValueOnce({
        type: "hub_storage_cleanup",
        reclaimed_bytes: 15 * 1024 * 1024,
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
    expect(cleaned.storage.browser_cache_bytes).toBe(0);
    expect(invokeSpy).toHaveBeenNthCalledWith(2, { type: "cleanup_hub_storage" });
  });

  it("离线时不发起请求且禁用一键瘦身按钮", () => {
    const loadSpy = vi.spyOn(hubStorage, "loadHubStorage");
    useMesh.setState({
      hubId: "h1",
      connection: { state: "disconnected", reason: null },
    });

    render(<StorageCard online={false} />);
    expect(screen.getByText("存储")).toBeTruthy();
    expect(screen.getByRole("button", { name: /^总占用/ })).toHaveProperty("disabled", true);
    const btn = screen.getByRole("button", { name: "清理" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    expect(loadSpy).not.toHaveBeenCalled();
  });

  it("在线时展示分项体积，一键瘦身后更新快照并通过 toast 提示释放体积", async () => {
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
      storage: afterStats,
    };
    const cleanSpy = vi.spyOn(hubStorage, "cleanupHubStorage").mockResolvedValueOnce(cleanupResult);

    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), toasts: [] });

    render(<StorageCard online={true} />);
    await screen.findByText("17.5 MB");
    expect(screen.getByText("15 MB")).toBeTruthy();
    expect(screen.queryByText("浏览器缓存")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /^总占用/ }));
    expect(screen.getByText("浏览器缓存").parentElement?.textContent).toBe("浏览器缓存12 MB");

    fireEvent.click(screen.getByRole("button", { name: "清理" }));
    await waitFor(() => expect(cleanSpy).toHaveBeenCalledTimes(1));
    await screen.findByText("1.5 MB");
    expect(screen.queryByText("15 MB")).toBeNull();
    expect(screen.getByText("浏览器缓存").parentElement?.textContent).toBe("浏览器缓存0 B");
    expect(useMesh.getState().toasts.some((t) => t.text === "已释放 16 MB")).toBe(true);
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
      storage: leanStats,
    });
    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), toasts: [] });

    render(<StorageCard online={true} />);
    await screen.findByText("2 KB");
    fireEvent.click(screen.getByRole("button", { name: "清理" }));
    await waitFor(() =>
      expect(useMesh.getState().toasts.some((t) => t.text === "无可释放缓存")).toBe(true),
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
    await screen.findByText("读取失败");

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(loadSpy).toHaveBeenCalledTimes(2);

    act(() => {
      rpc.bumpHubEpoch();
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2") });
    });
    await screen.findByText("4 KB");

    await act(async () => {
      slowH1.resolve(sampleStats);
      await Promise.resolve();
    });
    expect(screen.queryByText("17.5 MB")).toBeNull();
    expect(screen.getByText("4 KB")).toBeTruthy();
  });

  it("HubServicePage 正常挂载存储空间卡片、数据目录短路径与后台进程总内存", async () => {
    vi.spyOn(hubStorage, "loadHubStorage").mockResolvedValueOnce(sampleStats);
    stubInvoke().mockResolvedValue({ type: "processes", processes: [] });
    useMesh.setState({
      hubId: "h1",
      hubName: "My Hub",
      idleMinutes: 15,
      connection: testConnectedState("h1", "Hub h1", {
        server: testServerInfo("h1", "Hub h1", {
          version: "0.7.2",
          data_dir: "/Users/alice/.meshagent",
          log_path: "/Users/alice/.meshagent/server.log",
        }),
        latencyMs: 5,
      }),
      sessions: [],
      processes: [
        {
          session_id: "s1",
          session_title: "会话 1",
          provider: "codex",
          model: "gpt-5",
          status: "idle",
          pid: 1001,
          memory_bytes: 128 * 1024 * 1024,
          last_active_at: Date.now(),
          started_at: Date.now(),
        },
        {
          session_id: "s2",
          session_title: "会话 2",
          provider: "claude",
          model: "sonnet",
          status: "running",
          pid: 1002,
          memory_bytes: 128 * 1024 * 1024,
          last_active_at: Date.now(),
          started_at: Date.now(),
        },
      ],
    });

    render(<HubServicePage />);
    expect(screen.getByText("~/.meshagent")).toBeTruthy();
    expect(screen.getByText("后台进程 · 2 · 256 MB")).toBeTruthy();
    expect(screen.getByText("存储")).toBeTruthy();
    expect(screen.getByRole("button", { name: "清理" })).toBeTruthy();
    await screen.findByText("17.5 MB");
    expect(screen.getByText("15 MB")).toBeTruthy();
  });
});

describe("侧栏精简与置顶会话拖拽重排", () => {
  const makePinned = (
    id: string,
    title: string,
    pinned_at: number,
    cwd: string | null = "/tmp/proj-a",
  ): Session =>
    testSession({
      id,
      title,
      model: "gpt-5.4",
      cwd,
      permission: "auto",
      pinned_at,
      created_at: 1_000,
      updated_at: 2_000,
    });

  beforeEach(() => {
    resetMeshState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
      sessions: [
        makePinned("p1", "置顶一", 3_000),
        makePinned("p2", "置顶二", 2_000),
        makePinned("p3", "置顶三", 1_000),
        testSession({ id: "n1", title: "普通会话", cwd: "/tmp/proj-a", updated_at: 2_500 }),
      ],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("纯算法正确计算拖拽落点与数组重排", () => {
    expect(resolveDropIndex(0, 45, [20, 60, 100])).toBe(1);
    expect(resolveDropIndex(0, 90, [20, 60, 100])).toBe(2);
    expect(resolveDropIndex(2, -45, [20, 60, 100])).toBe(1);
    expect(resolveDropIndex(2, -90, [20, 60, 100])).toBe(0);
    expect(moveItem(["a", "b", "c"], 0, 2)).toEqual(["b", "c", "a"]);
    expect(moveItem(["a", "b", "c"], 2, 0)).toEqual(["c", "a", "b"]);
  });

  it("移除「项目 / 活跃 / 最近」筛选栏，并通过抓手拖拽与上下键重排置顶顺序", async () => {
    const invokeSpy = stubInvoke().mockResolvedValue({ type: "sessions", sessions: [] });

    const view = render(<Sidebar narrow onCollapse={() => {}} />);

    expect(screen.queryByRole("radio", { name: "项目" })).toBeNull();
    expect(screen.queryByRole("radio", { name: /活跃/ })).toBeNull();
    expect(screen.queryByRole("radio", { name: "最近" })).toBeNull();

    const pinOrder = () =>
      [...view.container.querySelectorAll("[data-pin-id]")].map((el) =>
        el.getAttribute("data-pin-id"),
      );
    expect(pinOrder()).toEqual(["p1", "p2", "p3"]);

    const handle1 = view.container.querySelector('[data-pin-handle="p1"]') as HTMLElement;
    expect(handle1).not.toBeNull();
    fireEvent.keyDown(handle1, { key: "ArrowDown" });
    expect(pinOrder()).toEqual(["p2", "p1", "p3"]);
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenCalledWith({
        type: "reorder_pinned_sessions",
        session_ids: ["p2", "p1", "p3"],
      }),
    );

    const pinEls = [...view.container.querySelectorAll("[data-pin-id]")] as HTMLElement[];
    pinEls.forEach((el, idx) => {
      vi.spyOn(el, "getBoundingClientRect").mockReturnValue({
        x: 0,
        y: idx * 42,
        top: idx * 42,
        bottom: (idx + 1) * 42,
        left: 0,
        right: 300,
        width: 300,
        height: 42,
        toJSON: () => ({}),
      });
    });

    const handle3 = view.container.querySelector('[data-pin-handle="p3"]') as HTMLElement;
    fireEvent.pointerDown(handle3, { pointerId: 1, button: 0, clientX: 10, clientY: 105 });
    fireEvent.pointerMove(window, { pointerId: 1, clientX: 10, clientY: 15 });
    fireEvent.pointerUp(window, { pointerId: 1, clientX: 10, clientY: 15 });

    expect(pinOrder()).toEqual(["p3", "p2", "p1"]);
    await waitFor(() =>
      expect(invokeSpy).toHaveBeenLastCalledWith({
        type: "reorder_pinned_sessions",
        session_ids: ["p3", "p2", "p1"],
      }),
    );
  });

  it("手机长按：松手弹出菜单且不打开会话，按住移动则拖动排序，短按照常打开", () => {
    vi.useFakeTimers();
    try {
      stubInvoke().mockResolvedValue({ type: "sessions", sessions: [] });
      useMesh.setState({ activeId: null });
      const view = render(<Sidebar narrow onCollapse={() => {}} />);
      const items = [...view.container.querySelectorAll<HTMLElement>("[data-pin-id]")];
      items.forEach((el, i) =>
        vi
          .spyOn(el, "getBoundingClientRect")
          .mockReturnValue(DOMRect.fromRect({ y: i * 56, width: 300, height: 56 })),
      );
      const touch = { pointerId: 7, pointerType: "touch", button: 0, clientX: 90 };
      const press = (title: string, holdMs: number, moveTo?: number) => {
        const main = screen.getByText(title).closest("button")!;
        fireEvent.pointerDown(main, { ...touch, clientY: 20 });
        act(() => vi.advanceTimersByTime(holdMs));
        if (moveTo) fireEvent.pointerMove(main, { ...touch, clientY: moveTo });
        fireEvent.pointerUp(main, { ...touch, clientY: moveTo ?? 20 });
        fireEvent.click(main, { detail: 1 });
        act(() => vi.advanceTimersByTime(600));
      };

      press("置顶一", 500);
      expect(screen.getByRole("menuitem", { name: "归档" })).toBeTruthy();
      expect(useMesh.getState().activeId).toBeNull();
      fireEvent.keyDown(document.body, { key: "Escape" });

      press("置顶一", 500, 90);
      expect(screen.queryByRole("menu")).toBeNull();
      expect(
        [...view.container.querySelectorAll<HTMLElement>("[data-pin-id]")].map(
          (el) => el.dataset.pinId,
        ),
      ).toEqual(["p2", "p1", "p3"]);

      press("普通会话", 80);
      expect(screen.queryByRole("menu")).toBeNull();
      expect(useMesh.getState().activeId).toBe("n1");
    } finally {
      vi.useRealTimers();
    }
  });

  it("重排 RPC 失败时自动回滚至原置顶顺序", async () => {
    stubInvoke().mockRejectedValueOnce(new Error("网络异常"));
    const view = render(<Sidebar narrow={false} onCollapse={() => {}} />);

    const handle1 = view.container.querySelector('[data-pin-handle="p1"]') as HTMLElement;
    fireEvent.keyDown(handle1, { key: "ArrowDown" });

    await waitFor(() => {
      const order = [...view.container.querySelectorAll("[data-pin-id]")].map((el) =>
        el.getAttribute("data-pin-id"),
      );
      expect(order).toEqual(["p1", "p2", "p3"]);
    });
    expect(useMesh.getState().sessions.find((s) => s.id === "p1")?.pinned_at).toBe(3_000);
  });

  it("置顶会话展示所属项目名与完整路径提示，无项目显示「无项目」，待审批时第二行不变", () => {
    useMesh.setState({
      sessions: [
        makePinned("p-mesh", "MeshAgent开发", 3_000, "/Users/dev/code/MeshAgent"),
        {
          ...makePinned("p-wait", "DemoApp开发", 2_000, "/Users/dev/code/DemoApp"),
          status: "waiting_approval",
          pending_summary: "等待审批：运行 cargo test",
        },
        makePinned("p-none", "临时讨论", 1_000, null),
        testSession({ id: "n1", title: "分组内会话", cwd: "/Users/dev/code/MeshAgent" }),
      ],
    });

    const view = render(<Sidebar narrow onCollapse={() => {}} />);

    const meshPin = view.container.querySelector('[data-pin-id="p-mesh"]') as HTMLElement;
    expect(meshPin.textContent).toContain("MeshAgent开发");
    expect(meshPin.textContent).toContain("MeshAgent");
    expect(meshPin.querySelector('[title="/Users/dev/code/MeshAgent"]')).not.toBeNull();

    const waitPin = view.container.querySelector('[data-pin-id="p-wait"]') as HTMLElement;
    expect(waitPin.textContent).toContain("DemoApp");
    expect(waitPin.textContent).toContain("待审批");
    expect(waitPin.textContent).not.toContain("cargo test");

    const nonePin = view.container.querySelector('[data-pin-id="p-none"]') as HTMLElement;
    expect(nonePin.textContent).toContain("无项目");

    const normalRow = view.container.querySelector('[data-session-id="n1"]') as HTMLElement;
    expect(normalRow.className).not.toContain("rowSub");
  });

  it("reorderPinned 的单调水位按 hubId 隔离，超前时钟 Hub 不污染其他 Hub", async () => {
    stubInvoke().mockResolvedValue({ type: "sessions", sessions: [] });
    const farFuture = Date.now() + 86_400_000;
    useMesh.setState({
      hubId: "hub-fast",
      sessions: [makePinned("a1", "A1", farFuture), makePinned("a2", "A2", farFuture - 1)],
    });
    await reorderPinned(["a2", "a1"]);
    const fastTop = useMesh.getState().sessions.find((s) => s.id === "a2")?.pinned_at ?? 0;
    expect(fastTop).toBeGreaterThanOrEqual(farFuture);

    useMesh.setState({
      hubId: "hub-normal",
      sessions: [makePinned("b1", "B1", 2_000), makePinned("b2", "B2", 1_000)],
    });
    await reorderPinned(["b2", "b1"]);
    const normalTop = useMesh.getState().sessions.find((s) => s.id === "b2")?.pinned_at ?? 0;
    expect(normalTop).toBeLessThan(farFuture);

    clearPinnedTop("hub-fast");
    useMesh.setState({
      hubId: "hub-fast",
      sessions: [makePinned("a1", "A1", 2_000), makePinned("a2", "A2", 1_000)],
    });
    await reorderPinned(["a2", "a1"]);
    const resetTop = useMesh.getState().sessions.find((s) => s.id === "a2")?.pinned_at ?? 0;
    expect(resetTop).toBeLessThan(farFuture);
  });

  it("后台断线与重连切换期间保持置顶左侧缩进与抓手槽位稳定，不发生左右跳动", () => {
    const invokeSpy = stubInvoke().mockResolvedValue({ type: "sessions", sessions: [] });

    const view = render(<Sidebar narrow onCollapse={() => {}} />);
    const item = () => view.container.querySelector('[data-pin-id="p1"]') as HTMLElement;
    const handle = () =>
      view.container.querySelector('[data-pin-handle="p1"]') as HTMLButtonElement;

    const initialClass = item().className;
    expect(initialClass).toContain("itemDraggable");
    expect(handle().disabled).toBe(false);

    act(() => {
      useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } });
    });
    expect(item().className).toBe(initialClass);
    expect(handle().disabled).toBe(true);
    fireEvent.keyDown(handle(), { key: "ArrowDown" });
    expect(invokeSpy).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "reorder_pinned_sessions" }),
    );

    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    expect(item().className).toBe(initialClass);
    expect(handle().disabled).toBe(true);

    act(() => {
      useMesh.setState({ connection: testConnectedState("hub-1", "本机 Hub") });
    });
    expect(item().className).toBe(initialClass);
    expect(handle().disabled).toBe(false);
  });
});
