// 侧栏精简（去除筛选栏）与置顶会话拖拽/键盘重排测试：覆盖乐观重排、RPC 落盘、防误触打开与失败回滚。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as connection from "../src/state/connection";
import { clearPinnedTop } from "../src/state/sessionIndex";
import { reorderPinned } from "../src/state/sessionOps";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import { moveItem, resolveDropIndex } from "../src/views/sidebar/PinnedList";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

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

describe("侧栏精简与置顶会话拖拽重排", () => {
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
    const invokeSpy = vi
      .spyOn(connection, "invoke")
      .mockResolvedValue({ type: "sessions", sessions: [] });

    const view = render(<Sidebar narrow onCollapse={() => {}} />);

    // 不再渲染三段筛选条
    expect(screen.queryByRole("radio", { name: "项目" })).toBeNull();
    expect(screen.queryByRole("radio", { name: /活跃/ })).toBeNull();
    expect(screen.queryByRole("radio", { name: "最近" })).toBeNull();

    const pinOrder = () =>
      [...view.container.querySelectorAll("[data-pin-id]")].map((el) =>
        el.getAttribute("data-pin-id"),
      );
    expect(pinOrder()).toEqual(["p1", "p2", "p3"]);

    // 1. 抓手键盘下移：把 p1 移到第二位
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

    // 2. 指针拖拽抓手：把第三位 p3 拖回首位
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

  it("重排 RPC 失败时自动回滚至原置顶顺序", async () => {
    vi.spyOn(connection, "invoke").mockRejectedValueOnce(new Error("网络异常"));
    const view = render(<Sidebar narrow={false} onCollapse={() => {}} />);

    const handle1 = view.container.querySelector('[data-pin-handle="p1"]') as HTMLElement;
    fireEvent.keyDown(handle1, { key: "ArrowDown" });

    // 先乐观变更为 [p2, p1, p3]，失败后自动回滚为 [p1, p2, p3]
    await waitFor(() => {
      const order = [...view.container.querySelectorAll("[data-pin-id]")].map((el) =>
        el.getAttribute("data-pin-id"),
      );
      expect(order).toEqual(["p1", "p2", "p3"]);
    });
    expect(useMesh.getState().sessions.find((s) => s.id === "p1")?.pinned_at).toBe(3_000);
  });

  it("置顶会话展示所属项目名与完整路径提示，无项目显示「无项目」，待审批时与审批摘要同行展示", () => {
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
    expect(waitPin.textContent).toContain("等待审批：运行 cargo test");

    const nonePin = view.container.querySelector('[data-pin-id="p-none"]') as HTMLElement;
    expect(nonePin.textContent).toContain("无项目");

    // 项目分组内普通会话不重复渲染项目副标题，保持紧凑单行。
    const normalRow = view.container.querySelector('[data-session-id="n1"]') as HTMLElement;
    expect(normalRow.className).not.toContain("rowSub");
  });

  it("reorderPinned 的单调水位按 hubId 隔离，超前时钟 Hub 不污染其他 Hub", async () => {
    vi.spyOn(connection, "invoke").mockResolvedValue({ type: "sessions", sessions: [] });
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
    const invokeSpy = vi
      .spyOn(connection, "invoke")
      .mockResolvedValue({ type: "sessions", sessions: [] });

    const view = render(<Sidebar narrow onCollapse={() => {}} />);
    const item = () => view.container.querySelector('[data-pin-id="p1"]') as HTMLElement;
    const handle = () =>
      view.container.querySelector('[data-pin-handle="p1"]') as HTMLButtonElement;

    const initialClass = item().className;
    expect(initialClass).toContain("itemDraggable");
    expect(handle().disabled).toBe(false);

    // 切后台触发 reconnecting / disconnected：缩进类与抓手槽位保持不变，仅禁用拖拽交互。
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

    // 恢复连接后保持完全一致的排版类名并立即恢复可排序。
    act(() => {
      useMesh.setState({ connection: testConnectedState("hub-1", "本机 Hub") });
    });
    expect(item().className).toBe(initialClass);
    expect(handle().disabled).toBe(false);
  });
});
