// 工作区预览、虚拟滚动、WebTab 合帧节流、RemoteWebView 与 Diff 路径安全回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteBrowserSnapshot } from "../src/protocol";
import * as connection from "../src/state/connection";
import { useDesktopBrowser } from "../src/state/desktopBrowser";
import { fail } from "../src/state/errors";
import { useMesh } from "../src/state/store";
import { RemoteWebView } from "../src/views/workspace/RemoteWebView";
import {
  MAX_VIRTUAL_SCROLL_PX,
  computeAdjustedLineScrollTop,
  computeLineWindow,
  computeRoughLineScrollTop,
} from "../src/views/workspace/VirtualCodeLines";
import { WebTab } from "../src/views/workspace/WebTab";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  isSafeRepoRelativePath,
  repoPathToWorkspacePath,
} from "../src/views/workspace/fileReviewHelpers";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession } from "./fixtures/domain";

let stopConn: (() => void) | null = null;

beforeEach(() => {
  resetMeshState({
    hubId: "hub-1",
    mode: "chat",
    connection: testConnectedState("hub-1", "Hub 1"),
  });
});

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

function makeSnapshot(patch: Partial<RemoteBrowserSnapshot> = {}): RemoteBrowserSnapshot {
  return {
    available: true,
    tabs: [
      {
        id: "tab-1",
        title: "标签一",
        url: "https://one.example.com",
        active: true,
        crashed: false,
      },
    ],
    active_tab_id: "tab-1",
    title: "标签一",
    url: "https://one.example.com",
    mime_type: "image/png",
    image_base64: "AQIDBA==",
    width: 800,
    height: 600,
    captured_at: 1_700_000_000_000,
    ...patch,
  };
}

describe("工作区预览、虚拟滚动与路径安全回归", () => {
  it("FilePreviewPane 对 SVG 强制净化且不创建 blob: URL，并对栅格图片执行白名单与 Base64 校验", () => {
    const createUrlSpy = vi.spyOn(URL, "createObjectURL");
    const dirtySvg =
      '<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><script>alert(2)</script><circle cx="5" cy="5" r="4"/></svg>';

    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={testFile("icon.svg", dirtySvg, { mime_type: "image/svg+xml" })}
        onBack={vi.fn()}
        onRefresh={vi.fn()}
      />,
    );
    expect(createUrlSpy).not.toHaveBeenCalled();
    const img1 = view.getByRole("img", { name: "icon.svg" }) as HTMLImageElement;
    expect(img1.src.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const decoded1 = atob(img1.src.slice("data:image/svg+xml;base64,".length));
    expect(decoded1).toContain("<circle");
    expect(decoded1).not.toMatch(/<script/i);
    expect(decoded1).not.toMatch(/\bonload=/i);

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={{
          ...testFile("b64.svg", "", { mime_type: "image/svg+xml", binary: true }),
          data_base64: btoa(dirtySvg),
        }}
        onBack={vi.fn()}
        onRefresh={vi.fn()}
      />,
    );
    const img2 = view.getByRole("img", { name: "b64.svg" }) as HTMLImageElement;
    const decoded2 = atob(img2.src.slice("data:image/svg+xml;base64,".length));
    expect(decoded2).not.toMatch(/<script/i);

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={{
          ...testFile("bad.png", "", { mime_type: "image/png", binary: true }),
          data_base64: "!!!invalid!!!",
        }}
        onBack={vi.fn()}
        onRefresh={vi.fn()}
      />,
    );
    expect(view.queryByRole("img", { name: "bad.png" })).toBeNull();

    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={{
          ...testFile("ok.png", "", { mime_type: "image/png; charset=binary", binary: true }),
          data_base64: "AQIDBA==",
        }}
        onBack={vi.fn()}
        onRefresh={vi.fn()}
      />,
    );
    expect((view.getByRole("img", { name: "ok.png" }) as HTMLImageElement).src).toBe(
      "data:image/png;base64,AQIDBA==",
    );
  });

  it("injectPreviewBridge 剥离实体混淆、急闭空注释与多种写法的 meta refresh，同时保留脚本字面量", () => {
    const html = [
      "<!doctype html><html><head>",
      '<meta http-equiv="refresh" content="0;url=https://evil.example/?a>b">',
      "<META HTTP-EQUIV = 'Refresh' CONTENT='1;url=https://evil.example'>",
      "<meta http-equiv=refresh content=0>",
      '<meta http-equiv="&#x72;efresh" content="0;url=https://hex-entity.example/">',
      '<meta http-equiv="&#114efresh" content="0;url=https://dec-nosemi.example/">',
      '<meta http-equiv="&Tab;refresh&NewLine;" content="0;url=https://named-entity.example/">',
      '<meta http-equiv="&#114;efresh" content="0;url=https://dec-entity.example/">',
      '<!--><meta http-equiv="refresh" content="0;url=https://abrupt-comment-1.example/">',
      '<!---><meta http-equiv="refresh" content="0;url=https://abrupt-comment-2.example/">',
      '<script>var x = \'<meta http-equiv="refresh" content="0">\';</script>',
      "</head><body>ok</body></html>",
    ].join("");
    const out = injectPreviewBridge(html);
    expect(out).toContain("data-mesh-preview-bridge");
    for (const host of [
      "evil.example",
      "hex-entity.example",
      "dec-nosemi.example",
      "named-entity.example",
      "dec-entity.example",
      "abrupt-comment-1.example",
      "abrupt-comment-2.example",
    ]) {
      expect(out).not.toContain(host);
    }
    expect(out).not.toContain("content=0>");
    expect(out).toContain('var x = \'<meta http-equiv="refresh" content="0">\';');
  });

  it("VirtualCodeLines 超高文件（2M / 5M / 10M 行）比例压缩映射与 delta 缩放精确定位", () => {
    const total = 2_000_000;
    const rowH = 19;
    const viewH = 600;
    const topWin = computeLineWindow(total, 0, viewH, rowH);
    expect(topWin.start).toBe(0);
    expect(topWin.topPx).toBe(0);

    const maxScroll = MAX_VIRTUAL_SCROLL_PX - viewH;
    const bottomWin = computeLineWindow(total, maxScroll, viewH, rowH);
    expect(bottomWin.end).toBe(total - 1);
    expect(bottomWin.bottomPx).toBe(0);
    expect(bottomWin.topPx + (bottomWin.end - bottomWin.start + 1) * rowH).toBeLessThanOrEqual(
      MAX_VIRTUAL_SCROLL_PX + rowH,
    );

    const roughBottom = computeRoughLineScrollTop(total, total, rowH, viewH);
    expect(computeLineWindow(total, roughBottom, viewH, rowH).end).toBe(total - 1);

    // 5M / 10M 行压缩模式下叠加未压缩 DOM delta（如 10 行 = 190px）不得放大跳出视口
    for (const bigTotal of [5_000_000, 10_000_000]) {
      const midScroll = Math.round(maxScroll * 0.5);
      const beforeWin = computeLineWindow(bigTotal, midScroll, viewH, rowH);
      const adjusted = computeAdjustedLineScrollTop(bigTotal, midScroll, 10 * rowH, rowH, viewH);
      const afterWin = computeLineWindow(bigTotal, adjusted, viewH, rowH);
      const shiftedLines = afterWin.start - beforeWin.start;
      expect(shiftedLines).toBeGreaterThanOrEqual(9);
      expect(shiftedLines).toBeLessThanOrEqual(11);
      // 目标行仍位于视口内且靠近中央，不会因 10x~20x 放大而跳飞
      expect(adjusted).toBeLessThanOrEqual(maxScroll);
      expect(adjusted).toBeGreaterThan(midScroll);
      // 超界 delta 被钳制在 [0, maxScroll]
      expect(computeAdjustedLineScrollTop(bigTotal, midScroll, 1e9, rowH, viewH)).toBe(maxScroll);
      expect(computeAdjustedLineScrollTop(bigTotal, midScroll, -1e9, rowH, viewH)).toBe(0);
    }
  });

  it("WebTab 通过轻量浮层计数（而非全树 MutationObserver）响应真实 Dialog 遮罩", async () => {
    const bodyObserveSpy = vi.fn();
    class FakeObserver {
      observe(target: Node) {
        if (target === document.body) bodyObserveSpy();
      }
      disconnect() {}
    }
    vi.stubGlobal("MutationObserver", FakeObserver);
    const setVisible = vi.fn();
    const localHub = testHub("hub-local", "Local");
    const { bridge } = createTestBridge({
      capabilities: { canNativeBrowser: true, canStartLocalHub: true },
      localHubStatus: async () => ({
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "hub-local",
      }),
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
              crashed: false,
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

    const view = render(<WebTab sessionId="s1" active />);
    await waitFor(() => expect(useDesktopBrowser.getState().tabs).toHaveLength(1));
    expect(bodyObserveSpy).not.toHaveBeenCalled();

    const vp = view.container.querySelector('[data-browser-viewport="true"]') as HTMLDivElement;
    vi.spyOn(vp, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 400,
      bottom: 400,
      width: 400,
      height: 400,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    fireEvent(window, new Event("resize"));
    expect(setVisible).toHaveBeenLastCalledWith(true);

    const { pushOverlayMask } = await import("../src/components/overlays");
    let release: (() => void) | null = null;
    act(() => {
      release = pushOverlayMask();
    });
    await waitFor(() => expect(setVisible).toHaveBeenLastCalledWith(false));
    act(() => {
      release?.();
    });
    await waitFor(() => expect(setVisible).toHaveBeenLastCalledWith(true));
    view.unmount();
  });

  it("RemoteWebView 避免 unsupported 手动刷新双发、对齐错位标签并处理破图降级", async () => {
    const s1 = testSession({ id: "s1", status: "idle" });
    let callCount = 0;
    let mode: "unsupported" | "drift" | "bad_b64" | "ok" = "unsupported";
    const { bridge } = createTestBridge({
      capabilities: { platform: "android", canNativeBrowser: false },
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "web_remote_snapshot") {
          callCount += 1;
          if (mode === "unsupported") {
            throw fail("unsupported");
          }
          if (mode === "drift") {
            return {
              type: "web_remote_snapshot",
              ...makeSnapshot({
                tabs: [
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
                ],
                active_tab_id: "tab-1",
              }),
            };
          }
          if (mode === "bad_b64") {
            return {
              type: "web_remote_snapshot",
              ...makeSnapshot({ image_base64: "!!!bad!!!" }),
            };
          }
          return { type: "web_remote_snapshot", ...makeSnapshot() };
        }
        return defaultHubReply(cmd);
      },
    });
    stopConn = connection.startConnection(bridge);
    useMesh.setState({
      hubId: "hub-1",
      sessions: [s1],
      activeId: "s1",
      connection: testConnectedState("hub-1", "Hub 1"),
    });

    render(<RemoteWebView sessionId="s1" active />);
    await waitFor(() => expect(screen.getByText("不支持远程网页")).toBeTruthy());
    expect(callCount).toBe(1);

    // 从 unsupported 手动刷新只应发起 1 次新请求（不得双发）
    mode = "drift";
    fireEvent.click(screen.getByRole("button", { name: "刷新画面" }));
    await waitFor(() => expect(screen.getByRole("img", { name: "标签一" })).toBeTruthy());
    expect(callCount).toBe(2);

    // 切到 tab-2 但服务端返回 active_tab_id=tab-1 的画面时自动对齐而非卡在加载态
    fireEvent.click(screen.getByRole("tab", { name: "标签二" }));
    await waitFor(() => expect(callCount).toBe(3));
    expect(screen.getByRole("img", { name: "标签一" })).toBeTruthy();

    // 图片解码失败时显示降级文案
    const img = screen.getByRole("img", { name: "标签一" });
    fireEvent.error(img);
    expect(screen.getByText("画面解码失败")).toBeTruthy();

    // 非法 base64 不渲染破图 <img>
    mode = "bad_b64";
    fireEvent.click(screen.getByRole("button", { name: "刷新画面" }));
    await waitFor(() => expect(callCount).toBe(4));
    expect(screen.queryByRole("img")).toBeNull();
  });

  it("isSafeRepoRelativePath 与 repoPathToWorkspacePath 拦截路径穿越、绝对前缀", () => {
    for (const bad of [
      "../../etc/passwd",
      "sub/../../../x",
      "/etc/passwd",

      "~/.ssh/id_rsa",
      "a\u0000b",
    ]) {
      expect(isSafeRepoRelativePath(bad)).toBe(false);
      expect(repoPathToWorkspacePath(bad, "sub")).toBe("");
    }
    expect(isSafeRepoRelativePath("C:\\Windows\\win.ini")).toBe(true);
    expect(repoPathToWorkspacePath("A:工作")).toBe("A:工作");
    expect(isSafeRepoRelativePath(" leading.ts")).toBe(true);
    expect(repoPathToWorkspacePath("sub/ trailing.ts ", "sub")).toBe(" trailing.ts ");
    expect(repoPathToWorkspacePath("docs/b.md", "sub")).toBe("../docs/b.md");
  });
});
