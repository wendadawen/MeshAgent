// 第二轮修复回归测试（Cluster 1）：HTML Preview 沙箱安全、端口单次签发、链接过滤、rAF 取消、原生 error 监听、限流与暗色对比度保护。

import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  MAX_PREVIEW_SCROLL,
  clampBlockedHref,
  clampPreviewScroll,
  extractAllowedPreviewShortcut,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
} from "../src/views/workspace/htmlPreviewHelpers";
import { injectPreviewBridge } from "../src/views/workspace/usePreviewAssets";

describe("fix2 Cluster 1: HTML 预览安全校验与桥接注入", () => {
  it("V50-202/230: 拒绝零宽/BiDi、编码穿越/协议与本机/元数据地址", () => {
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
    expect(sanitizeExternalPreviewUrl("http://169.254.169.254/latest/meta-data/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://127.0.0.1:9222/json")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://localhost:3000/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://[::1]:8080/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://[::ffff:127.0.0.1]/")).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://docs.example.com/guide")).toBe(
      "https://docs.example.com/guide",
    );
  });

  it("V50-343: clampBlockedHref 不因畸形对象缺少 toString 抛错", () => {
    expect(clampBlockedHref({ toString: 123, valueOf: 123 })).toBe("[无效链接]");
    expect(clampBlockedHref(Object.create(null))).toBe("[无效链接]");
    expect(clampBlockedHref(null)).toBe("");
    expect(clampBlockedHref("javascript:\u200balert(1)")).toBe("javascript:alert(1)");
  });

  it("V50-346: clampPreviewScroll 钳制极端滚动值", () => {
    expect(clampPreviewScroll(1e300, -50)).toEqual({ x: MAX_PREVIEW_SCROLL, y: 0 });
    expect(clampPreviewScroll(Number.NaN, 10)).toBeNull();
  });

  it("V50-201/226/228 & S2-88: CSP 含 connect-src、支持 <?xml?> 与 <!DOCTYPEhtml>、捕获阶段拦截 init-port 并含暗色对比度保护", () => {
    const html = '<?xml version="1.0"?><!DOCTYPEhtml><html><head></head><body>hi</body></html>';
    const out = injectPreviewBridge(html);
    const doctypeIdx = out.indexOf("<!DOCTYPEhtml>");
    const bridgeIdx = out.indexOf("data-mesh-preview-bridge");
    expect(bridgeIdx).toBeGreaterThan(doctypeIdx);
    expect(out).toContain("connect-src data: blob:;");
    expect(out).toContain("stopImmediatePropagation");
    expect(out).toContain("HAS_HIDDEN");
    expect(out).toContain("data-mesh-keep-light");
    expect(out).toContain("syncMedia");
    expect(out).toContain("forwardShortcut");
    expect(out).toContain("},true);");
  });

  it("V50-456: extractAllowedPreviewShortcut 仅允许 Escape/Mod+K/Mod+Alt+E", () => {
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
});

describe("fix2 Cluster 1: HtmlDoubleBuffer 运行时防护", () => {
  let blobSeq = 0;

  beforeEach(() => {
    blobSeq = 0;
    vi.spyOn(URL, "createObjectURL").mockImplementation(() => `blob:fix2-${++blobSeq}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
    document.documentElement.dataset.theme = "light";
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
    delete document.documentElement.dataset.theme;
  });

  it("V50-226 & S2-111 #1/#2: 重复 onLoad 不二次签发 port2，且 port2 无法静默触发 onOpenLocal", async () => {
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
    let initCount = 0;
    let port: MessagePort | null = null;
    const frameWin = {
      postMessage: vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
        if (
          msg &&
          typeof msg === "object" &&
          (msg as { type?: string }).type === "mesh-preview-init-port"
        ) {
          initCount += 1;
          port = (transfer?.[0] as MessagePort | undefined) ?? null;
        }
      }),
    } as unknown as Window;
    Object.defineProperty(frame, "contentWindow", { value: frameWin, configurable: true });

    await act(async () => {
      fireEvent.load(frame);
    });
    expect(initCount).toBe(1);
    expect(port).not.toBeNull();

    // 经 port2 发送本地文件链接不得绕过人工确认条
    await act(async () => {
      port!.postMessage({ type: "mesh-preview-local-link", href: "secret.env" });
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(onOpenLocal).not.toHaveBeenCalled();
    expect(view.getByText(/本地链接：secret\.env/)).toBeTruthy();

    // 二次 onLoad 禁止签发第二个 port2
    await act(async () => {
      fireEvent.load(frame);
    });
    expect(initCount).toBe(1);
  });

  it("S2-111 #6: 原生非冒泡 iframe error 事件正确触发错误兜底并释放槽位", async () => {
    const view = render(
      <HtmlDoubleBuffer
        title="broken.html"
        html="<h1>broken</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
    expect(frame).toBeTruthy();

    await act(async () => {
      frame.dispatchEvent(new Event("error", { bubbles: false }));
    });
    expect(view.getByRole("alert").textContent).toContain("HTML 预览渲染失败");
    expect(view.container.querySelector("iframe")).toBeNull();
  });

  it("V50-315 & S2-111 #7: 新滚动上报会取消旧的 post-swap rAF，避免把页面拉回旧位置", async () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => {
      rafQueue[id - 1] = () => undefined;
    });

    const view = render(
      <HtmlDoubleBuffer
        title="scroll.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
      />,
    );
    const frame1 = view.container.querySelector("iframe") as HTMLIFrameElement;
    const win1 = { postMessage: vi.fn() } as unknown as Window;
    Object.defineProperty(frame1, "contentWindow", { value: win1, configurable: true });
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
    const standbyWin = {
      postMessage: vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
        if (
          msg &&
          typeof msg === "object" &&
          (msg as { type?: string }).type === "mesh-preview-init-port" &&
          transfer?.[0]
        ) {
          const p = transfer[0] as MessagePort;
          p.onmessage = (ev) => received.push(ev.data);
        }
      }),
    } as unknown as Window;
    Object.defineProperty(standby, "contentWindow", { value: standbyWin, configurable: true });

    fireEvent.load(standby);
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: standbyWin,
          data: { type: "mesh-preview-scroll-restored" },
        }),
      );
    });
    // 执行两帧切屏 rAF，此时 post-swap rAF 应已入队
    await act(async () => {
      const f1 = rafQueue.shift();
      f1?.(16);
      const f2 = rafQueue.shift();
      f2?.(32);
    });
    await new Promise((r) => setTimeout(r, 0));
    received.length = 0;

    // 在 post-swap rAF 触发前用户滚回 0
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: standbyWin,
          data: { type: "mesh-preview-scroll", x: 0, y: 0 },
        }),
      );
    });
    // 执行剩余队列不应再发送旧 y=250 恢复指令
    await act(async () => {
      while (rafQueue.length > 0) rafQueue.shift()?.(48);
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(received).toEqual([]);
  });

  it("V50-346 & V50-456: 高频外链洪水合并节流且透传 Escape 快捷键", async () => {
    vi.useFakeTimers();
    const onKeyDown = vi.fn();
    window.addEventListener("keydown", onKeyDown);

    try {
      const view = render(
        <HtmlDoubleBuffer
          title="flood.html"
          html="<h1>flood</h1>"
          onOpenExternal={vi.fn()}
          onCopyLink={vi.fn()}
        />,
      );
      const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
      const win = { postMessage: vi.fn() } as unknown as Window;
      Object.defineProperty(frame, "contentWindow", { value: win, configurable: true });
      fireEvent.load(frame);

      await act(async () => {
        for (let i = 0; i < 50; i += 1) {
          window.dispatchEvent(
            new MessageEvent("message", {
              source: win,
              data: {
                type: "mesh-preview-external-link",
                href: `https://example.com/${i}`,
              },
            }),
          );
        }
      });
      // 尾帧尚未 flush 时显示第 2 条
      expect(view.getByText("外部链接：https://example.com/1")).toBeTruthy();
      await act(async () => {
        vi.advanceTimersByTime(160);
      });
      // flush 后收敛到最后一条
      expect(view.getByText("外部链接：https://example.com/49")).toBeTruthy();

      await act(async () => {
        window.dispatchEvent(
          new MessageEvent("message", {
            source: win,
            data: { type: "mesh-preview-shortcut", key: "Escape" },
          }),
        );
      });
      expect(onKeyDown).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener("keydown", onKeyDown);
    }
  });
});
