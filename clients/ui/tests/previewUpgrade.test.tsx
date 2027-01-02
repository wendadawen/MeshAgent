// Phase 5-D2 预览升级回归测试：HTML 双缓冲切屏与外链安全门控、Markdown 渲染态原地搜索、图片缩放与 PDF 大纲/搜索。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import {
  HtmlDoubleBuffer,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
} from "../src/views/workspace/HtmlDoubleBuffer";
import { openHtmlPreviewLocalLink } from "../src/state/linkRouter";
import {
  ImageZoomView,
  MAX_IMAGE_ZOOM,
  MIN_IMAGE_ZOOM,
  clampImagePan,
  clampImageZoom,
} from "../src/views/workspace/ImageZoomView";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import {
  MD_SEARCH_ACTIVE_HIGHLIGHT,
  MD_SEARCH_HIGHLIGHT,
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
} from "../src/views/workspace/markdownHighlight";
import { testFile as makeFile } from "./fixtures/domain";
import { createPdfTextLayerMock } from "./fixtures/stubs";

const pdfMocks = vi.hoisted(() => {
  const getDocument = vi.fn();
  const TextLayer = vi.fn();
  return { getDocument, TextLayer };
});

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: { workerSrc: "" },
  getDocument: pdfMocks.getDocument,
  TextLayer: pdfMocks.TextLayer,
}));

vi.mock("pdfjs-dist/legacy/build/pdf.worker.min.mjs?url", () => ({
  default: "mock-worker.js",
}));

async function flushTwoRafs() {
  await act(async () => {
    await new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
  });
}

function waitForPortTurn(timeoutMs = 2000): Promise<void> {
  return new Promise((resolve, reject) => {
    const ch = new MessageChannel();
    const timer = window.setTimeout(() => {
      ch.port1.close();
      ch.port2.close();
      reject(new Error("MessagePort round-trip timeout"));
    }, timeoutMs);
    ch.port1.onmessage = () => {
      window.clearTimeout(timer);
      ch.port1.close();
      ch.port2.close();
      resolve();
    };
    ch.port2.postMessage(null);
  });
}

function waitForPortMessage(
  port: MessagePort,
  predicate: (msg: unknown) => boolean,
  timeoutMs = 2000,
): Promise<unknown> {
  return new Promise((resolve, reject) => {
    const prev = port.onmessage;
    const timer = window.setTimeout(() => {
      port.onmessage = prev;
      reject(new Error("Timed out waiting for MessagePort message"));
    }, timeoutMs);
    port.onmessage = (ev: MessageEvent) => {
      if (typeof prev === "function") prev.call(port, ev);
      if (predicate(ev.data)) {
        window.clearTimeout(timer);
        port.onmessage = prev;
        resolve(ev.data);
      }
    };
  });
}

describe("HtmlDoubleBuffer 双缓冲切屏、滚动保留、主题同步与外链安全门控", () => {
  let blobSeq = 0;
  let createUrl: ReturnType<typeof vi.spyOn>;
  let revokeUrl: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    blobSeq = 0;
    createUrl = vi.spyOn(URL, "createObjectURL").mockImplementation(() => {
      blobSeq += 1;
      return `blob:double-${blobSeq}`;
    });
    revokeUrl = vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
    document.documentElement.dataset.theme = "light";
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    delete document.documentElement.dataset.theme;
  });

  it("带着上次位置重新打开时，首帧加载后就恢复滚动", async () => {
    const view = render(
      <HtmlDoubleBuffer
        title="report.html"
        html="<!doctype html><h1>V1</h1>"
        initialTop={240}
        onOpenExternal={() => {}}
        onCopyLink={() => {}}
      />,
    );
    const frame = view.container.querySelector("iframe")!;
    let port: MessagePort | null = null;
    Object.defineProperty(frame, "contentWindow", {
      value: {
        postMessage: (_msg: unknown, _origin?: string, transfer?: Transferable[]) => {
          if (transfer?.[0]) port = transfer[0] as MessagePort;
        },
      },
      configurable: true,
    });
    fireEvent.load(frame);
    await expect(waitForPortMessage(port!, () => true)).resolves.toEqual({
      type: "mesh-preview-restore-scroll",
      x: 0,
      y: 240,
    });
  });

  it("更新 HTML 时后台 frame 标记 inert，恢复滚动并等待 2 帧 rAF 后原子切屏且释放旧 URL", async () => {
    const view = render(
      <HtmlDoubleBuffer
        title="report.html"
        html="<!doctype html><h1>V1</h1>"
        onOpenExternal={() => {}}
        onCopyLink={() => {}}
      />,
    );

    const frame1 = view.container.querySelector(
      'iframe[data-buffer-role="active"]',
    ) as HTMLIFrameElement;
    expect(frame1).toBeTruthy();
    expect(frame1.getAttribute("src")).toBe("blob:double-1");
    expect(frame1.getAttribute("sandbox")).toBe("allow-scripts");
    expect(createUrl).toHaveBeenCalledTimes(1);

    let frame1Port: MessagePort | null = null;
    const frame1Post = vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
      if (
        msg &&
        typeof msg === "object" &&
        (msg as { type?: string }).type === "mesh-preview-init-port" &&
        transfer?.[0]
      ) {
        frame1Port = transfer[0] as MessagePort;
      }
    });
    Object.defineProperty(frame1, "contentWindow", {
      value: { postMessage: frame1Post },
      configurable: true,
    });
    fireEvent.load(frame1);
    expect(frame1Post).toHaveBeenCalledTimes(1);
    expect(frame1Post).toHaveBeenCalledWith(
      { type: "mesh-preview-init-port", theme: "light" },
      "*",
      expect.any(Array),
    );
    expect(frame1Port).not.toBeNull();

    // 模拟活动帧经专属 MessagePort 上报滚动偏移
    await act(async () => {
      frame1Port!.postMessage({ type: "mesh-preview-scroll", x: 12, y: 240 });
      await waitForPortTurn();
    });

    // 热重载为 V2：旧帧必须保持 active 可见，新帧位于 standby 且标记 inert
    view.rerender(
      <HtmlDoubleBuffer
        title="report.html"
        html="<!doctype html><h1>V2</h1>"
        onOpenExternal={() => {}}
        onCopyLink={() => {}}
      />,
    );
    const activeBefore = view.container.querySelector('iframe[data-buffer-role="active"]');
    const standby = view.container.querySelector(
      'iframe[data-buffer-role="standby"]',
    ) as HTMLIFrameElement;
    expect(activeBefore?.getAttribute("src")).toBe("blob:double-1");
    expect(standby?.getAttribute("src")).toBe("blob:double-2");
    expect(standby?.hasAttribute("inert")).toBe(true);
    expect(revokeUrl).not.toHaveBeenCalledWith("blob:double-1");

    let standbyPort: MessagePort | null = null;
    const standbyPost = vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
      if (
        msg &&
        typeof msg === "object" &&
        (msg as { type?: string }).type === "mesh-preview-init-port" &&
        transfer?.[0]
      ) {
        standbyPort = transfer[0] as MessagePort;
      }
    });
    Object.defineProperty(standby, "contentWindow", {
      value: { postMessage: standbyPost },
      configurable: true,
    });

    fireEvent.load(standby);
    expect(standbyPort).not.toBeNull();
    const activeStandbyPort = standbyPort!;
    const restoreMsg = await waitForPortMessage(activeStandbyPort, (msg) =>
      Boolean(
        msg &&
        typeof msg === "object" &&
        (msg as { type?: string }).type === "mesh-preview-restore-scroll",
      ),
    );
    expect(restoreMsg).toEqual({ type: "mesh-preview-restore-scroll", x: 12, y: 240 });

    // 模拟新帧经 MessagePort 回执滚动恢复完成并经过 2 帧 rAF 揭幕
    await act(async () => {
      activeStandbyPort.postMessage({ type: "mesh-preview-scroll-restored" });
      await waitForPortTurn();
    });
    await flushTwoRafs();

    await waitFor(() => {
      expect(revokeUrl).toHaveBeenCalledWith("blob:double-1");
      expect(
        view.container.querySelector('iframe[data-buffer-role="active"]')?.getAttribute("src"),
      ).toBe("blob:double-2");
    });
    expect(view.container.querySelector('iframe[data-buffer-role="standby"]')).toBeNull();
  });

  it("严格过滤外链协议：放行 http/https 确认提示，彻底阻断 javascript/data/vbscript", async () => {
    expect(sanitizeExternalPreviewUrl("https://example.com/a")).toBe("https://example.com/a");
    expect(sanitizeExternalPreviewUrl("http://example.com")).toBe("http://example.com/");
    expect(sanitizeExternalPreviewUrl("javascript:alert(1)")).toBeNull();
    expect(sanitizeExternalPreviewUrl("data:text/html,<script>alert(1)</script>")).toBeNull();
    expect(sanitizeExternalPreviewUrl("vbscript:msgbox(1)")).toBeNull();

    const onOpenExternal = vi.fn();
    const onCopyLink = vi.fn();
    const view = render(
      <HtmlDoubleBuffer
        title="links.html"
        html="<!doctype html><p>links</p>"
        onOpenExternal={onOpenExternal}
        onCopyLink={onCopyLink}
      />,
    );
    const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
    const frameWin = { postMessage: vi.fn() } as unknown as Window;
    Object.defineProperty(frame, "contentWindow", { value: frameWin, configurable: true });

    // javascript: 伪造 external-link 也必须被拦截且无「打开链接」按钮
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: frameWin,
          data: { type: "mesh-preview-external-link", href: "javascript:alert(1)" },
        }),
      );
    });
    expect(view.getByText(/已阻止不安全链接/)).toBeTruthy();
    expect(view.queryByRole("button", { name: "打开链接" })).toBeNull();
    expect(onOpenExternal).not.toHaveBeenCalled();

    // 合法 https 外链弹出确认提示，仅用户点击「打开链接」后才触发回调
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: frameWin,
          data: { type: "mesh-preview-external-link", href: "https://mesh.dev/docs" },
        }),
      );
    });
    expect(onOpenExternal).not.toHaveBeenCalled();
    fireEvent.click(view.getByRole("button", { name: "打开链接" }));
    expect(onOpenExternal).toHaveBeenCalledWith("https://mesh.dev/docs");
  });

  it("放行站内相对链接直达工作区文件，同时严拦协议、绝对路径与越界穿越", async () => {
    expect(sanitizeLocalPreviewHref("架构图.html")).toBe("架构图.html");
    expect(sanitizeLocalPreviewHref("../index.html#top")).toBe("../index.html#top");
    expect(sanitizeLocalPreviewHref("javascript:alert(1)")).toBeNull();
    expect(sanitizeLocalPreviewHref("file:///etc/passwd")).toBeNull();
    expect(sanitizeLocalPreviewHref("/etc/passwd")).toBeNull();
    expect(sanitizeLocalPreviewHref("//evil.com/a.html")).toBeNull();
    expect(sanitizeLocalPreviewHref("~/.ssh/id_rsa")).toBeNull();

    useMesh.setState({ fileOpenRequest: null });
    expect(openHtmlPreviewLocalLink("s1", "架构图.html", "docs/计算核架构图.html")).toBe(true);
    expect(useMesh.getState().fileOpenRequest?.path).toBe("docs/架构图.html");

    expect(
      openHtmlPreviewLocalLink(
        "s1",
        "%E6%9E%B6%E6%9E%84%E5%9B%BE.html#sec",
        "docs/计算核架构图.html",
      ),
    ).toBe(true);
    expect(useMesh.getState().fileOpenRequest?.path).toBe("docs/架构图.html");

    // 越出工作区根目录或编码绝对路径一律拒绝
    expect(openHtmlPreviewLocalLink("s1", "../../etc/passwd", "docs/计算核架构图.html")).toBe(
      false,
    );
    expect(openHtmlPreviewLocalLink("s1", "%2fetc%2fpasswd", "docs/计算核架构图.html")).toBe(false);
    expect(openHtmlPreviewLocalLink("s1", "../secret.txt", "/Users/demo/Desktop/a.html")).toBe(
      false,
    );
    expect(openHtmlPreviewLocalLink("s1", "sibling.html", "/Users/demo/Desktop/a.html")).toBe(true);
    expect(useMesh.getState().fileOpenRequest?.path).toBe("/Users/demo/Desktop/sibling.html");

    const onOpenLocal = vi.fn((href: string) =>
      openHtmlPreviewLocalLink("s1", href, "docs/计算核架构图.html"),
    );
    const view = render(
      <HtmlDoubleBuffer
        title="docs/计算核架构图.html"
        html="<!doctype html><a href='架构图.html'>整片架构图</a>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
        onOpenLocal={onOpenLocal}
      />,
    );
    const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
    let transferredPort: MessagePort | null = null;
    const frameWin = {
      postMessage: vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
        if (
          msg &&
          typeof msg === "object" &&
          (msg as { type?: string }).type === "mesh-preview-init-port" &&
          transfer?.[0]
        ) {
          transferredPort = transfer[0] as MessagePort;
        }
      }),
    } as unknown as Window;
    Object.defineProperty(frame, "contentWindow", { value: frameWin, configurable: true });

    // 非 native 帧经 window.message 伪造 mesh-preview-local-link 一律拒收。
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: frameWin,
          data: { type: "mesh-preview-local-link", href: "架构图.html" },
        }),
      );
    });
    expect(onOpenLocal).not.toHaveBeenCalled();
    expect(view.queryByText(/本地链接：架构图\.html/)).toBeNull();

    // 触发 load 建立每帧专属 MessageChannel 后，合法本地链接同样必须经过宿主确认条，绝不静默打开。
    await act(async () => {
      fireEvent.load(frame);
    });
    expect(transferredPort).not.toBeNull();
    await act(async () => {
      transferredPort!.postMessage({ type: "mesh-preview-local-link", href: "架构图.html" });
      await waitForPortTurn();
    });
    expect(onOpenLocal).not.toHaveBeenCalled();
    expect(view.getByText(/本地链接：架构图\.html/)).toBeTruthy();

    fireEvent.click(view.getByRole("button", { name: "打开" }));
    expect(onOpenLocal).toHaveBeenCalledWith("架构图.html");
    expect(view.queryByText(/已阻止不安全链接/)).toBeNull();
    expect(useMesh.getState().fileOpenRequest?.path).toBe("docs/架构图.html");

    // 越界相对链接在确认条点击「打开」时由宿主路由拒绝并转为阻止提示
    await act(async () => {
      transferredPort!.postMessage({ type: "mesh-preview-local-link", href: "../../etc/passwd" });
      await waitForPortTurn();
    });
    expect(view.getByText(/本地链接：\.\.\/\.\.\/etc\/passwd/)).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "打开" }));
    expect(view.getByText(/已阻止不安全链接/)).toBeTruthy();
  });
});

describe("Markdown 渲染态原地搜索（CSS.highlights 与安全回落）", () => {
  let stopBoot: (() => void) | null = null;
  let baseSession: Session;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", toasts: [], composerInsert: null });
    stopBoot = startConnection(createMockBridge());
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
    baseSession = useMesh.getState().sessions[0]!;
  });

  afterEach(() => {
    clearMarkdownSearchHighlight();
    delete (globalThis as { CSS?: unknown }).CSS;
    delete (globalThis as { Highlight?: unknown }).Highlight;
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("在不支持 CSS.highlights 的环境下 Cmd+F 不踢回源码，并正确计数与上下跳转", async () => {
    const mdFile = makeFile("notes.md", "# 标题 Alpha\n\n正文包含 alpha 与第二个 Alpha 关键词。\n");
    const view = render(
      <FilePreviewPane
        sessionId={baseSession.id}
        file={mdFile}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );

    const heading = view.getByRole("heading", { name: "标题 Alpha" });
    expect(heading).toBeTruthy();
    // 焦点在预览容器外时，非全屏预览不误抢全局 Cmd+F
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(view.queryByLabelText("在渲染正文内查找")).toBeNull();

    // 焦点/事件位于预览容器内时，接管 Cmd+F 且不踢回源码模式
    fireEvent.keyDown(heading, { key: "f", metaKey: true });

    // 仍处于渲染态预览，未强制切回源码模式
    const input = await view.findByLabelText("在渲染正文内查找");
    expect(view.getByRole("heading", { name: "标题 Alpha" })).toBeTruthy();
    expect(view.container.querySelector('[data-code-line="1"]')).toBeNull();

    fireEvent.change(input, { target: { value: "alpha" } });
    await waitFor(() => expect(view.getByText("1 / 3")).toBeTruthy());

    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(view.getByText("2 / 3")).toBeTruthy());

    fireEvent.keyDown(input, { key: "Enter", shiftKey: true });
    await waitFor(() => expect(view.getByText("1 / 3")).toBeTruthy());
  });

  it("环境支持 CSS.highlights 时注册 mesh-search 与 mesh-search-active 高亮集合", () => {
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
    root.innerHTML = "<p>Mesh first mesh second MESH third</p>";
    const result = applyMarkdownSearchHighlight(root, "mesh", 1, { scroll: false });
    expect(result.mode).toBe("css-highlight");
    expect(result.total).toBe(3);
    expect(result.activeIndex).toBe(1);
    expect((map.get(MD_SEARCH_HIGHLIGHT) as FakeHighlight).ranges.length).toBe(2);
    expect((map.get(MD_SEARCH_ACTIVE_HIGHLIGHT) as FakeHighlight).ranges.length).toBe(1);

    clearMarkdownSearchHighlight(root);
    expect(map.size).toBe(0);
  });
});

describe("ImageZoomView 图片缩放、Fit / 100% 切换与边界钳制", () => {
  afterEach(() => {
    cleanup();
  });

  it("缩放与平移边界钳制符合预期范围", () => {
    expect(clampImageZoom(0.05)).toBe(MIN_IMAGE_ZOOM);
    expect(clampImageZoom(12)).toBe(MAX_IMAGE_ZOOM);
    expect(clampImageZoom(Number.NaN)).toBe(1);
    const pan = clampImagePan({ x: 9999, y: -9999 }, 2, { width: 400, height: 300 });
    expect(pan.x).toBe(600);
    expect(pan.y).toBe(-450);
  });

  it("支持双击与按钮在适应窗口 (Fit) 与 100% 之间切换，以及 Ctrl+滚轮缩放", () => {
    const onOpenLightbox = vi.fn();
    const view = render(
      <ImageZoomView
        src="data:image/png;base64,AA=="
        alt="demo.png"
        meta="image/png · 10 B"
        onOpenLightbox={onOpenLightbox}
      />,
    );
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");

    fireEvent.doubleClick(stage);
    expect(stage.getAttribute("data-zoom-mode")).toBe("actual");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");

    fireEvent.click(view.getByRole("button", { name: "放大图片" }));
    expect(stage.getAttribute("data-zoom-percent")).toBe("125");

    fireEvent.wheel(stage, { deltaY: -100, ctrlKey: true });
    expect(Number(stage.getAttribute("data-zoom-percent"))).toBeGreaterThan(125);

    fireEvent.click(view.getByRole("button", { name: "适应" }));
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");

    fireEvent.click(view.getByTitle("全屏查看图片"));
    expect(onOpenLightbox).toHaveBeenCalledTimes(1);
  });
});

describe("PdfPreview 文本层、跨页搜索与目录大纲交互", () => {
  const origGetContext = HTMLCanvasElement.prototype.getContext;

  beforeEach(() => {
    pdfMocks.getDocument.mockReset();
    pdfMocks.TextLayer.mockReset();
    pdfMocks.TextLayer.mockImplementation(createPdfTextLayerMock());
    HTMLCanvasElement.prototype.getContext = vi.fn(() => ({
      drawImage: vi.fn(),
    })) as unknown as typeof HTMLCanvasElement.prototype.getContext;
  });

  afterEach(() => {
    HTMLCanvasElement.prototype.getContext = origGetContext;
    cleanup();
  });

  it("有目录时展示目录抽屉支持跳页，跨页搜索正确统计并跳转到命中页", async () => {
    const { default: PdfPreview } = await import("../src/views/workspace/PdfPreview");
    const pageTexts: Record<number, string> = {
      1: "Overview page content",
      2: "Second chapter mentions target word",
    };
    const mockDoc = {
      numPages: 2,
      getOutline: vi.fn(async () => [{ title: "第二章", dest: [1, { name: "Fit" }] }]),
      getDestination: vi.fn(async () => null),
      getPageIndex: vi.fn(async () => 1),
      getPage: vi.fn(async (p: number) => ({
        getViewport: ({ scale }: { scale: number }) => ({
          width: 400 * scale,
          height: 600 * scale,
          scale,
        }),
        render: () => ({ promise: Promise.resolve(), cancel: () => undefined }),
        getTextContent: async () => ({ items: [{ str: pageTexts[p] ?? "" }] }),
        cleanup: () => undefined,
      })),
    };
    pdfMocks.getDocument.mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: () => Promise.resolve(),
    });

    const view = render(<PdfPreview base64="JVBERi0=" />);
    const scrollEl = view.container.querySelector("[aria-busy]") as HTMLElement;
    Object.defineProperty(scrollEl, "clientWidth", { value: 400, configurable: true });

    await view.findByText("1 / 2");
    fireEvent.click(await view.findByTitle("文档目录"));
    fireEvent.click(await view.findByRole("button", { name: "第二章" }));
    await view.findByText("2 / 2");

    fireEvent.click(view.getByTitle("搜索 PDF"));
    const searchInput = await view.findByLabelText("在 PDF 中查找");
    fireEvent.change(searchInput, { target: { value: "target" } });
    await waitFor(() => expect(view.getByText("1 / 1")).toBeTruthy());
    expect(view.getByText("2 / 2")).toBeTruthy();
  });

  it("无目录 PDF 不展示目录按钮保持界面纯净", async () => {
    const { default: PdfPreview } = await import("../src/views/workspace/PdfPreview");
    const mockDoc = {
      numPages: 1,
      getOutline: vi.fn(async () => null),
      getDestination: vi.fn(async () => null),
      getPageIndex: vi.fn(async () => 0),
      getPage: vi.fn(async () => ({
        getViewport: ({ scale }: { scale: number }) => ({
          width: 400 * scale,
          height: 600 * scale,
          scale,
        }),
        render: () => ({ promise: Promise.resolve(), cancel: () => undefined }),
        getTextContent: async () => ({ items: [{ str: "Plain page" }] }),
        cleanup: () => undefined,
      })),
    };
    pdfMocks.getDocument.mockReturnValue({
      promise: Promise.resolve(mockDoc),
      destroy: () => Promise.resolve(),
    });

    const view = render(<PdfPreview base64="JVBERi0=" />);
    await view.findByText("1 / 1");
    expect(view.queryByTitle("文档目录")).toBeNull();
  });
});
