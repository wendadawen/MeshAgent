// 壳层导航与工作区保活回归：全局返回栈优先级、断点切换防跃升、隐藏 PDF 防幽灵拦截、窄屏工作区保活与桌面端最大化快捷键隔离。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import * as connection from "../src/state/connection";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import type { FileContent } from "../src/state/types";
import { setNarrowView, togglePanel } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { AppShell } from "../src/views/AppShell";
import { ChatView } from "../src/views/chat/ChatView";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { testCaps, testConnectedState } from "./fixtures/bridge";
import {
  flushMicrotasks,
  resetMeshState,
  testSession,
  testTask,
  testTimeline,
} from "./fixtures/domain";
import { createPdfTextLayerMock, stubMatchMedia } from "./fixtures/stubs";
import { stubInvoke } from "./fixtures/invoke";

const pdfMock = vi.hoisted(() => {
  const TextLayer = vi.fn();
  const getPage = vi.fn(async () => ({
    getViewport: ({ scale }: { scale: number }) => ({
      width: 600 * scale,
      height: 800 * scale,
      scale,
    }),
    render: () => ({ promise: Promise.resolve(), cancel: vi.fn() }),
    getTextContent: async () => ({ items: [{ str: "alpha beta" }] }),
    cleanup: vi.fn(),
  }));
  return {
    TextLayer,
    getPage,
    getOutline: vi.fn(async () => [{ title: "概览", dest: [0] }]),
    destroy: vi.fn(async () => undefined),
    docDestroy: vi.fn(async () => undefined),
  };
});

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: {},
  TextLayer: pdfMock.TextLayer,
  getDocument: () => ({
    promise: Promise.resolve({
      numPages: 1,
      getPage: pdfMock.getPage,
      getOutline: pdfMock.getOutline,
      destroy: pdfMock.docDestroy,
    }),
    destroy: pdfMock.destroy,
  }),
}));

function makeDynamicMatchMedia(initialNarrow: boolean) {
  let narrow = initialNarrow;
  const listeners = new Set<() => void>();
  vi.stubGlobal("matchMedia", (query: string) => ({
    media: query,
    get matches() {
      return query.includes("max-width") ? narrow : false;
    },
    addEventListener: (_type: string, fn: () => void) => listeners.add(fn),
    removeEventListener: (_type: string, fn: () => void) => listeners.delete(fn),
  }));
  return {
    setNarrow(next: boolean) {
      narrow = next;
      act(() => {
        for (const fn of [...listeners]) fn();
      });
    },
  };
}

beforeEach(() => {
  window.localStorage.clear();
  pdfMock.TextLayer.mockImplementation(createPdfTextLayerMock());
  stubMatchMedia(false);
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps());
  usePrefs.setState({ sideCollapsed: false, panelExpanded: false, panelMaximized: false });
  resetMeshState({
    hubId: "hub-b6",
    connection: testConnectedState("hub-b6", "Hub B6", { latestSeq: 0, latencyMs: 1 }),
    providers: PROVIDERS,
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("返回栈优先级、断点稳定性与隐藏 PDF 防幽灵拦截", () => {
  it("窗口跨窄屏断点切换不导致 AppShell/ChatView 跃升栈顶，严格按 modal > overlay > view > shell 退栈", () => {
    const media = makeDynamicMatchMedia(false);
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      narrowView: "chat",
      timelines: { [s1.id]: testTimeline([]) },
    });

    render(<AppShell />);

    fireEvent.click(screen.getByTitle("搜索当前会话"));
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();

    const viewBack = vi.fn(() => true);
    const offView = registerBackHandler(viewBack, BACK_PRIORITY.view);

    try {
      media.setNarrow(true);
      fireEvent.keyDown(window, { key: "k", metaKey: true });
      expect(screen.getByRole("dialog")).toBeTruthy();

      // 1) modal(3) 优先关闭 QuickSwitcher
      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();
      expect(useMesh.getState().narrowView).toBe("chat");

      // 2) overlay(2) 优先关闭对话搜索栏，不被断点切换后的 AppShell(0) 抢走
      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(screen.queryByLabelText("搜索当前会话")).toBeNull();
      expect(viewBack).not.toHaveBeenCalled();
      expect(useMesh.getState().narrowView).toBe("chat");

      // 3) view(1) 优先于 AppShell(0)
      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(viewBack).toHaveBeenCalledTimes(1);
      offView();

      // 4) shell(0) 最后将窄屏从 chat 退回 list
      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(useMesh.getState().narrowView).toBe("list");
    } finally {
      offView();
    }
  });

  it.each([
    [
      "顶部箭头",
      () => fireEvent.click(document.querySelector('main header button[title="返回"]')!),
    ],
    ["系统返回", () => act(() => void dispatchBack())],
  ])("手机打开子会话后，%s回到打开它的地方：协作列表原位、对话或首页", async (_name, back) => {
    makeDynamicMatchMedia(true);
    stubInvoke().mockRejectedValue(new Error("离线"));
    const parent = testSession({ id: "p", title: "主会话甲" });
    const kids = ["k1", "k2"].map((id) =>
      testSession({ id, title: `子会话 ${id}`, parent_id: "p", status: "running" }),
    );
    useMesh.setState({
      sessions: [parent, ...kids],
      activeId: "p",
      narrowView: "panel",
      panels: { p: { open: true, tab: "collab" } },
      timelines: { p: testTimeline([]), k1: testTimeline([]), k2: testTimeline([]) },
    });
    const view = render(<AppShell />);
    const where = () => {
      const s = useMesh.getState();
      return s.narrowView === "list" ? "list" : `${s.activeId}:${s.narrowView}`;
    };
    const list = () => view.container.querySelector<HTMLElement>('[class*="paneBody"]')!;
    const openChild = (id: string) =>
      fireEvent.click(list().querySelector(`[data-collab-child="${id}"] button`)!);

    await screen.findByLabelText("协作列表视图");
    list().scrollTop = 180;
    fireEvent.scroll(list());
    for (const id of ["k1", "k2"]) {
      openChild(id);
      expect(where()).toBe(`${id}:chat`);
      back();
      expect(where()).toBe("p:panel");
      await screen.findByLabelText("协作列表视图");
      expect(list().scrollTop).toBe(180);
    }

    // 从首页直接点开子会话：返回首页。中途点标题上方的主会话名，返回时先回子会话，不来回打转。
    act(() => setNarrowView("list"));
    fireEvent.click(view.container.querySelector('aside [data-session-id="k1"] button')!);
    expect(where()).toBe("k1:chat");
    fireEvent.click(screen.getByRole("button", { name: "返回主会话" }));
    expect(where()).toBe("p:chat");
    back();
    expect(where()).toBe("k1:chat");
    back();
    expect(where()).toBe("list");
  });

  it("FilePreviewPane 向 PdfPreview 透传 active，隐藏标签页下 PDF 目录/搜索绝不吞返回键", async () => {
    vi.spyOn(connection, "capabilities").mockReturnValue(
      testCaps({ platform: "android", hasHardwareKeyboard: false }),
    );
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: vi.fn() }) as unknown as CanvasRenderingContext2D,
    );

    const pdfFile: FileContent = {
      path: "manual.pdf",
      content: "",
      size: 128,
      truncated: false,
      binary: true,
      mime_type: "application/pdf",
      data_base64: "JVBERi0=",
    };
    const onBack = vi.fn();
    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={pdfFile}
        active
        onBack={onBack}
        onRefresh={() => undefined}
      />,
    );

    fireEvent.click(await view.findByTitle("文档目录"));
    fireEvent.click(view.getByTitle("搜索 PDF"));
    expect(view.getByLabelText("PDF 目录大纲")).toBeTruthy();
    expect(view.getByLabelText("在 PDF 中查找")).toBeTruthy();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={pdfFile}
        active={false}
        onBack={onBack}
        onRefresh={() => undefined}
      />,
    );
    act(() => {
      expect(dispatchBack()).toBe(false);
    });
    expect(onBack).not.toHaveBeenCalled();
    expect(view.getByLabelText("在 PDF 中查找")).toBeTruthy();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={pdfFile}
        active
        onBack={onBack}
        onRefresh={() => undefined}
      />,
    );
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(view.queryByLabelText("在 PDF 中查找")).toBeNull();
    expect(view.getByLabelText("PDF 目录大纲")).toBeTruthy();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(view.queryByLabelText("PDF 目录大纲")).toBeNull();
    expect(onBack).not.toHaveBeenCalled();

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(onBack).toHaveBeenCalledTimes(1);
  });
});

describe("窄屏工作区保活与桌面端最大化快捷键隔离", () => {
  it("窄屏离开工作区不卸载 Workspace，保留展开态并在离屏期停用返回拦截与日志轮询", async () => {
    stubMatchMedia(true);
    const s1 = testSession({ id: "s1", cwd: "/repo" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      narrowView: "chat",
      timelines: { [s1.id]: testTimeline([]) },
    });

    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async (_sid, rel) => ({
      path: rel ?? "",
      entries: rel
        ? [{ name: "index.ts", path: "src/index.ts", is_dir: false, size: 10 }]
        : [{ name: "src", path: "src", is_dir: true, size: 0 }],
    }));
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue({
      path: "src/index.ts",
      content: "export const ok = 1;\n",
      size: 21,
      truncated: false,
      binary: false,
      mime_type: null,
      data_base64: null,
    });
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([
      testTask({ id: "bg-1", name: "后台编译", status: "running" }),
    ]);
    const readLogSpy = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockResolvedValue({ task_id: "bg-1", log: "compiling...", truncated: false });

    const { container } = render(<AppShell />);
    const panelAside = container.querySelector('[data-workspace-panel="true"]') as HTMLElement;
    expect(panelAside.children.item(1)?.childElementCount ?? 0).toBe(0);

    // 窄屏打开工作区：等待 lazy Workspace 挂载完成，展开目录并打开文件预览。
    act(() => {
      togglePanel(s1.id, true);
    });
    fireEvent.click(await screen.findByText("src"));
    fireEvent.click(await screen.findByText("index.ts"));
    await waitFor(() => expect(container.querySelector("[data-code-line]")).not.toBeNull());
    expect(useMesh.getState().narrowView).toBe("panel");
    expect(panelAside.hasAttribute("inert")).toBe(false);

    // 启用假定时器验证任务日志轮询与离屏零后台消耗
    vi.useFakeTimers();
    fireEvent.click(screen.getByRole("tab", { name: "任务" }));
    await act(() => flushMicrotasks(3));
    fireEvent.click(screen.getByText("后台编译"));
    await act(() => flushMicrotasks(3));
    expect(readLogSpy.mock.calls.length).toBeGreaterThanOrEqual(1);

    // 按系统返回离开工作区回 chat：Workspace 不卸载但外层置 inert
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    await act(() => flushMicrotasks(3));
    expect(useMesh.getState().narrowView).toBe("chat");
    expect(panelAside.hasAttribute("inert")).toBe(true);

    // 离屏期切回任务标签推进 8 秒：零后台日志轮询
    act(() => {
      useMesh.setState((st) => ({
        panels: { ...st.panels, [s1.id]: { ...st.panels[s1.id]!, tab: "tasks" } },
      }));
    });
    const callsBeforeIdleWait = readLogSpy.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(8_000);
    });
    expect(readLogSpy.mock.calls.length).toBe(callsBeforeIdleWait);

    // 离屏期切回文件标签，再次按返回键直接从 chat 退回 list，不被离屏 FilePreviewPane 吞掉
    act(() => {
      useMesh.setState((st) => ({
        panels: { ...st.panels, [s1.id]: { ...st.panels[s1.id]!, tab: "files" } },
      }));
    });
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(useMesh.getState().narrowView).toBe("list");

    // 重新进入工作区：此前打开的 src/index.ts 审阅上下文与目录展开态均完整保留
    act(() => {
      togglePanel(s1.id, true);
    });
    expect(container.querySelector('[data-path-breadcrumbs][title="src/index.ts"]')).not.toBeNull();
  });

  it("桌面端工作区展开且最大化时忽略全局 Cmd/Ctrl+F，不穿透打开被遮挡的对话搜索栏", () => {
    const s1 = testSession({ id: "s1" });
    useMesh.setState({
      sessions: [s1],
      activeId: s1.id,
      mode: "chat",
      panels: { [s1.id]: { open: true, tab: "files" } },
      timelines: { [s1.id]: testTimeline([]) },
    });
    usePrefs.setState({ panelExpanded: true, panelMaximized: true });

    render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);

    const blockedEv = new KeyboardEvent("keydown", {
      key: "f",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      window.dispatchEvent(blockedEv);
    });
    expect(blockedEv.defaultPrevented).toBe(false);
    expect(screen.queryByLabelText("搜索当前会话")).toBeNull();

    act(() => {
      usePrefs.setState({ panelMaximized: false });
    });
    const allowedEv = new KeyboardEvent("keydown", {
      key: "f",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      window.dispatchEvent(allowedEv);
    });
    expect(allowedEv.defaultPrevented).toBe(true);
    expect(screen.getByLabelText("搜索当前会话")).toBeTruthy();
  });
});
