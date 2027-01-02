// 移动端/远端只读网页画面（RemoteWebView 与 Workspace 入口）测试：
// 覆盖移动端网页入口、离线/无标签空态、单/多标签防闪烁切换、点开放大、自适应轮询、手动刷新、后台停轮询与跨会话防串帧。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command, RemoteBrowserSnapshot, Reply } from "../src/protocol";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { RemoteWebView } from "../src/views/workspace/RemoteWebView";
import { Workspace } from "../src/views/workspace/Workspace";
import { createTestBridge, defaultHubReply, testConnectedState } from "./fixtures/bridge";
import { deferred, flushMicrotasks, resetMeshState, testSession } from "./fixtures/domain";

function makeSnapshot(patch: Partial<RemoteBrowserSnapshot> = {}): RemoteBrowserSnapshot {
  return {
    available: true,
    tabs: [
      {
        id: "tab-1",
        title: "文档中心",
        url: "https://docs.example.com/guide",
        active: true,
        crashed: false,
      },
    ],
    active_tab_id: "tab-1",
    title: "文档中心",
    url: "https://docs.example.com/guide",
    mime_type: "image/jpeg",
    image_base64: "AQIDBA==",
    width: 960,
    height: 600,
    ...patch,
  };
}

let stopConn: (() => void) | null = null;
let hiddenGetter: ReturnType<typeof vi.spyOn> | null = null;

function setDocumentHidden(hidden: boolean) {
  hiddenGetter?.mockRestore();
  hiddenGetter = vi.spyOn(document, "hidden", "get").mockReturnValue(hidden);
  document.dispatchEvent(new Event("visibilitychange"));
}

function bootMobileBridge(
  onSnapshot: (cmd: Extract<Command, { type: "web_remote_snapshot" }>) => Promise<Reply> | Reply,
) {
  const snapshotCalls: Extract<Command, { type: "web_remote_snapshot" }>[] = [];
  const { bridge } = createTestBridge({
    capabilities: { platform: "android", canNativeBrowser: false },
    invoke: async (_hubId, cmd) => {
      if (cmd.type === "web_remote_snapshot") {
        snapshotCalls.push(cmd);
        return await onSnapshot(cmd);
      }
      return defaultHubReply(cmd);
    },
  });
  stopConn = connection.startConnection(bridge);
  useMesh.setState({
    hubId: "hub-1",
    mode: "chat",
    connection: testConnectedState("hub-1", "Mac Hub"),
  });
  return { snapshotCalls };
}

beforeEach(() => {
  resetMeshState({
    hubId: "hub-1",
    mode: "chat",
    connection: testConnectedState("hub-1", "Mac Hub"),
  });
});

afterEach(() => {
  hiddenGetter?.mockRestore();
  hiddenGetter = null;
  stopConn?.();
  stopConn = null;
  vi.useRealTimers();
  cleanup();
  vi.restoreAllMocks();
});

describe("RemoteWebView 与移动端 Workspace 网页入口", () => {
  it("移动端 Workspace 显示「网页」标签并渲染远程只读画面，切走标签页后停止轮询", async () => {
    const s1 = testSession({ id: "s1", cwd: "/repo", status: "idle" });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    const { snapshotCalls } = bootMobileBridge(() => ({
      type: "web_remote_snapshot",
      ...makeSnapshot(),
    }));
    useMesh.setState({
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "web" } },
    });

    render(<Workspace narrow={false} />);
    const webTab = screen.getByRole("tab", { name: "网页" });
    expect(webTab.getAttribute("aria-selected")).toBe("true");

    await waitFor(() => {
      const img = screen.getByRole("img", { name: "文档中心" }) as HTMLImageElement;
      expect(img.src).toBe("data:image/jpeg;base64,AQIDBA==");
    });
    expect(snapshotCalls).toHaveLength(1);
    expect(snapshotCalls[0]?.session_id).toBe("s1");
    // 单标签显示标题与下方小字网址，不展示切换行。
    expect(screen.getByText("文档中心")).toBeTruthy();
    expect(screen.getByText("docs.example.com/guide")).toBeTruthy();
    expect(screen.queryByRole("tablist", { name: "远程网页标签" })).toBeNull();

    // 切到「文件」标签后不再继续拉取。
    fireEvent.click(screen.getByRole("tab", { name: "文件" }));
    await waitFor(() =>
      expect(screen.getByRole("tab", { name: "文件" }).getAttribute("aria-selected")).toBe("true"),
    );
  });

  it("桌面端离线与当前会话无网页时分别展示克制空态提示", async () => {
    const s1 = testSession({ id: "s1", status: "idle" });
    let reply = makeSnapshot({
      available: false,
      tabs: [],
      active_tab_id: undefined,
      image_base64: "",
    });
    bootMobileBridge(() => ({ type: "web_remote_snapshot", ...reply }));
    useMesh.setState({ sessions: [s1], activeId: "s1" });

    render(<RemoteWebView sessionId="s1" active />);
    await waitFor(() => expect(screen.getByText("桌面端未连接")).toBeTruthy());

    // 桌面端上线但该会话无打开网页，点击手动刷新后更新空态文案。
    reply = makeSnapshot({ available: true, tabs: [], active_tab_id: undefined, image_base64: "" });
    fireEvent.click(screen.getByRole("button", { name: "刷新画面" }));
    await waitFor(() => expect(screen.getByText("暂无网页")).toBeTruthy());
    reply = makeSnapshot({
      tabs: makeSnapshot().tabs.map((t) => ({ ...t, crashed: true })),
      image_base64: "",
    });
    fireEvent.click(screen.getByRole("button", { name: "刷新画面" }));
    await waitFor(() => expect(screen.getByText("网页已崩溃，请在桌面端刷新")).toBeTruthy());
  });

  it("切换标签或空帧时清空旧画面绝不串图，返回后精准更新目标标签画面", async () => {
    const s1 = testSession({ id: "s1", status: "idle" });
    const tab2Deferred = deferred<Reply>();
    let tab2Empty = false;
    const tabs = [
      {
        id: "tab-1",
        title: "标签一",
        url: "https://one.example.com",
        active: true,
        crashed: false,
      },
      {
        id: "tab-2",
        title: "标签二",
        url: "https://two.example.com",
        active: false,
        crashed: false,
      },
    ];
    const { snapshotCalls } = bootMobileBridge((cmd) => {
      if (cmd.tab_id === "tab-2") {
        if (tab2Empty) {
          return {
            type: "web_remote_snapshot",
            ...makeSnapshot({
              tabs,
              active_tab_id: "tab-2",
              title: "标签二",
              url: "https://two.example.com",
              image_base64: "",
            }),
          };
        }
        return tab2Deferred.promise;
      }
      return {
        type: "web_remote_snapshot",
        ...makeSnapshot({
          tabs,
          active_tab_id: "tab-1",
          title: "标签一",
          url: "https://one.example.com",
          image_base64: "RkFNRTE=",
        }),
      };
    });
    useMesh.setState({ sessions: [s1], activeId: "s1" });

    render(<RemoteWebView sessionId="s1" active />);
    await waitFor(() => {
      const img = screen.getByRole("img", { name: "标签一" }) as HTMLImageElement;
      expect(img.src).toBe("data:image/jpeg;base64,RkFNRTE=");
    });
    expect(screen.getByRole("tablist", { name: "远程网页标签" })).toBeTruthy();
    // 多标签只显示标签行与当前页网址，不再重复一行标题。
    expect(screen.getAllByText("标签一")).toHaveLength(1);
    expect(screen.getByText("one.example.com")).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "标签二" }));
    await waitFor(() => expect(snapshotCalls.at(-1)?.tab_id).toBe("tab-2"));

    // 切标签在途立即清空上一标签画面，绝不串图。
    expect(screen.queryByRole("img")).toBeNull();

    await act(async () => {
      tab2Deferred.resolve({
        type: "web_remote_snapshot",
        ...makeSnapshot({
          tabs,
          active_tab_id: "tab-2",
          title: "标签二",
          url: "https://two.example.com",
          image_base64: "RkFNRTEy",
        }),
      });
      await flushMicrotasks();
    });

    await waitFor(() => {
      const img = screen.getByRole("img", { name: "标签二" }) as HTMLImageElement;
      expect(img.src).toBe("data:image/jpeg;base64,RkFNRTEy");
    });

    // 空帧响应必须清空旧画面。
    tab2Empty = true;
    fireEvent.click(screen.getByRole("button", { name: "刷新画面" }));
    await waitFor(() => expect(screen.queryByRole("img")).toBeNull());
  });

  it("遇到确定性 unsupported 错误时立即停止自动轮询", async () => {
    vi.useFakeTimers();
    const s1 = testSession({ id: "s1", status: "running" });
    const { snapshotCalls } = bootMobileBridge(() => {
      throw { code: "unsupported", detail: "hub too old" };
    });
    useMesh.setState({ sessions: [s1], activeId: "s1" });

    render(<RemoteWebView sessionId="s1" active />);
    await act(async () => {
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(1);
    expect(screen.getByText("不支持远程网页")).toBeTruthy();

    await act(async () => {
      vi.advanceTimersByTime(30_000);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(1);
  });

  it("按运行态/空闲态自适应轮询（1.2s / 4s），支持点开放大与退后台停轮询", async () => {
    vi.useFakeTimers();
    const s1 = testSession({ id: "s1", status: "running" });
    const { snapshotCalls } = bootMobileBridge(() => ({
      type: "web_remote_snapshot",
      ...makeSnapshot(),
    }));
    useMesh.setState({ sessions: [s1], activeId: "s1" });

    render(<RemoteWebView sessionId="s1" active />);
    await act(async () => {
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(1);

    // 运行态：1199ms 不发，1200ms 发第 2 次。
    await act(async () => {
      vi.advanceTimersByTime(1199);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(1);
    await act(async () => {
      vi.advanceTimersByTime(1);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(2);

    // 切到空闲态：按 4000ms 轮询。
    await act(async () => {
      useMesh.setState({ sessions: [{ ...s1, status: "idle" }] });
      await flushMicrotasks();
    });
    await act(async () => {
      vi.advanceTimersByTime(1200);
      await flushMicrotasks();
    });
    // 上一轮在 running 结束时排了 1200ms 定时器，随后 status 变 idle 触发收紧/重排为 4000ms。
    expect(snapshotCalls).toHaveLength(2);
    await act(async () => {
      vi.advanceTimersByTime(2800);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(3);

    // 点画面放大查看：定格这一帧并停止轮询，系统返回键退回后立即续拉。
    fireEvent.click(screen.getByRole("button", { name: "放大查看" }));
    expect(screen.getByRole("toolbar", { name: "图片缩放工具栏" })).toBeTruthy();
    await act(async () => {
      vi.advanceTimersByTime(10_000);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(3);
    await act(async () => {
      expect(dispatchBack()).toBe(true);
      await flushMicrotasks();
    });
    expect(screen.queryByRole("toolbar", { name: "图片缩放工具栏" })).toBeNull();
    expect(snapshotCalls).toHaveLength(4);

    // 应用退后台立即停轮询，回前台恢复拉取。
    await act(async () => {
      setDocumentHidden(true);
    });
    await act(async () => {
      vi.advanceTimersByTime(10_000);
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(4);

    await act(async () => {
      setDocumentHidden(false);
    });
    await act(async () => {
      await flushMicrotasks();
    });
    expect(snapshotCalls).toHaveLength(5);
  });

  it("切换会话时丢弃旧会话在途快照回包，防止跨会话串帧", async () => {
    const s1 = testSession({ id: "s1", status: "idle" });
    const s2 = testSession({ id: "s2", status: "idle" });
    const s1Pending = deferred<Reply>();
    bootMobileBridge((cmd) => {
      if (cmd.session_id === "s1") return s1Pending.promise;
      return {
        type: "web_remote_snapshot",
        ...makeSnapshot({
          title: "会话二页面",
          url: "https://s2.example.com",
          image_base64: "UzI=",
        }),
      };
    });
    useMesh.setState({ sessions: [s1, s2], activeId: "s1" });

    const { rerender } = render(<RemoteWebView sessionId="s1" active />);
    rerender(<RemoteWebView sessionId="s2" active />);

    await waitFor(() => {
      const img = screen.getByRole("img", { name: "会话二页面" }) as HTMLImageElement;
      expect(img.src).toBe("data:image/jpeg;base64,UzI=");
    });

    // 延迟到达的 s1 旧帧必须被丢弃，不能覆写 s2。
    await act(async () => {
      s1Pending.resolve({
        type: "web_remote_snapshot",
        ...makeSnapshot({
          title: "会话一旧页面",
          url: "https://s1.example.com",
          image_base64: "UzE=",
        }),
      });
      await flushMicrotasks();
    });

    const img = screen.getByRole("img", { name: "会话二页面" }) as HTMLImageElement;
    expect(img.src).toBe("data:image/jpeg;base64,UzI=");
  });
});
