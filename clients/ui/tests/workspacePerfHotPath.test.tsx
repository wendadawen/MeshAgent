// R2-Perf-HotPath 与 R3-F 回归单测：大文件历史按需重读/并发返回/失败回填、Git 24 条 LRU、applyCanvasStyle 简分写顺序、WebStage 移动/桌面焦点、auxclick 过滤与 PDF 并发租约。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import { afterEach, describe, expect, it, vi } from "vitest";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { applyCanvasStyle } from "../src/views/workspace/canvas/canvasStyle";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { fileDiffKey, useGitTabState } from "../src/views/workspace/useGitTabState";
import { acquirePage, cleanupIdlePage, releasePage } from "../src/views/workspace/usePdfNavigation";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { WebStage } from "../src/views/workspace/WebStage";
import * as webViewport from "../src/views/workspace/webViewport";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testFile, testSession } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("R2-Perf-HotPath 与 R3-F 工作区回归", () => {
  it("FilesTab 历史栈支持大文件按需重读、可见加载提示、失败回填与同帧连点返回不丢栈", async () => {
    const session = testSession({ id: "s-hist", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-p",
      connection: testConnectedState("hub-p", "Hub"),
      sessions: [session],
    });
    const bigBody = "A".repeat(260 * 1024);
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    let bigReloadGate: ReturnType<typeof deferred<ReturnType<typeof testFile>>> | null = null;
    let failBigReload = false;
    const readSpy = vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, p) => {
      if (p === "big.txt") {
        if (bigReloadGate) return bigReloadGate.promise;
        if (failBigReload) throw new Error("网络断开");
        return testFile("big.txt", bigBody);
      }
      if (p === "small.txt") return testFile("small.txt", "small-body");
      return testFile(p, `${p}-body`);
    });

    render(<FilesTab session={session} active />);

    // 1. 打开大文件 -> 跳转 second -> 返回时重读显示可见加载提示；若失败则回填历史栈不静默丢失
    openWorkspaceFile(session.id, "big.txt");
    await waitFor(() => expect(readSpy).toHaveBeenCalledWith(session.id, "big.txt"));
    openWorkspaceFile(session.id, "second.txt");
    await screen.findByText("second.txt-body");

    readSpy.mockClear();
    bigReloadGate = deferred();
    fireEvent.click(screen.getByTitle("返回上一文件"));
    const statusBar = await screen.findByRole("status");
    expect(statusBar.textContent).toContain("正在读取文件");
    expect(statusBar.closest("[hidden]")).toBeNull();

    // 失败时回填 big.txt，按钮保持「返回上一文件」而非退化为「返回文件树」
    await act(async () => {
      bigReloadGate!.reject(new Error("读取失败"));
      bigReloadGate = null;
      await Promise.resolve();
    });
    await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
    expect(screen.getByTitle("返回上一文件")).toBeTruthy();

    // 重试返回成功
    failBigReload = false;
    fireEvent.click(screen.getByTitle("返回上一文件"));
    await waitFor(() => expect(readSpy).toHaveBeenCalledTimes(2));

    // 2. 同帧连点两次「返回」依次弹出栈顶（[first, mid] 当前在 top -> 一次到 mid，同帧第二次直达 first）
    openWorkspaceFile(session.id, "first.txt");
    await screen.findByText("first.txt-body");
    openWorkspaceFile(session.id, "mid.txt");
    await screen.findByText("mid.txt-body");
    openWorkspaceFile(session.id, "top.txt");
    await screen.findByText("top.txt-body");

    readSpy.mockClear();
    const backBtn = screen.getByTitle("返回上一文件");
    act(() => {
      fireEvent.click(backBtn);
      fireEvent.click(backBtn);
    });
    await screen.findByText("first.txt-body");
    expect(readSpy).not.toHaveBeenCalled();
  });

  it("useGitTabState commitDetails 与 fileDiffCache 遵守 24 条 LRU 上限，命中走函数式更新，切分支清空缓存", async () => {
    const session = testSession({ id: "s-git-lru", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-g",
      connection: testConnectedState("hub-g", "Hub"),
      sessions: [session],
    });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      dirty_dirs: [],
      branches: [
        { name: "main", current: true, remote: false, ahead: 0, behind: 0 },
        { name: "dev", current: false, remote: false, ahead: 0, behind: 0 },
      ],
      commits: [],
    });
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, file) => ({
      sha,
      author: "dev",
      timestamp: 1,
      message: `msg-${sha}`,
      files: file ? [] : [{ path: "a.ts", status: "M", additions: 1, deletions: 0 }],
      diff: file ? `diff --git a/${file} b/${file}\n+${sha}` : "",
      truncated: false,
    }));

    const { result } = renderHook(() => useGitTabState(session, true));
    await waitFor(() => expect(result.current.graph).not.toBeNull());

    for (let i = 1; i <= 26; i += 1) {
      const sha = `sha-${String(i).padStart(2, "0")}`;
      await act(async () => {
        await result.current.openCommit(sha);
      });
      await act(async () => {
        result.current.fetchSingleFileDiff(sha, "a.ts");
        await Promise.resolve();
      });
      await waitFor(() =>
        expect(result.current.fileDiffCache.has(fileDiffKey(sha, "a.ts"))).toBe(true),
      );
    }

    expect(result.current.commitDetails.size).toBe(24);
    expect(result.current.commitDetails.has("sha-01")).toBe(false);
    expect(result.current.commitDetails.has("sha-02")).toBe(false);
    expect(result.current.commitDetails.has("sha-26")).toBe(true);

    expect(result.current.fileDiffCache.size).toBe(24);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-01", "a.ts"))).toBe(false);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-26", "a.ts"))).toBe(true);

    // 命中旧条目刷新热度后，再插入新条目不会误淘汰刚命中的 sha-03
    await act(async () => {
      await result.current.openCommit("sha-03");
      result.current.fetchSingleFileDiff("sha-03", "a.ts");
      await result.current.openCommit("sha-27");
      result.current.fetchSingleFileDiff("sha-27", "a.ts");
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(result.current.fileDiffCache.has(fileDiffKey("sha-27", "a.ts"))).toBe(true),
    );
    expect(result.current.commitDetails.has("sha-03")).toBe(true);
    expect(result.current.commitDetails.has("sha-04")).toBe(false);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-03", "a.ts"))).toBe(true);
    expect(result.current.fileDiffCache.has(fileDiffKey("sha-04", "a.ts"))).toBe(false);

    // 切分支清空两类缓存并退出当前文件 Diff
    act(() => {
      result.current.selectBranch("dev");
    });
    expect(result.current.commitDetails.size).toBe(0);
    expect(result.current.fileDiffCache.size).toBe(0);
    expect(result.current.activeFileDiff).toBeNull();
    expect(useMesh.getState().sessions).toHaveLength(1);
  });

  it("applyCanvasStyle 先移除旧属性再写入新属性，消除 padding 与 paddingTop 双向切换互删", () => {
    const el = document.createElement("div");
    const removeSpy = vi.spyOn(el.style, "removeProperty");

    // 方向一：{ padding: 12 } → { paddingTop: 20 }
    applyCanvasStyle(el, { style: { padding: 12 } });
    expect(removeSpy).not.toHaveBeenCalled();
    expect(el.style.getPropertyValue("padding-top")).toBe("12px");

    applyCanvasStyle(el, { style: { paddingTop: 20 } });
    expect(removeSpy).toHaveBeenCalledExactlyOnceWith("padding");
    expect(el.style.getPropertyValue("padding-top")).toBe("20px");
    expect(el.style.getPropertyValue("padding-bottom")).toBe("");

    // 方向二：{ padding: 12, paddingTop: 20 } → { padding: 12 }
    removeSpy.mockClear();
    applyCanvasStyle(el, { style: { padding: 12, paddingTop: 20 } });
    expect(el.style.getPropertyValue("padding-top")).toBe("20px");
    expect(el.style.getPropertyValue("padding-bottom")).toBe("12px");

    applyCanvasStyle(el, { style: { padding: 12 } });
    expect(removeSpy).toHaveBeenCalledExactlyOnceWith("padding-top");
    expect(el.style.getPropertyValue("padding-top")).toBe("12px");
    expect(el.style.getPropertyValue("padding-bottom")).toBe("12px");
  });

  it("WebStage 移动端不设 tabIndex 且不弹软键盘，桌面端支持 Shift+Tab 逃逸不死循环", async () => {
    vi.stubGlobal(
      "Image",
      class {
        src = "";
        decode() {
          return Promise.resolve();
        }
      },
    );
    vi.spyOn(webViewport, "paintStageCanvas").mockImplementation((_c, _i, z) => z);
    vi.spyOn(webViewport, "clearStageCanvas").mockImplementation(() => undefined);

    // 1. 移动端（无硬件键盘）
    const baseCaps = connection.capabilities();
    const capSpy = vi.spyOn(connection, "capabilities").mockReturnValue({
      ...baseCaps,
      platform: "android",
      hasHardwareKeyboard: false,
    });
    const mobileSink: { current: webViewport.StageFrameSink | null } = { current: null };
    const mobileView = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={{ current: "t-mob" }}
        frameSinkRef={mobileSink}
      />,
    );
    await act(async () => {
      mobileSink.current?.({ base64: "iVBORw0KGgo=", mime: "image/png", width: 400, height: 600 });
    });
    const mobileCanvas = mobileView.getByLabelText("浏览器实况");
    const mobileIme = mobileView.baseElement.querySelector(
      'input[aria-hidden="true"]',
    ) as HTMLInputElement;
    const mobileFocusSpy = vi.spyOn(mobileIme, "focus");
    expect(mobileCanvas.getAttribute("tabindex")).toBeNull();
    fireEvent.focus(mobileCanvas);
    expect(mobileFocusSpy).not.toHaveBeenCalled();
    mobileView.unmount();

    // 2. 桌面端（有硬件键盘）：正向 Tab 转发焦点，反向 Shift+Tab（relatedTarget === ime）放行逃逸
    capSpy.mockReturnValue({
      ...baseCaps,
      platform: "macos",
      hasHardwareKeyboard: true,
    });
    const deskSink: { current: webViewport.StageFrameSink | null } = { current: null };
    const deskView = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={{ current: "t-desk" }}
        frameSinkRef={deskSink}
      />,
    );
    await act(async () => {
      deskSink.current?.({ base64: "iVBORw0KGgo=", mime: "image/png", width: 800, height: 600 });
    });
    const deskCanvas = deskView.getByLabelText("浏览器实况");
    const deskIme = deskView.baseElement.querySelector(
      'input[aria-hidden="true"]',
    ) as HTMLInputElement;
    const deskFocusSpy = vi.spyOn(deskIme, "focus");
    expect(deskCanvas.getAttribute("tabindex")).toBe("0");

    fireEvent.focus(deskCanvas, { relatedTarget: deskIme });
    expect(deskFocusSpy).not.toHaveBeenCalled();

    fireEvent.focus(deskCanvas, { relatedTarget: document.body });
    expect(deskFocusSpy).toHaveBeenCalledWith({ preventScroll: true });
  });

  it("HTML 桥接脚本 auxclick 仅拦截中键（button === 1），放行右键（button === 2）", () => {
    const out = injectPreviewBridge("<!doctype html><head></head><body></body>");
    const match = /<script data-mesh-preview-bridge>([\s\S]*?)<\/script>/.exec(out);
    expect(match?.[1]).toBeTruthy();

    const posted: unknown[] = [];
    const fakeParent = { postMessage: (msg: unknown) => posted.push(msg) };
    const listeners = new Map<string, Array<(e: Event) => void>>();
    const fakeDoc = {
      documentElement: document.createElement("html"),
      addEventListener: (type: string, fn: (e: Event) => void) => {
        const list = listeners.get(type) ?? [];
        list.push(fn);
        listeners.set(type, list);
      },
    };
    const fakeWin = {
      parent: fakeParent,
      scrollX: 0,
      scrollY: 0,
      addEventListener: (type: string, fn: (e: Event) => void) => {
        const list = listeners.get(type) ?? [];
        list.push(fn);
        listeners.set(type, list);
      },
      requestAnimationFrame: (cb: FrameRequestCallback) => {
        cb(0);
        return 1;
      },
      scrollTo: () => undefined,
      open: () => null,
    };
    const run = new Function("window", "document", match![1]!);
    run(fakeWin, fakeDoc);

    const anchor = document.createElement("a");
    anchor.setAttribute("href", "https://example.com/test");
    const fireAux = (button: number) => {
      const ev = new MouseEvent("auxclick", { button, cancelable: true, bubbles: true });
      Object.defineProperty(ev, "target", { value: anchor });
      Object.defineProperty(ev, "composedPath", { value: () => [anchor] });
      for (const fn of listeners.get("auxclick") ?? []) fn(ev);
      return ev;
    };

    const rightEv = fireAux(2);
    expect(rightEv.defaultPrevented).toBe(false);
    expect(posted).toHaveLength(0);

    const middleEv = fireAux(1);
    expect(middleEv.defaultPrevented).toBe(true);
    expect(posted).toEqual([
      { type: "mesh-preview-external-link", href: "https://example.com/test" },
    ]);
  });

  it("PDF 并发 acquirePage 复用单次 getPage、中途释放与 reject 无泄漏，且 cleanup 抛错不崩", async () => {
    // 1. 并发 acquirePage 仅触发 1 次 pdf.getPage，中途全员释放后延迟 resolve 自动 cleanup
    const gate = deferred<{ cleanup: ReturnType<typeof vi.fn> }>();
    const getPage = vi.fn(() => gate.promise);
    const pdf = { getPage } as unknown as PDFDocumentProxy;

    const p1 = acquirePage(pdf, 1);
    const p2 = acquirePage(pdf, 1);
    expect(getPage).toHaveBeenCalledTimes(1);

    // 模拟在 getPage 完成前全部引用释放（refs 归零移除表项）
    releasePage(pdf, 1, false);
    releasePage(pdf, 1, false);

    const cleanupSpy = vi.fn(() => {
      throw new Error("already destroyed");
    });
    gate.resolve({ cleanup: cleanupSpy });
    await Promise.all([p1, p2]);
    expect(cleanupSpy).toHaveBeenCalledTimes(1);

    // 2. getPage reject 时双调用方均抛错且彻底清理表项，后续重试可正常获取
    const failGate = deferred<{ cleanup: ReturnType<typeof vi.fn> }>();
    const retryProxy = { cleanup: vi.fn() };
    getPage.mockImplementationOnce(() => failGate.promise).mockResolvedValueOnce(retryProxy);
    const f1 = acquirePage(pdf, 2);
    const f2 = acquirePage(pdf, 2);
    failGate.reject(new Error("corrupt page"));
    await expect(f1).rejects.toThrow("corrupt page");
    await expect(f2).rejects.toThrow("corrupt page");

    const ok = await acquirePage(pdf, 2);
    expect(ok).toBe(retryProxy);
    releasePage(pdf, 2, true);
    cleanupIdlePage(pdf, 2);
    expect(retryProxy.cleanup).toHaveBeenCalledTimes(1);
  });
});
