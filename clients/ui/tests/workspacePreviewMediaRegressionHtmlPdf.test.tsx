// HTML 沙箱安全与双缓冲、PDF 解锁重试、导航、大纲防环与页面共享租约回归测试。

import { act, cleanup, fireEvent, render, renderHook, waitFor } from "@testing-library/react";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { dispatchBack } from "../src/state/back";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  MAX_PREVIEW_SCROLL,
  clampBlockedHref,
  clampPreviewScroll,
  extractAllowedPreviewShortcut,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
} from "../src/views/workspace/htmlPreviewHelpers";
import {
  acquirePage,
  cleanupIdlePage,
  flattenOutline,
  releasePage,
  usePdfNavigation,
  type OutlineNode,
} from "../src/views/workspace/usePdfNavigation";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";
import { createPdfTextLayerMock } from "./fixtures/stubs";

const pdfMocks = vi.hoisted(() => ({
  getDocument: vi.fn(),
  TextLayer: vi.fn(),
}));

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: { workerSrc: "" },
  getDocument: pdfMocks.getDocument,
  TextLayer: pdfMocks.TextLayer,
}));

vi.mock("pdfjs-dist/legacy/build/pdf.worker.min.mjs?url", () => ({
  default: "mock-worker.js",
}));

/** 通过真实 MessageChannel 往返等待已投递的端口消息完成派发，避免固定 sleep。 */
function flushMessageChannel(): Promise<void> {
  return new Promise((resolve) => {
    const ch = new MessageChannel();
    ch.port1.onmessage = () => {
      ch.port1.close();
      ch.port2.close();
      resolve();
    };
    ch.port2.postMessage(null);
  });
}

function attachFrameWindow(frame: HTMLIFrameElement, onPort?: (port: MessagePort) => void) {
  let initCount = 0;
  let lastPort: MessagePort | null = null;
  const win = {
    postMessage: vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
      if (
        msg &&
        typeof msg === "object" &&
        (msg as { type?: string }).type === "mesh-preview-init-port"
      ) {
        initCount += 1;
        const p = (transfer?.[0] as MessagePort | undefined) ?? null;
        lastPort = p;
        if (p && onPort) onPort(p);
      }
    }),
  } as unknown as Window;
  Object.defineProperty(frame, "contentWindow", { value: win, configurable: true });
  return {
    win,
    getInitCount: () => initCount,
    getPort: () => lastPort,
  };
}

describe("HTML 预览安全校验与桥接注入状态机", () => {
  it("拒绝零宽/BiDi、编码穿越与凭据钓鱼，本机与内网地址原样放行，并安全钳制畸形链接与滚动值", () => {
    expect(sanitizeLocalPreviewHref("docs/a\u200b.md")).toBeNull();
    expect(sanitizeLocalPreviewHref("docs/a\u202e.md")).toBeNull();
    expect(sanitizeLocalPreviewHref("%2fetc%2fpasswd")).toBeNull();
    expect(sanitizeLocalPreviewHref("..%2f..%2fsecret.txt")).toBeNull();
    expect(sanitizeLocalPreviewHref("%252fetc%252fpasswd")).toBeNull();
    expect(sanitizeLocalPreviewHref("javascript%3aalert(1)")).toBeNull();
    expect(sanitizeLocalPreviewHref("%6aavascript:alert(1)")).toBeNull();
    expect(sanitizeLocalPreviewHref("docs/%E6%9E%B6%E6%9E%84.html#s1")).toBe(
      "docs/%E6%9E%B6%E6%9E%84.html#s1",
    );

    expect(sanitizeExternalPreviewUrl("https://example.com/\u202epath")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://example.com/\u200bpath")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://trusted.com@evil.com")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://user:pass@evil.com/x")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://@example.com/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://:@example.com/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://localhost../")).toBe(
      new URL("http://localhost../").href,
    );
    expect(sanitizeExternalPreviewUrl("http://127.0.0.1../")).toBe(
      new URL("http://127.0.0.1../").href,
    );
    expect(sanitizeExternalPreviewUrl("http://10.0.0.1/")).toBe(new URL("http://10.0.0.1/").href);
    expect(sanitizeExternalPreviewUrl("http://172.16.0.1/")).toBe(
      new URL("http://172.16.0.1/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://192.168.1.1/")).toBe(
      new URL("http://192.168.1.1/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://100.64.0.1/")).toBe(
      new URL("http://100.64.0.1/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://169.254.169.254/latest/meta-data/")).toBe(
      new URL("http://169.254.169.254/latest/meta-data/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://127.0.0.1:9222/json")).toBe(
      new URL("http://127.0.0.1:9222/json").href,
    );
    expect(sanitizeExternalPreviewUrl("http://localhost:3000/")).toBe(
      new URL("http://localhost:3000/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[::1]:8080/")).toBe(
      new URL("http://[::1]:8080/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[::127.0.0.1]/")).toBe(
      new URL("http://[::127.0.0.1]/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[::ffff:127.0.0.1]/")).toBe(
      new URL("http://[::ffff:127.0.0.1]/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[::ffff:0:127.0.0.1]/")).toBe(
      new URL("http://[::ffff:0:127.0.0.1]/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[64:ff9b::127.0.0.1]/")).toBe(
      new URL("http://[64:ff9b::127.0.0.1]/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[2002:7f00:1::]/")).toBe(
      new URL("http://[2002:7f00:1::]/").href,
    );
    expect(sanitizeExternalPreviewUrl("http://[febf::1]/")).toBe(new URL("http://[febf::1]/").href);
    expect(sanitizeExternalPreviewUrl("http://[fc00::1]/")).toBe(new URL("http://[fc00::1]/").href);
    expect(sanitizeExternalPreviewUrl("http://[fd12::1]/")).toBe(new URL("http://[fd12::1]/").href);
    expect(sanitizeExternalPreviewUrl("https://docs.example.com/guide")).toBe(
      new URL("https://docs.example.com/guide").href,
    );

    expect(clampBlockedHref({ toString: 123, valueOf: 123 })).toBe("[无效链接]");
    expect(clampBlockedHref(Object.create(null))).toBe("[无效链接]");
    expect(clampBlockedHref(null)).toBe("");
    expect(clampBlockedHref("javascript:\u200balert(1)")).toBe("javascript:alert(1)");

    expect(clampPreviewScroll(1e300, -50)).toEqual({ x: MAX_PREVIEW_SCROLL, y: 0 });
    expect(clampPreviewScroll(Number.NaN, 10)).toBeNull();

    expect(extractAllowedPreviewShortcut({ key: "Escape" })).toEqual({
      key: "Escape",
      code: "",
      metaKey: false,
      ctrlKey: false,
      altKey: false,
      shiftKey: false,
    });
    expect(extractAllowedPreviewShortcut({ key: "k", metaKey: true })).not.toBeNull();
    expect(extractAllowedPreviewShortcut({ key: "e", ctrlKey: true, altKey: true })).not.toBeNull();
    expect(extractAllowedPreviewShortcut({ key: "Enter" })).toBeNull();
    expect(extractAllowedPreviewShortcut({ key: "w", metaKey: true })).toBeNull();
  });

  it("HTML5 桥接注入状态机处理引号/XML/DOCTYPE，并注入完整 CSP、窗口捕获导航与暗色对比度保护", () => {
    const xmlHtml = '<?xml version="1.0"?><!DOCTYPEhtml><html><head></head><body>hi</body></html>';
    const out = injectPreviewBridge(xmlHtml);
    expect(out.indexOf("data-mesh-preview-bridge")).toBeGreaterThan(out.indexOf("<!DOCTYPEhtml>"));
    expect(out).toContain("base-uri 'none'");
    expect(out).toContain("connect-src data: blob:;");
    expect(out).not.toContain("'unsafe-eval'");
    expect(out).not.toContain("https:");
    expect(out).toContain("if(e.isTrusted&&EXT.test(raw))");
    expect(out).toContain("function forwardShortcut(e){if(!e.isTrusted)return;");
    expect(out).toContain('window.addEventListener("click",interceptNav,true)');
    expect(out).toContain('window.addEventListener("auxclick"');
    expect(out).toContain("mesh-preview-init-port");
    expect(out).toContain("stopImmediatePropagation");
    expect(out).toContain("HAS_HIDDEN");
    expect(out).toContain("data-mesh-keep-light");
    expect(out).toContain("syncMedia");
    expect(out).toContain("forwardShortcut");
    expect(out).toContain("composedPath");
    expect(out).toContain("function isNav(");
    expect(out).toContain("function findLink(");
    expect(out).not.toContain("#mesh-theme=");

    // 非引号属性值与属性名内含引号时不误吞后续标签或截断脚本
    const out1 = injectPreviewBridge("<head x=1'><script>const a = 1;</script></head>");
    const idx1 = out1.indexOf("data-mesh-preview-bridge");
    expect(idx1).toBeGreaterThan(out1.indexOf("<head x=1'>"));
    expect(idx1).toBeLessThan(out1.indexOf("<script>const a = 1;</script></head>"));

    const out2 = injectPreviewBridge(
      "<html title=Bob's><head></head><script>const s='a>b';</script>",
    );
    const headEnd2 = out2.indexOf("<head>") + "<head>".length;
    expect(out2.slice(headEnd2)).toMatch(
      /^<meta http-equiv="Content-Security-Policy"[^>]*><style data-mesh-preview-theme>/,
    );
    expect(out2).toContain("</head><script>const s='a>b';</script>");

    const out3 = injectPreviewBridge(
      "<head data-a = \"x>y\" data-b='p>q'><title>OK</title></head>",
    );
    expect(out3.indexOf("data-mesh-preview-bridge")).toBeGreaterThan(out3.indexOf("data-b='p>q'>"));
    expect(out3.indexOf("data-mesh-preview-bridge")).toBeLessThan(
      out3.indexOf("<title>OK</title></head>"),
    );
  });
});

describe("HtmlDoubleBuffer 双缓冲、端口单次签发、防钓鱼外链、rAF 取消与节流", () => {
  let blobSeq = 0;

  beforeEach(() => {
    blobSeq = 0;
    vi.spyOn(URL, "createObjectURL").mockImplementation(() => `blob:html-reg-${++blobSeq}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
    document.documentElement.dataset.theme = "light";
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
    delete document.documentElement.dataset.theme;
  });

  it("重复 onLoad 不二次签发 port2、port2 无法静默触发 onOpenLocal，且非冒泡 iframe error 释放槽位", async () => {
    const onOpenLocal = vi.fn(() => true);
    const view = render(
      <HtmlDoubleBuffer
        title="secret.html"
        html="<h1>demo</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
        onOpenLocal={onOpenLocal}
      />,
    );
    const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
    const attached = attachFrameWindow(frame);

    await act(async () => {
      fireEvent.load(frame);
    });
    expect(attached.getInitCount()).toBe(1);
    expect(attached.getPort()).not.toBeNull();

    attached.getPort()!.postMessage({ type: "mesh-preview-local-link", href: "secret.env" });
    await waitFor(() => expect(view.getByText(/本地链接：secret\.env/)).toBeTruthy());
    expect(onOpenLocal).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.load(frame);
    });
    expect(attached.getInitCount()).toBe(1);

    // 原生非冒泡 iframe error 触发错误兜底并释放槽位
    await act(async () => {
      frame.dispatchEvent(new Event("error", { bubbles: false }));
    });
    expect(view.getByRole("alert").textContent).toContain("HTML 预览渲染失败");
    expect(view.container.querySelector("iframe")).toBeNull();
  });

  it("拦截凭据钓鱼外链，且 standby 未 onLoad 或 source 为 null 时拒绝提前切屏", async () => {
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
    const attached1 = attachFrameWindow(frame1);
    const win1 = attached1.win;
    fireEvent.load(frame1);

    // 建好 MessagePort 后，经 window.message 绕过消息必须拒收；经 port 投递才生效。
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: win1,
          data: { type: "mesh-preview-external-link", href: "https://evil.example.com" },
        }),
      );
    });
    expect(view.queryByText(/外部链接/)).toBeNull();
    await act(async () => {
      attached1.getPort()!.postMessage({
        type: "mesh-preview-external-link",
        href: "https://trusted.com@evil.com",
      });
      await flushMessageChannel();
    });
    expect(view.getByText(/已阻止不安全链接/)).toBeTruthy();
    expect(view.queryByRole("button", { name: "打开链接" })).toBeNull();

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
    const standbyWin = attachFrameWindow(standby).win;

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
    ).toBe("blob:html-reg-1");
  });

  it("新滚动上报取消旧 post-swap rAF 避免把页面拉回旧位置", async () => {
    let rafSeq = 0;
    const rafMap = new Map<number, FrameRequestCallback>();
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      const id = ++rafSeq;
      rafMap.set(id, cb);
      return id;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => {
      rafMap.delete(id);
    });
    const flushOneRaf = (ts: number) => {
      const first = rafMap.entries().next();
      if (!first.done) {
        rafMap.delete(first.value[0]);
        first.value[1](ts);
      }
    };

    const view = render(
      <HtmlDoubleBuffer
        title="scroll.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const frame1 = view.container.querySelector("iframe") as HTMLIFrameElement;
    const win1 = attachFrameWindow(frame1).win;
    fireEvent.load(frame1);

    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: win1,
          data: { type: "mesh-preview-scroll", x: 0, y: 250 },
        }),
      );
    });

    view.rerender(
      <HtmlDoubleBuffer
        title="scroll.html"
        html="<h1>V2</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const standby = view.container.querySelector(
      'iframe[data-buffer-role="standby"]',
    ) as HTMLIFrameElement;
    const received: unknown[] = [];
    const standbyWin = attachFrameWindow(standby, (p) => {
      p.onmessage = (ev) => received.push(ev.data);
    }).win;

    fireEvent.load(standby);
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: standbyWin,
          data: { type: "mesh-preview-scroll-restored" },
        }),
      );
    });
    await act(async () => {
      flushOneRaf(16);
      flushOneRaf(32);
    });
    await flushMessageChannel();
    received.length = 0;

    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: standbyWin,
          data: { type: "mesh-preview-scroll", x: 0, y: 0 },
        }),
      );
    });
    await act(async () => {
      const remaining = [...rafMap.values()];
      rafMap.clear();
      for (const cb of remaining) cb(48);
    });
    await flushMessageChannel();
    expect(received).toEqual([]);
  });

  it("高频外链洪水合并节流且透传 Escape 快捷键", async () => {
    const onKeyDown = vi.fn();
    window.addEventListener("keydown", onKeyDown);
    try {
      const flood = render(
        <HtmlDoubleBuffer
          title="flood.html"
          html="<h1>flood</h1>"
          onOpenExternal={vi.fn()}
          onCopyLink={vi.fn()}
        />,
      );
      const frame = flood.container.querySelector("iframe") as HTMLIFrameElement;
      const attached = attachFrameWindow(frame);
      fireEvent.load(frame);

      await act(async () => {
        for (let i = 0; i < 50; i += 1) {
          attached.getPort()!.postMessage({
            type: "mesh-preview-external-link",
            href: `https://example.com/${i}`,
          });
        }
        await flushMessageChannel();
      });
      expect(flood.getByText("外部链接：https://example.com/1")).toBeTruthy();
      await waitFor(() => expect(flood.getByText("外部链接：https://example.com/49")).toBeTruthy());

      const origAct = navigator.userActivation;
      Object.defineProperty(navigator, "userActivation", {
        value: { isActive: false },
        configurable: true,
      });
      try {
        await act(async () => {
          attached
            .getPort()!
            .postMessage({ type: "mesh-preview-shortcut", key: "k", metaKey: true });
          await flushMessageChannel();
        });
        expect(onKeyDown).not.toHaveBeenCalled();

        // Escape 免除 userActivation 校验，确保全屏停留超 5s 后仍可退出；连续触发仍受 150ms 节流。
        await act(async () => {
          attached.getPort()!.postMessage({ type: "mesh-preview-shortcut", key: "Escape" });
          await flushMessageChannel();
        });
        expect(onKeyDown).toHaveBeenCalledTimes(1);
      } finally {
        Object.defineProperty(navigator, "userActivation", { value: origAct, configurable: true });
      }
      await act(async () => {
        attached.getPort()!.postMessage({ type: "mesh-preview-shortcut", key: "Escape" });
        await flushMessageChannel();
      });
      expect(onKeyDown).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener("keydown", onKeyDown);
    }
  });
});

describe("PDF 解锁重试、导航、大纲防环与页面共享租约", () => {
  beforeEach(() => {
    pdfMocks.getDocument.mockReset();
    pdfMocks.TextLayer.mockReset();
    pdfMocks.TextLayer.mockImplementation(createPdfTextLayerMock());
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("非 Error 对象不显示 [object Object]，失败态支持重试，加密支持解锁，负页数显示 0 / 0", async () => {
    const { default: PdfPreview } = await import("../src/views/workspace/PdfPreview");
    pdfMocks.getDocument
      .mockImplementationOnce(() => ({
        promise: Promise.reject({ code: "CORRUPT", message: "损坏的 PDF" }),
        destroy: () => Promise.resolve(),
      }))
      .mockImplementationOnce(() => ({
        promise: Promise.reject({ name: "PasswordException", code: 1 }),
        destroy: () => Promise.resolve(),
      }))
      .mockImplementationOnce(() => ({
        promise: Promise.resolve({ numPages: -1, getOutline: vi.fn(async () => null) }),
        destroy: () => Promise.resolve(),
      }));

    const view = render(<PdfPreview base64="JVBERi0=" />);
    const alert = await view.findByRole("alert");
    expect(alert.textContent).not.toContain("[object Object]");
    expect(alert.textContent).toContain("损坏的 PDF");

    fireEvent.click(view.getByRole("button", { name: "重试" }));
    fireEvent.change(await view.findByLabelText("PDF 解锁密码"), {
      target: { value: "secret123" },
    });
    fireEvent.click(view.getByRole("button", { name: "解锁" }));

    expect(await view.findByText("PDF 文件暂无页面")).toBeTruthy();
    expect(view.getByText("0 / 0")).toBeTruthy();
  });

  it("PDF 空白压缩高亮、搜索不打断手动翻页、全屏返回先关搜索、大纲防环与页面共享租约", async () => {
    const cyclic: OutlineNode = { title: "root", dest: null, items: [] };
    cyclic.items!.push(null as unknown as OutlineNode, cyclic, { title: "child", dest: null });
    expect(flattenOutline([cyclic]).map((n) => n.title)).toEqual(["root", "child"]);

    const cleanupSpy = vi.fn();
    const proxy = { cleanup: cleanupSpy };
    const leasePdf = { getPage: vi.fn(async () => proxy) } as unknown as PDFDocumentProxy;
    const p1 = await acquirePage(leasePdf, 1);
    const p2 = await acquirePage(leasePdf, 1);
    expect(p1).toBe(proxy);
    expect(p2).toBe(proxy);
    expect(leasePdf.getPage).toHaveBeenCalledTimes(1);
    releasePage(leasePdf, 1, false);
    cleanupIdlePage(leasePdf, 1);
    expect(cleanupSpy).not.toHaveBeenCalled();
    releasePage(leasePdf, 1, true);
    expect(cleanupSpy).not.toHaveBeenCalled();
    cleanupIdlePage(leasePdf, 1);
    expect(cleanupSpy).toHaveBeenCalledTimes(1);

    vi.useFakeTimers();
    const host = document.createElement("div");
    host.setAttribute("data-fullscreen-overlay", "true");
    host.setAttribute("role", "dialog");
    const textLayer = document.createElement("div");
    const span = document.createElement("span");
    span.textContent = "foo bar";
    textLayer.appendChild(span);
    host.appendChild(textLayer);
    document.body.appendChild(host);

    const mockPdf = {
      numPages: 2,
      getPage: async (p: number) => ({
        getTextContent: async () => ({ items: [{ str: p === 1 ? "foo bar" : "other" }] }),
        cleanup: () => {},
      }),
    } as unknown as PDFDocumentProxy;

    const pdfRef = { current: mockPdf };
    const textLayerRef = { current: textLayer };
    const currentPageRef = { current: 1 };
    const onSelectPage = vi.fn();
    const onJumpPage = vi.fn();
    const { result } = renderHook(() =>
      usePdfNavigation({
        pdf: mockPdf,
        pdfRef,
        page: 1,
        currentPageRef,
        active: true,
        rendering: false,
        textLayerTick: 1,
        textLayerRef,
        onSelectPage,
        onJumpPage,
      }),
    );
    act(() => {
      result.current.setSearchOpen(true);
      result.current.setSearchQuery("foo   bar");
    });
    currentPageRef.current = 2;
    await act(async () => {
      vi.advanceTimersByTime(200);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.searchHits.length).toBe(1);
    expect(onJumpPage).not.toHaveBeenCalled();
    expect(span.className.length).toBeGreaterThan(0);

    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(result.current.searchOpen).toBe(false);
    host.remove();
  });
});
