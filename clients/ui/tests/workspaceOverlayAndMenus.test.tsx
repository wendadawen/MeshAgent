// 工作区浮层与菜单回归：WebTab 隐藏态零观察、CodeOutlinePopover IME 与 rAF 清理、QuickFileOpen 视口与右键菜单。
// QuickFileOpen 可视视口适配、FileContextMenu 捕获监听与遮挡自动关闭。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { OutlineSymbol } from "../src/lib/codeOutline";
import * as connection from "../src/state/connection";
import { useDesktopBrowser } from "../src/state/desktopBrowser";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { CodeOutlinePopover } from "../src/views/workspace/CodeOutlinePopover";
import { FileContextMenu } from "../src/views/workspace/FileContextMenu";
import { QuickFileOpen } from "../src/views/workspace/QuickFileOpen";
import { HubMenu } from "../src/views/sidebar/SidebarMenus";
import { WebTab } from "../src/views/workspace/WebTab";
import { createTestBridge, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

let stopConn: (() => void) | null = null;

afterEach(() => {
  stopConn?.();
  stopConn = null;
  useDesktopBrowser.setState({
    tabs: [],
    activeId: null,
    activeSessionId: null,
    activeBySession: {},
    visible: false,
    overlayCount: 0,
  });
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function makeSymbols(count: number): OutlineSymbol[] {
  return Array.from({ length: count }, (_, idx) => ({
    name: `sym_${idx + 1}`,
    kind: "fn",
    line: idx + 1,
    depth: 0,
  }));
}

describe("工作区浮层、大纲与右键菜单回归", () => {
  it("WebTab 在隐藏态或无标签时不挂载 MutationObserver 与全局 scroll 捕获监听", async () => {
    const observations: Array<{ options?: MutationObserverInit; disconnected: boolean }> = [];
    class FakeObserver {
      private record: { options?: MutationObserverInit; disconnected: boolean } | null = null;
      observe(_target: Node, options?: MutationObserverInit) {
        this.record = { options, disconnected: false };
        observations.push(this.record);
      }
      disconnect() {
        if (this.record) this.record.disconnected = true;
      }
    }
    vi.stubGlobal("MutationObserver", FakeObserver);
    const webTabObservers = () =>
      observations.filter((item) =>
        item.options?.attributeFilter?.includes("data-fullscreen-overlay"),
      );
    const addSpy = vi.spyOn(window, "addEventListener");
    const hasScrollListener = () => addSpy.mock.calls.some(([type]) => type === "scroll");
    const localHub = testHub("hub-local", "Local");
    const setVisible = vi.fn();
    const { bridge } = createTestBridge({
      capabilities: { canNativeBrowser: true },
      listHubs: async () => [localHub],
      getHubState: async () => testConnectedState("hub-local", "Local"),
      browser: {
        getState: async () => ({
          tabs: [
            {
              id: "t1",
              sessionId: "s1",
              title: "Demo",
              url: "https://example.com",
              loading: false,
              canGoBack: false,
              canGoForward: false,
            },
          ],
          activeId: "t1",
          visible: false,
        }),
        subscribe: () => () => undefined,
        setBounds: () => undefined,
        setVisible,
        createTab: async () => "t1",
        closeTab: async () => undefined,
        activateTab: async () => undefined,
        navigate: async () => undefined,
        navAction: async () => undefined,
        toggleDevTools: async () => undefined,
        closeAllTabs: async () => undefined,
      },
    });
    resetMeshState({
      hubId: "hub-local",
      hubs: [localHub],
      connection: testConnectedState("hub-local", "Local"),
      mode: "chat",
    });
    stopConn = connection.startConnection(bridge);

    const view = render(<WebTab sessionId="s1" active={false} />);
    await waitFor(() => expect(useDesktopBrowser.getState().tabs).toHaveLength(1));
    expect(webTabObservers()).toHaveLength(0);
    expect(hasScrollListener()).toBe(false);

    view.rerender(<WebTab sessionId="s1" active />);
    await waitFor(() => expect(webTabObservers()).toHaveLength(1));
    await waitFor(() => expect(hasScrollListener()).toBe(true));

    // 切回隐藏态时立即断开观察者
    view.rerender(<WebTab sessionId="s1" active={false} />);
    await waitFor(() => expect(webTabObservers()[0]?.disconnected).toBe(true));
    view.unmount();
  });

  it("CodeOutlinePopover 经 useCompositionGuard 拦截 IME 尾帧 Enter 并在卸载/关闭时取消 rAF", () => {
    const cancelSpy = vi.spyOn(window, "cancelAnimationFrame");
    let rafSeq = 100;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation(() => ++rafSeq);
    const onSelect = vi.fn();
    const onClose = vi.fn();
    const anchorRef = { current: document.createElement("div") };

    const view = render(
      <CodeOutlinePopover
        symbols={makeSymbols(10)}
        open
        onClose={onClose}
        onSelect={onSelect}
        anchorRef={anchorRef}
      />,
    );
    const input = screen.getByLabelText("筛选符号");
    // WKWebView 场景：Process/229 不置位 composingKeyAtRef，compositionend 尾帧 Enter 不应误提交
    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: "Process", keyCode: 229 });
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onSelect).not.toHaveBeenCalled();

    // 组词态直接补发的 keyCode 229 Enter 同样拦截
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(onSelect).not.toHaveBeenCalled();

    view.rerender(
      <CodeOutlinePopover
        symbols={makeSymbols(10)}
        open={false}
        onClose={onClose}
        onSelect={onSelect}
        anchorRef={anchorRef}
      />,
    );
    expect(cancelSpy).toHaveBeenCalledWith(101);
  });

  it("CodeOutlinePopover 少于 8 个符号时聚焦首个选项按钮，上下键与 Enter 正常跳转", async () => {
    const onSelect = vi.fn();
    const onClose = vi.fn();
    const anchorRef = { current: document.createElement("div") };

    render(
      <CodeOutlinePopover
        symbols={makeSymbols(4)}
        open
        onClose={onClose}
        onSelect={onSelect}
        anchorRef={anchorRef}
      />,
    );
    expect(screen.queryByLabelText("筛选符号")).toBeNull();
    const options = screen.getAllByRole("option");
    await waitFor(() => expect(document.activeElement).toBe(options[0]));

    fireEvent.keyDown(options[0]!, { key: "ArrowDown" });
    expect(options[1]!.getAttribute("aria-selected")).toBe("true");
    fireEvent.keyDown(options[0]!, { key: "ArrowUp" });
    expect(options[0]!.getAttribute("aria-selected")).toBe("true");
    fireEvent.keyDown(options[0]!, { key: "ArrowDown" });
    fireEvent.keyDown(options[0]!, { key: "Enter" });
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(onSelect).toHaveBeenCalledWith(2);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("QuickFileOpen 绑定 visualViewport 的 --ovl-top 与 --ovl-h CSS 变量", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    const listeners = new Map<string, () => void>();
    const fakeVv = {
      height: 360,
      offsetTop: 40,
      addEventListener: (k: string, cb: () => void) => listeners.set(k, cb),
      removeEventListener: (k: string) => listeners.delete(k),
    };
    const origVv = window.visualViewport;
    Object.defineProperty(window, "visualViewport", { value: fakeVv, configurable: true });
    try {
      useMesh.setState({
        hubId: "hub-1",
        connection: testConnectedState("hub-1", "Hub"),
      });
      render(<QuickFileOpen open sessionId="s1" hubId="hub-1" onClose={vi.fn()} />);
      const dialog = await screen.findByRole("dialog", { name: "快速打开文件" });
      const ovl = dialog.parentElement as HTMLElement;
      expect(ovl.style.getPropertyValue("--ovl-top")).toBe("40px");
      expect(ovl.style.getPropertyValue("--ovl-h")).toBe("360px");
    } finally {
      Object.defineProperty(window, "visualViewport", { value: origVv, configurable: true });
    }
  });

  it("FileContextMenu 使用捕获阶段 pointerdown 关闭，且被新挂载 dialog 遮挡时自动收起", async () => {
    const onClose1 = vi.fn();
    const blocker = document.createElement("button");
    const stopBubble = (e: Event) => e.stopPropagation();
    blocker.addEventListener("pointerdown", stopBubble);
    document.body.appendChild(blocker);

    const view1 = render(
      <FileContextMenu
        menu={{ entry: { name: "a.ts", path: "a.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={onClose1}
        onCopyPath={vi.fn()}
        onInsertRef={vi.fn()}
      />,
    );
    fireEvent.pointerDown(blocker);
    expect(onClose1).toHaveBeenCalledTimes(1);
    view1.unmount();
    blocker.remove();

    const onClose2 = vi.fn();
    render(
      <FileContextMenu
        menu={{ entry: { name: "b.ts", path: "b.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={onClose2}
        onCopyPath={vi.fn()}
        onInsertRef={vi.fn()}
      />,
    );
    const dlg = document.createElement("div");
    dlg.setAttribute("role", "dialog");
    act(() => {
      document.body.appendChild(dlg);
    });
    await waitFor(() => expect(onClose2).toHaveBeenCalledTimes(1));
    dlg.remove();
  });

  it("FileContextMenu 绑定所属 [data-workspace-panel] 为锚点，面板置 hidden 或 inert 时自动收起", async () => {
    const onCloseHidden = vi.fn();
    const panel = document.createElement("div");
    panel.setAttribute("data-workspace-panel", "true");
    const trigger = document.createElement("button");
    const host1 = document.createElement("div");
    const host2 = document.createElement("div");
    panel.appendChild(trigger);
    panel.appendChild(host1);
    panel.appendChild(host2);
    document.body.appendChild(panel);
    trigger.focus();

    const view1 = render(
      <FileContextMenu
        menu={{ entry: { name: "c.ts", path: "c.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={onCloseHidden}
        onCopyPath={vi.fn()}
        onInsertRef={vi.fn()}
      />,
      { container: host1 },
    );
    act(() => {
      panel.setAttribute("hidden", "");
    });
    await waitFor(() => expect(onCloseHidden).toHaveBeenCalledTimes(1));
    view1.unmount();

    panel.removeAttribute("hidden");
    trigger.focus();
    const onCloseInert = vi.fn();
    const view2 = render(
      <FileContextMenu
        menu={{ entry: { name: "d.ts", path: "d.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={onCloseInert}
        onCopyPath={vi.fn()}
        onInsertRef={vi.fn()}
      />,
      { container: host2 },
    );
    act(() => {
      panel.setAttribute("inert", "");
    });
    await waitFor(() => expect(onCloseInert).toHaveBeenCalledTimes(1));
    view2.unmount();
    panel.remove();
  });

  it("HubMenu 点外部只收起不穿透下方会话；窄屏底部抽屉点遮罩不提前卸载且不重开触发器", () => {
    resetMeshState();
    const onSessionClick = vi.fn();
    useMesh.setState({
      hubId: "h1",
      hubName: "Tencent-Hub",
      hubs: [
        { hubId: "h1", name: "Tencent-Hub", lanUrls: [], relayUrl: null, networkMode: "auto" },
      ],
    });
    const tap = (el: Element, pointerId: number) => {
      const m = { bubbles: true, pointerType: "mouse", pointerId, button: 0 };
      fireEvent(el, new PointerEvent("pointerdown", m));
      fireEvent(el, new PointerEvent("pointerup", m));
      fireEvent(el, new PointerEvent("click", { ...m, detail: 1 }));
    };
    const desk = render(
      <div>
        <HubMenu />
        <button type="button" onClick={onSessionClick}>
          某会话
        </button>
      </div>,
    );
    const hubBtn = screen.getByRole("button", { name: /切换 Hub：Tencent-Hub/ });
    fireEvent.click(hubBtn);
    expect(screen.getByRole("menu", { name: "切换 Hub" })).toBeTruthy();
    tap(screen.getByRole("button", { name: "某会话" }), 1);
    expect(screen.queryByRole("menu", { name: "切换 Hub" })).toBeNull();
    expect(onSessionClick).not.toHaveBeenCalled();

    fireEvent.click(hubBtn);
    tap(hubBtn, 2);
    expect(screen.queryByRole("menu", { name: "切换 Hub" })).toBeNull();
    desk.unmount();

    const origMM = window.matchMedia;
    const noop = vi.fn();
    vi.spyOn(window, "matchMedia").mockImplementation(
      (q: string) =>
        ({
          matches: q.includes("max-width"),
          media: q,
          addEventListener: noop,
          removeEventListener: noop,
        }) as unknown as MediaQueryList,
    );
    try {
      const mob = render(<HubMenu />);
      fireEvent.click(screen.getByRole("button", { name: /切换 Hub：Tencent-Hub/ }));
      const backdrop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
      fireEvent(
        backdrop,
        new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch", pointerId: 5 }),
      );
      expect(screen.getByRole("dialog", { name: "切换 Hub" })).toBeTruthy();
      fireEvent.click(backdrop);
      expect(screen.queryByRole("dialog", { name: "切换 Hub" })).toBeNull();
      mob.unmount();
    } finally {
      window.matchMedia = origMM;
    }
  });
});
