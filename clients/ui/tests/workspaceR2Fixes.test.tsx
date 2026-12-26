// R2-F 工作区修复回归单测：HTML5 注入状态机、桥接脚本、双缓冲与外链门控、CDP 串行解绑、PDF 共享租约、Markdown U+0130、Canvas、FileTree、WebStage 与全屏焦点。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command } from "../src/protocol";
import { dispatchBack } from "../src/state/back";
import { useMesh } from "../src/state/store";
import type { PanelTabItem } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import CanvasPreview from "../src/views/workspace/canvas/CanvasPreview";
import { canvasCss } from "../src/views/workspace/canvas/canvasStyle";
import type { CanvasReply, CanvasRequest } from "../src/views/workspace/canvas/types";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { FileTree } from "../src/views/workspace/FileTree";
import {
  HtmlDoubleBuffer,
  sanitizeExternalPreviewUrl,
} from "../src/views/workspace/HtmlDoubleBuffer";
import {
  MD_SEARCH_ACTIVE_HIGHLIGHT,
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  collectCrossNodeMatches,
} from "../src/views/workspace/markdownHighlight";
import { acquirePage, cleanupIdlePage, releasePage } from "../src/views/workspace/usePdfNavigation";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { WebOverlayDialogs } from "../src/views/workspace/WebOverlayDialogs";
import { WebStage } from "../src/views/workspace/WebStage";
import { WebTab } from "../src/views/workspace/WebTab";
import * as webViewport from "../src/views/workspace/webViewport";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testFile, testSession } from "./fixtures/domain";
import { bootMockBridge, stubWebStage, testWebTarget } from "./fixtures/stubs";

describe("P0-1 & P0-2: HTML 预览桥接注入状态机与 composedPath 对齐", () => {
  it("非引号属性值与属性名内含引号时不误吞后续标签或截断脚本", () => {
    const html1 = "<head x=1'><script>const a = 1;</script></head>";
    const out1 = injectPreviewBridge(html1);
    const bridgeIdx1 = out1.indexOf("data-mesh-preview-bridge");
    expect(bridgeIdx1).toBeGreaterThan(out1.indexOf("<head x=1'>"));
    expect(bridgeIdx1).toBeLessThan(out1.indexOf("<script>const a = 1;</script></head>"));
    expect(out1).toContain("<script>const a = 1;</script></head>");

    const html2 = "<html title=Bob's><head></head><script>const s='a>b';</script>";
    const out2 = injectPreviewBridge(html2);
    const headEnd2 = out2.indexOf("<head>") + "<head>".length;
    expect(out2.slice(headEnd2)).toMatch(
      /^<meta http-equiv="Content-Security-Policy"[^>]*><style data-mesh-preview-theme>/,
    );
    expect(out2).toContain("</head><script>const s='a>b';</script>");

    const html3 = "<head data-a = \"x>y\" data-b='p>q'><title>OK</title></head>";
    const out3 = injectPreviewBridge(html3);
    const openEnd3 = out3.indexOf("<title>OK</title></head>");
    expect(out3.indexOf("data-mesh-preview-bridge")).toBeLessThan(openEnd3);
    expect(out3.indexOf("data-mesh-preview-bridge")).toBeGreaterThan(out3.indexOf("data-b='p>q'>"));
  });

  it("Blob 桥接脚本包含 composedPath/isNav/findLink 且已移除 #mesh-theme= 死分支", () => {
    const out = injectPreviewBridge("<!doctype html><html><head></head><body></body></html>");
    expect(out).toContain("composedPath");
    expect(out).toContain("function isNav(");
    expect(out).toContain("function findLink(");
    expect(out).not.toContain("#mesh-theme=");
  });
});

describe("P1-3 & 红队 P2-1: HtmlDoubleBuffer 切屏校验与凭据钓鱼链接拦截", () => {
  let seq = 0;

  beforeEach(() => {
    seq = 0;
    vi.spyOn(URL, "createObjectURL").mockImplementation(() => `blob:r2-${++seq}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("拒绝带 username/password 的钓鱼外链，并在未 onLoad 或 source 为 null 时拒绝提前切屏", async () => {
    expect(sanitizeExternalPreviewUrl("https://trusted.com@evil.com")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://user:pass@evil.com/x")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://safe.example.com/ok")).toBe(
      "https://safe.example.com/ok",
    );

    const view = render(
      <HtmlDoubleBuffer
        title="t.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const frame1 = view.container.querySelector(
      'iframe[data-buffer-role="active"]',
    ) as HTMLIFrameElement;
    const win1 = { postMessage: vi.fn() } as unknown as Window;
    Object.defineProperty(frame1, "contentWindow", { value: win1, configurable: true });
    fireEvent.load(frame1);

    // 上报带凭据钓鱼链接应被阻断且无打开按钮
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: win1,
          data: { type: "mesh-preview-external-link", href: "https://trusted.com@evil.com" },
        }),
      );
    });
    expect(view.getByText(/已阻止不安全链接/)).toBeTruthy();
    expect(view.queryByRole("button", { name: "打开链接" })).toBeNull();

    // 切到 V2：standby 尚未 onLoad 时，伪造 source: null 或 standbyWin 的回执均不能提前切屏
    view.rerender(
      <HtmlDoubleBuffer
        title="t.html"
        html="<h1>V2</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const standby = view.container.querySelector(
      'iframe[data-buffer-role="standby"]',
    ) as HTMLIFrameElement;
    const standbyWin = { postMessage: vi.fn() } as unknown as Window;
    Object.defineProperty(standby, "contentWindow", { value: standbyWin, configurable: true });

    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: null,
          data: { type: "mesh-preview-scroll-restored" },
        }),
      );
      window.dispatchEvent(
        new MessageEvent("message", {
          source: standbyWin,
          data: { type: "mesh-preview-scroll-restored" },
        }),
      );
      await new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
    });
    expect(
      view.container.querySelector('iframe[data-buffer-role="active"]')?.getAttribute("src"),
    ).toBe("blob:r2-1");
  });
});

describe("P1-4 & P1-5 & P2: CDP 模块级串行 detach、单调 tabId、浮层复位与 Canvas 焦点转发", () => {
  let stopConnection: (() => void) | null = null;

  afterEach(() => {
    cleanup();
    stopConnection?.();
    stopConnection = null;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("跨实例切换网页标签严格等待前实例 detach 完成，且同毫秒生成唯一 tabId", async () => {
    stubWebStage();
    const detachGate = deferred<void>();
    const order: string[] = [];
    const attachedIds: string[] = [];
    vi.spyOn(Date, "now").mockReturnValue(1_700_000_000_000);

    const boot = await bootMockBridge({
      mesh: { panels: {}, mode: "chat", toasts: [] },
      wrapBridge: (b) => {
        const rawInvoke = b.invoke.bind(b);
        vi.spyOn(b, "invoke").mockImplementation(async (hubId, cmd: Command) => {
          if (cmd.type === "web_cdp_attach") {
            order.push(`attach:${cmd.tab_id}`);
            attachedIds.push(cmd.tab_id);
          } else if (cmd.type === "web_cdp_detach") {
            order.push(`detach-start:${cmd.tab_id}`);
            await detachGate.promise;
            order.push(`detach-end:${cmd.tab_id}`);
          }
          return rawInvoke(hubId, cmd);
        });
      },
    });
    stopConnection = boot.stop;
    const session = boot.sessions[0]!;
    const tabA: PanelTabItem = {
      id: "web:a",
      title: "A",
      cdpPort: 9222,
      cdpTarget: testWebTarget("t-a", "A", "https://a.example.com"),
    };
    const tabB: PanelTabItem = {
      id: "web:b",
      title: "B",
      cdpPort: 9222,
      cdpTarget: testWebTarget("t-b", "B", "https://b.example.com"),
    };

    const viewA = render(<WebTab key="a" session={session} tab={tabA} />);
    await waitFor(() => expect(attachedIds).toHaveLength(1));

    // 卸载 A（detach 挂起），同时挂载全新实例 B
    viewA.unmount();
    render(<WebTab key="b" session={session} tab={tabB} />);
    await act(async () => {
      await Promise.resolve();
    });
    // detach 尚未完成前，B 绝不能抢先 attach
    expect(attachedIds).toHaveLength(1);

    await act(async () => {
      detachGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(attachedIds).toHaveLength(2));
    expect(attachedIds[0]).not.toBe(attachedIds[1]);
    expect(order.indexOf(`detach-end:${attachedIds[0]}`)).toBeLessThan(
      order.indexOf(`attach:${attachedIds[1]}`),
    );
  });

  it("connectTarget 失败时清理待挂浮层，selectMenu 在 busy 态禁用关闭并拦截 Escape/Back", async () => {
    stubWebStage();
    const attachGate = deferred<void>();
    let pendingTab = "";
    const boot = await bootMockBridge({
      mesh: { panels: {}, mode: "chat", toasts: [] },
      wrapBridge: (b) => {
        const rawInvoke = b.invoke.bind(b);
        vi.spyOn(b, "invoke").mockImplementation(async (hubId, cmd: Command) => {
          if (cmd.type === "web_cdp_attach") {
            pendingTab = cmd.tab_id;
            await attachGate.promise;
            throw { code: "browser_connection", detail: "failed" };
          }
          return rawInvoke(hubId, cmd);
        });
      },
    });
    stopConnection = boot.stop;
    const session = boot.sessions[0]!;
    const tab: PanelTabItem = {
      id: "web:fail",
      title: "Fail",
      cdpPort: 9222,
      cdpTarget: testWebTarget("t-fail", "Fail", "https://fail.example.com"),
    };

    const view = render(<WebTab session={session} tab={tab} />);
    await waitFor(() => expect(pendingTab).not.toBe(""));

    // attach 途中到达弹窗事件，随后 attach 失败 -> 浮层必须被复位清理
    act(() => {
      emitWorkspaceEvent({
        seq: 1,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_dialog_opening",
          tab_id: pendingTab,
          dialog_type: "alert",
          message: "残留弹窗",
          url: "https://fail.example.com",
        },
      });
    });
    expect(await view.findByText("残留弹窗")).toBeTruthy();

    await act(async () => {
      attachGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(view.queryByText("残留弹窗")).toBeNull());
    view.unmount();

    // selectMenu busy 态：关闭按钮 disabled，Escape 与 Back 拦截且不关闭
    const onCloseSelect = vi.fn();
    render(
      <WebOverlayDialogs
        active
        busy
        dialog={null}
        fileChooser={null}
        selectMenu={{
          tabId: "t1",
          selectorId: "s1",
          multiple: false,
          options: [{ label: "甲", value: "a", index: 0, selected: false, disabled: false }],
        }}
        onRespondDialog={vi.fn()}
        onSubmitSelect={vi.fn()}
        onCloseSelect={onCloseSelect}
        onSubmitFiles={vi.fn()}
        onCancelFiles={vi.fn()}
      />,
    );
    const closeBtn = screen.getByRole("button", { name: "关闭" }) as HTMLButtonElement;
    expect(closeBtn.disabled).toBe(true);
    fireEvent.keyDown(window, { key: "Escape" });
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(onCloseSelect).not.toHaveBeenCalled();
  });

  it("WebStage canvas 获得焦点时自动转发到隐藏 IME 输入框", async () => {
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
    const frameSinkRef: { current: webViewport.StageFrameSink | null } = { current: null };
    const view = render(
      <WebStage
        stageRef={{ current: null }}
        attachedTabRef={{ current: "t1" }}
        frameSinkRef={frameSinkRef}
      />,
    );
    await act(async () => {
      frameSinkRef.current?.({
        base64: "iVBORw0KGgo=",
        mime: "image/png",
        width: 800,
        height: 600,
      });
    });
    const canvas = view.getByLabelText("浏览器实况");
    const ime = view.baseElement.querySelector('input[aria-hidden="true"]') as HTMLInputElement;
    const focusSpy = vi.spyOn(ime, "focus");
    fireEvent.focus(canvas);
    expect(focusSpy).toHaveBeenCalledWith({ preventScroll: true });
  });
});

describe("P1-6, P1-7 & P2: PDF 共享租约、全屏插路径不抢焦点、Markdown İ、Canvas 与文件树", () => {
  afterEach(() => {
    clearMarkdownSearchHighlight();
    delete (globalThis as { CSS?: unknown }).CSS;
    delete (globalThis as { Highlight?: unknown }).Highlight;
    localStorage.clear();
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("PDF acquirePage/releasePage 统一引用计数，仅在归零且非展示页时 cleanup()", async () => {
    const cleanupSpy = vi.fn();
    const proxy = { cleanup: cleanupSpy };
    const pdf = {
      getPage: vi.fn(async () => proxy),
    } as unknown as PDFDocumentProxy;

    const p1 = await acquirePage(pdf, 1);
    const p2 = await acquirePage(pdf, 1);
    expect(p1).toBe(proxy);
    expect(p2).toBe(proxy);
    expect(pdf.getPage).toHaveBeenCalledTimes(1);

    // 仍有一处引用时，releasePage(false) 与 cleanupIdlePage 均不得 cleanup
    releasePage(pdf, 1, false);
    cleanupIdlePage(pdf, 1);
    expect(cleanupSpy).not.toHaveBeenCalled();

    // 归零但仍为当前展示页时保留代理，直到切页调用 cleanupIdlePage
    releasePage(pdf, 1, true);
    expect(cleanupSpy).not.toHaveBeenCalled();
    cleanupIdlePage(pdf, 1);
    expect(cleanupSpy).toHaveBeenCalledTimes(1);
  });

  it("全屏预览「插入路径到输入框」经 exitFullscreenForComposer 退出全屏且不抢回触发按钮焦点", () => {
    resetMeshState({
      hubId: "hub-focus",
      connection: testConnectedState("hub-focus", "Hub"),
      composerInsert: null,
    });
    const file = testFile("src/main.ts", "const x = 1;\n");
    const view = render(
      <FilePreviewPane sessionId="s-f" file={file} onBack={vi.fn()} onRefresh={vi.fn()} />,
    );
    const enterBtn = view.getByTitle("全屏阅读");
    enterBtn.focus();
    const restoreSpy = vi.spyOn(enterBtn, "focus");
    fireEvent.click(enterBtn);
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).not.toBeNull();

    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByText("插入路径到输入框"));
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
    expect(useMesh.getState().composerInsert?.text).toBe("@src/main.ts");
    expect(restoreSpy).not.toHaveBeenCalled();
  });

  it("Markdown 搜索处理含 U+0130 (İ) 文本不越界并准确映射后续文本偏移", () => {
    const map = new Map<string, unknown>();
    class FakeHighlight {
      ranges: AbstractRange[];
      constructor(...ranges: AbstractRange[]) {
        this.ranges = ranges;
      }
    }
    (globalThis as { CSS?: unknown }).CSS = { highlights: map };
    (globalThis as { Highlight?: unknown }).Highlight = FakeHighlight;

    const root = document.createElement("div");
    root.innerHTML = "<p>İstanbul</p><p>hello</p>";
    const res1 = applyMarkdownSearchHighlight(root, "İstanbul", 0, { scroll: false });
    expect(res1.mode).toBe("css-highlight");
    expect(res1.total).toBe(1);
    const activeRanges = (map.get(MD_SEARCH_ACTIVE_HIGHLIGHT) as FakeHighlight).ranges;
    expect(activeRanges[0]?.startOffset).toBe(0);
    expect(activeRanges[0]?.endOffset).toBe(8);

    const sameNodeTail = collectCrossNodeMatches(root, "stanbul");
    expect(sameNodeTail).toHaveLength(1);
    expect(sameNodeTail[0]?.startOffset).toBe(1);
    expect(sameNodeTail[0]?.endOffset).toBe(8);

    const matches = collectCrossNodeMatches(root, "hello");
    expect(matches).toHaveLength(1);
    expect(matches[0]?.startOffset).toBe(0);
    expect(matches[0]?.endOffset).toBe(5);
  });

  it("canvasCss 拒绝注释符，CanvasPreview 对空状态 '{}' 不写盘且清理旧键", async () => {
    expect(canvasCss("/* evil */ red")).toBeUndefined();
    expect(canvasCss("var(/*x*/--color-accent)")).toBeUndefined();
    expect(canvasCss("calc(100% / 2)")).toBe("calc(100% / 2)");

    const key = 'mesh.canvas.state:["h","s","a.canvas.tsx"]';
    localStorage.setItem(key, '{"old":1}');
    class EmptyStateWorker {
      onmessage: ((e: MessageEvent<CanvasReply>) => void) | null = null;
      onerror: ((e: ErrorEvent) => void) | null = null;
      onmessageerror: (() => void) | null = null;
      terminate = vi.fn();
      postMessage = vi.fn((req: CanvasRequest) => {
        if (req.type === "load") {
          queueMicrotask(() =>
            this.onmessage?.(
              new MessageEvent("message", {
                data: {
                  type: "render",
                  payload: JSON.stringify({
                    tree: { marker: "mesh-canvas-node", type: "Text", props: { children: "ok" } },
                    state: "{}",
                  }),
                },
              }),
            ),
          );
        }
      });
    }
    vi.stubGlobal("Worker", EmptyStateWorker);
    render(
      <CanvasPreview
        source="export default () => null"
        identity='["h","s","a.canvas.tsx"]'
        loadData={async () => "{}"}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    await screen.findByText("ok");
    expect(localStorage.getItem(key)).toBeNull();
  });

  it("FileTree 零尺寸 rAF 不消耗对齐 tick，尺寸就绪后补对齐；expandDirtyDirs 校验顶层全覆盖", async () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);

    const scroller = document.createElement("div");
    scroller.scrollTop = 0;
    let scrollerH = 0;
    vi.spyOn(scroller, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 0, 200, scrollerH),
    );
    const scrollRef = { current: scroller };
    const tree = {
      "": [
        { name: "a", path: "a", is_dir: true, size: 0 },
        { name: "b", path: "b", is_dir: true, size: 0 },
      ],
    };
    const renderTree = (visible: boolean) => (
      <FileTree
        tree={tree}
        expanded={{}}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        visible={visible}
        focusDir={{ path: "b", tick: 1 }}
        scrollRef={scrollRef}
        onToggle={vi.fn()}
        onOpen={vi.fn()}
        onInsert={vi.fn()}
      />
    );
    const view = render(renderTree(true), { container: scroller });
    const target = scroller.querySelector<HTMLElement>('[data-focus-dir="true"]')!;
    vi.spyOn(target, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 120, 200, 28),
    );
    // 首轮 rAF 时容器高度为 0 -> 不得消耗 alignedTickRef
    act(() => rafQueue.shift()?.(16));
    expect(scroller.scrollTop).toBe(0);

    // 容器变为可见并获得真实高度后，重新触发 effect 应补齐对齐
    scrollerH = 300;
    view.rerender(renderTree(false));
    view.rerender(renderTree(true));
    act(() => rafQueue.shift()?.(32));
    expect(scroller.scrollTop).toBe(92);
    view.unmount();

    // useFilesTree expandDirtyDirs：dirty_dirs 长度 >= 顶层脏目录数但缺少顶层 b 时，必须回退 BFS 展开 b
    const session = testSession({ id: "s-dirty", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-d",
      connection: testConnectedState("hub-d", "Hub"),
      sessions: [session],
    });
    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid, p) => {
        if (!p) {
          return {
            path: "",
            entries: [
              { name: "a", path: "a", is_dir: true, size: 0, git_status: "M" },
              { name: "b", path: "b", is_dir: true, size: 0, git_status: "M" },
            ],
          };
        }
        if (p === "a") {
          return {
            path: "a",
            entries: [{ name: "sub", path: "a/sub", is_dir: true, size: 0, git_status: "M" }],
          };
        }
        return {
          path: p,
          entries: [{ name: "f.ts", path: `${p}/f.ts`, is_dir: false, size: 1, git_status: "M" }],
        };
      });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      dirty_dirs: ["a", "a/sub"],
      branches: [],
      commits: [],
    });
    render(<FilesTab session={session} active />);
    await screen.findByText("b");
    fireEvent.click(screen.getByTitle("仅看 Git 改动"));
    await waitFor(() => expect(listSpy).toHaveBeenCalledWith("s-dirty", "b"));
  });
});
