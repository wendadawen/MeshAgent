// HTML 预览跨通道协议对齐回归：原生 meshpreview:// MessagePort、Escape 免激活与 SVG 净化上限。
// 隐藏/控制字符超集与剥离前 CR/LF 校验、SVG MIME 归一化。

import { act, cleanup, fireEvent, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as connection from "../src/state/connection";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { HtmlDoubleBuffer } from "../src/views/workspace/HtmlDoubleBuffer";
import {
  postToSlot,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
} from "../src/views/workspace/htmlPreviewHelpers";
import {
  MAX_INLINE_SVG_BYTES,
  MAX_INLINE_SVG_NODES,
  sanitizeSvgToDataUrl,
} from "../src/views/workspace/svgPreviewSanitize";
import { injectPreviewBridge, useMarkdownImages } from "../src/views/workspace/usePreviewAssets";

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

async function flushTwoRafs() {
  await act(async () => {
    await new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
  });
}

function attachFrameWindow(frame: HTMLIFrameElement) {
  let port: MessagePort | null = null;
  const postMessage = vi.fn((msg: unknown, _origin?: string, transfer?: Transferable[]) => {
    if (
      msg &&
      typeof msg === "object" &&
      (msg as { type?: string }).type === "mesh-preview-init-port" &&
      transfer?.[0]
    ) {
      port = transfer[0] as MessagePort;
    }
  });
  const win = { postMessage } as unknown as Window;
  Object.defineProperty(frame, "contentWindow", { value: win, configurable: true });
  return { win, postMessage, getPort: () => port };
}

describe("HTML 预览跨通道协议对齐与 SVG 净化回归", () => {
  beforeEach(() => {
    document.documentElement.dataset.theme = "light";
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    delete document.documentElement.dataset.theme;
  });

  it("原生 meshpreview:// 帧统一建立 MessagePort，收发本地链接与滚回且不冗余发主题", async () => {
    let previewSeq = 0;
    const releaseFns: Array<ReturnType<typeof vi.fn>> = [];
    vi.spyOn(connection, "canNativeHtmlPreview").mockReturnValue(true);
    vi.spyOn(connection, "createNativeHtmlPreview").mockImplementation(async () => {
      const id = ++previewSeq;
      const release = vi.fn();
      releaseFns.push(release);
      return { url: `meshpreview://localhost/preview-${id}`, release };
    });

    const onOpenLocal = vi.fn(() => true);
    const view = render(
      <HtmlDoubleBuffer
        title="native.html"
        html="<h1>V1</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
        onOpenLocal={onOpenLocal}
      />,
    );

    const frame1 = await waitFor(() => {
      const el = view.container.querySelector(
        'iframe[data-buffer-role="active"]',
      ) as HTMLIFrameElement | null;
      if (!el) throw new Error("native iframe missing");
      return el;
    });
    expect(frame1.getAttribute("src")).toBe("meshpreview://localhost/preview-1");

    const attached1 = attachFrameWindow(frame1);
    fireEvent.load(frame1);

    // 握手已携带主题，不得再冗余发一次 window.postMessage(mesh-preview-theme)
    expect(attached1.getPort()).not.toBeNull();
    expect(attached1.postMessage).toHaveBeenCalledTimes(1);
    expect(attached1.postMessage).toHaveBeenCalledWith(
      { type: "mesh-preview-init-port", theme: "light" },
      "*",
      expect.any(Array),
    );

    // 原生帧一旦建好端口，window.message 侧 local-link 与 external-link 均须拒收
    await act(async () => {
      window.dispatchEvent(
        new MessageEvent("message", {
          source: attached1.win,
          data: { type: "mesh-preview-local-link", href: "forged.html" },
        }),
      );
      window.dispatchEvent(
        new MessageEvent("message", {
          source: attached1.win,
          data: { type: "mesh-preview-external-link", href: "https://example.com" },
        }),
      );
    });
    expect(view.queryByText(/本地链接/)).toBeNull();
    expect(view.queryByText(/外部链接/)).toBeNull();

    // 经 MessagePort 投递本地链接弹出确认条并在点击后回调 onOpenLocal
    await act(async () => {
      attached1
        .getPort()!
        .postMessage({ type: "mesh-preview-local-link", href: "docs/guide.html" });
      await flushMessageChannel();
    });
    expect(view.getByText(/本地链接：docs\/guide\.html/)).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "打开" }));
    expect(onOpenLocal).toHaveBeenCalledWith("docs/guide.html");

    // 经 MessagePort 上报滚动并热重载 V2，确认恢复滚动走 standby 端口而非死端口
    await act(async () => {
      attached1.getPort()!.postMessage({ type: "mesh-preview-scroll", x: 8, y: 320 });
      await flushMessageChannel();
    });

    view.rerender(
      <HtmlDoubleBuffer
        title="native.html"
        html="<h1>V2</h1>"
        onOpenExternal={vi.fn()}
        onCopyLink={vi.fn()}
        onOpenLocal={onOpenLocal}
      />,
    );
    const standby = await waitFor(() => {
      const el = view.container.querySelector(
        'iframe[data-buffer-role="standby"]',
      ) as HTMLIFrameElement | null;
      if (!el) throw new Error("standby iframe missing");
      return el;
    });
    const standbyMessages: unknown[] = [];
    const attached2 = attachFrameWindow(standby);
    fireEvent.load(standby);
    expect(attached2.getPort()).not.toBeNull();
    attached2.getPort()!.onmessage = (ev) => standbyMessages.push(ev.data);
    await flushMessageChannel();
    expect(standbyMessages).toContainEqual({ type: "mesh-preview-restore-scroll", x: 8, y: 320 });

    await act(async () => {
      attached2.getPort()!.postMessage({ type: "mesh-preview-scroll-restored" });
      await flushMessageChannel();
    });
    await flushTwoRafs();
    await waitFor(() => {
      expect(releaseFns[0]).toHaveBeenCalledTimes(1);
      expect(
        view.container.querySelector('iframe[data-buffer-role="active"]')?.getAttribute("src"),
      ).toBe("meshpreview://localhost/preview-2");
    });
  });

  it("全屏停留超 5s 无用户激活时仍透传 Escape，非 Escape 快捷键仍受用户激活限制", async () => {
    vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:esc-test");
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => undefined);
    const origActivation = (navigator as { userActivation?: unknown }).userActivation;
    Object.defineProperty(navigator, "userActivation", {
      value: { isActive: false, hasBeenActive: true },
      configurable: true,
    });
    const keys: string[] = [];
    const onKeyDown = (e: KeyboardEvent) => keys.push(e.key);
    window.addEventListener("keydown", onKeyDown);
    try {
      const view = render(
        <HtmlDoubleBuffer
          title="esc.html"
          html="<h1>esc</h1>"
          onOpenExternal={vi.fn()}
          onCopyLink={vi.fn()}
        />,
      );
      const frame = view.container.querySelector("iframe") as HTMLIFrameElement;
      const attached = attachFrameWindow(frame);
      fireEvent.load(frame);

      await act(async () => {
        attached.getPort()!.postMessage({ type: "mesh-preview-shortcut", key: "k", metaKey: true });
        await flushMessageChannel();
      });
      expect(keys).toEqual([]);

      await act(async () => {
        attached.getPort()!.postMessage({ type: "mesh-preview-shortcut", key: "Escape" });
        await flushMessageChannel();
      });
      expect(keys).toEqual(["Escape"]);
    } finally {
      window.removeEventListener("keydown", onKeyDown);
      Object.defineProperty(navigator, "userActivation", {
        value: origActivation,
        configurable: true,
      });
    }
  });

  it("对齐隐藏/控制字符超集与剥离前 CR/LF 校验，并归一化带参数 SVG MIME", async () => {
    const script = injectPreviewBridge("<html><head></head><body>ok</body></html>");
    expect(script).toContain("\\u007f-\\u009f\\u00ad\\u061c\\u200b-\\u200f\\u2028-\\u202f");
    expect(script).toContain(
      'function isSameOriginAnchor(raw){if(raw.indexOf("\\n")>=0||raw.indexOf("\\r")>=0)return false;',
    );
    expect(script).toContain("if(isSameOriginAnchor(rawAttr))return;");

    for (const ch of ["\u0085", "\u00ad", "\u2028", "\u2029", "\u202f", "\n", "\r"]) {
      expect(sanitizeExternalPreviewUrl(`https://example.com/a${ch}b`)).toBeNull();
      expect(sanitizeLocalPreviewHref(`docs/a${ch}b.html`)).toBeNull();
    }
    // 连续两次调用结果一致（无全局正则 lastIndex 状态漂移）
    expect(sanitizeLocalPreviewHref("docs/a\u0085.html")).toBeNull();
    expect(sanitizeLocalPreviewHref("docs/a\u0085.html")).toBeNull();
    expect(sanitizeLocalPreviewHref("docs/ok.html")).toBe("docs/ok.html");

    useMesh.setState({ hubId: "hub-svg" });
    const readSpy = vi.spyOn(workspace, "readWorkspaceFile");
    const dirtySvg =
      '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" onload="alert(1)">' +
      "<script>alert(2)</script>" +
      "<foreignObject><div>x</div></foreignObject>" +
      "<iframe src='https://evil.example'></iframe>" +
      "<object data='x'></object>" +
      "<embed src='x'/>" +
      '<a href="javascript:alert(3)" xlink:href="data:text/html,&lt;script&gt;alert(4)&lt;/script&gt;"><rect width="10" height="10"/></a>' +
      '<circle cx="5" cy="5" r="4" onclick="alert(5)"/>' +
      "</svg>";
    readSpy.mockResolvedValueOnce({
      path: "docs/icon.svg",
      content: dirtySvg,
      truncated: false,
      binary: false,
      size: dirtySvg.length,
      mime_type: "IMAGE/SVG+XML; charset=utf-8",
      data_base64: null,
    });
    readSpy.mockResolvedValueOnce({
      path: "docs/pic.svg",
      content: "",
      truncated: false,
      binary: true,
      size: dirtySvg.length,
      mime_type: "Image/Svg+Xml; charset=UTF-8",
      data_base64: btoa(dirtySvg),
    });
    readSpy.mockResolvedValueOnce({
      path: "docs/broken.svg",
      content: "",
      truncated: false,
      binary: true,
      size: 8,
      mime_type: "image/svg+xml",
      data_base64: "!!!not-base64!!!",
    });

    const { result } = renderHook(() => useMarkdownImages("hub-svg", "s1", "docs/readme.md", 0));
    const inlineUrl = await result.current("./icon.svg");
    const b64Url = await result.current("./pic.svg");
    const brokenUrl = await result.current("./broken.svg");
    expect(inlineUrl?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    expect(b64Url?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    expect(brokenUrl).toBeNull();

    for (const url of [inlineUrl!, b64Url!]) {
      const decoded = atob(url.slice("data:image/svg+xml;base64,".length));
      expect(decoded).toContain("<circle");
      expect(decoded).not.toMatch(/<script/i);
      expect(decoded).not.toMatch(/<foreignObject/i);
      expect(decoded).not.toMatch(/<iframe/i);
      expect(decoded).not.toMatch(/<object/i);
      expect(decoded).not.toMatch(/<embed/i);
      expect(decoded).not.toMatch(/\bonload=/i);
      expect(decoded).not.toMatch(/\bonclick=/i);
      expect(decoded).not.toMatch(/javascript:/i);
      expect(decoded).not.toMatch(/data:text\/html/i);
    }
  });

  it("补齐 bogus comment 跳过、documentElement 空值保护、端口建立后双端封口", () => {
    const htmlWithBogus =
      "<!bogus comment><!DOCTYPE html><html><head></head><body>ok</body></html>";
    const injected = injectPreviewBridge(htmlWithBogus);
    expect(injected.indexOf("data-mesh-preview-bridge")).toBeGreaterThan(
      injected.indexOf("<!DOCTYPE html>"),
    );
    expect(injected).toContain(
      "function syncContrast(t){var d=document.documentElement,b=document.body;if(!d)return;",
    );
    expect(injected).toContain(
      'var d=document.documentElement;if(!d)return;d.setAttribute("data-theme",t);',
    );
    expect(injected).toContain("}return;}if(port)return;handleHostMsg(d);");

    const winPost = vi.fn();
    const fakeFrame = { contentWindow: { postMessage: winPost } } as unknown as HTMLIFrameElement;
    const throwingPort = {
      postMessage: vi.fn(() => {
        throw new Error("port closed");
      }),
    } as unknown as MessagePort;
    postToSlot(fakeFrame, throwingPort, { type: "mesh-preview-theme", theme: "dark" });
    expect(throwingPort.postMessage).toHaveBeenCalledTimes(1);
    expect(winPost).not.toHaveBeenCalled();
  });

  it("静态 SVG 净化强制字节与节点上限，保留安全同文档 <use> 并拦截外部/data:/循环 <use>", () => {
    const oversized = `<svg xmlns="http://www.w3.org/2000/svg">${"a".repeat(MAX_INLINE_SVG_BYTES + 16)}</svg>`;
    expect(sanitizeSvgToDataUrl(oversized)).toBeNull();

    const tooManyNodes = `<svg xmlns="http://www.w3.org/2000/svg">${"<g/>".repeat(MAX_INLINE_SVG_NODES)}</svg>`;
    expect(sanitizeSvgToDataUrl(tooManyNodes)).toBeNull();

    const validUseSvg =
      '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">' +
      '<defs><path id="glyph-1" d="M0 0 L10 10"/></defs>' +
      '<use href="#glyph-1" x="2" y="3"/>' +
      '<use xlink:href="#glyph-1" x="4" y="5"/>' +
      '<use href="https://evil.example/a.svg#x"/>' +
      '<use href="data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="/>' +
      "</svg>";
    const sanitizedUrl = sanitizeSvgToDataUrl(validUseSvg);
    expect(sanitizedUrl?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const decoded = atob(sanitizedUrl!.slice("data:image/svg+xml;base64,".length));
    expect(decoded).toContain('href="#glyph-1"');
    expect(decoded).toContain('xlink:href="#glyph-1"');
    expect(decoded).not.toContain("evil.example");
    expect(decoded).not.toContain("data:image/svg+xml");

    const cyclicUseSvg =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      '<defs><g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g></defs>' +
      '<use href="#a"/>' +
      "</svg>";
    expect(sanitizeSvgToDataUrl(cyclicUseSvg)).toBeNull();

    // <use> 自环与互环拦截
    const selfUseSvg = '<svg xmlns="http://www.w3.org/2000/svg"><use id="u0" href="#u0"/></svg>';
    expect(sanitizeSvgToDataUrl(selfUseSvg)).toBeNull();
    const mutualUseSvg =
      '<svg xmlns="http://www.w3.org/2000/svg"><use id="u1" href="#u2"/><use id="u2" href="#u1"/></svg>';
    expect(sanitizeSvgToDataUrl(mutualUseSvg)).toBeNull();

    // 30 层 <use> -> <use> 链式指数展开拒绝
    const expDefs = ['<g id="l0"><rect/><rect/></g>'];
    for (let i = 1; i <= 30; i += 1) {
      expDefs.push(`<g id="l${i}"><use href="#l${i - 1}"/><use href="#l${i - 1}"/></g>`);
    }
    const expUseSvg = `<svg xmlns="http://www.w3.org/2000/svg"><defs>${expDefs.join("")}</defs><use id="u0" href="#l30"/></svg>`;
    expect(sanitizeSvgToDataUrl(expUseSvg)).toBeNull();

    // 单跳 <g>(5000) -> <use id="u"> -> 5000×<use href="#u">（总原始节点 < 20000，但展开超限）拒绝
    const singleHopSvg =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      `<defs><g id="big">${"<r/>".repeat(5000)}</g><use id="u" href="#big"/></defs>` +
      `${'<use href="#u"/>'.repeat(5000)}` +
      "</svg>";
    expect(sanitizeSvgToDataUrl(singleHopSvg)).toBeNull();

    // 空白填充诱饵 id=" a " 无法遮蔽真实炸弹 id="a"
    const decoyIdSvg =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      `<defs><g id=" a "><rect/></g><g id="a">${"<rect/>".repeat(10_005)}</g></defs>` +
      '<use href="#a"/><use href="#a"/>' +
      "</svg>";
    expect(sanitizeSvgToDataUrl(decoyIdSvg)).toBeNull();

    // CSS 反斜杠转义 url() 拦截
    const escapedUrlSvg =
      '<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10" fill="\\75 rl(https://evil/x)"/></svg>';
    const escapedOut = sanitizeSvgToDataUrl(escapedUrlSvg);
    expect(escapedOut?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const escapedDecoded = atob(escapedOut!.slice("data:image/svg+xml;base64,".length));
    expect(escapedDecoded).not.toContain("evil");
    expect(escapedDecoded).not.toContain("fill=");

    // 拦截云元数据主机名 metadata.google.internal
    expect(
      sanitizeExternalPreviewUrl("http://metadata.google.internal/computeMetadata/v1/"),
    ).toBeNull();
    expect(sanitizeExternalPreviewUrl("https://METADATA.GOOGLE.INTERNAL./")).toBeNull();
    expect(sanitizeExternalPreviewUrl("http://sub.metadata.google.internal/")).toBeNull();

    // 预算计入清洗后存活节点总数：19000 普通节点 + 500 节点 <g> + 3×<use> 展开总计超 20000 须拒绝
    const survivingBudgetSvg =
      '<svg xmlns="http://www.w3.org/2000/svg">' +
      `${"<p/>".repeat(19_000)}` +
      `<defs><g id="chunk">${"<r/>".repeat(500)}</g></defs>` +
      '<use href="#chunk"/><use href="#chunk"/><use href="#chunk"/>' +
      "</svg>";
    expect(sanitizeSvgToDataUrl(survivingBudgetSvg)).toBeNull();

    // 非 <a> SVG 元素仅放行 #fragment 内部引用，剥离外部 https:// href / xlink:href
    const externalRefsSvg =
      '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">' +
      '<defs><linearGradient id="g0"/><linearGradient id="g1" href="https://evil.example/g.svg#a"/>' +
      '<filter id="f1" xlink:href="https://evil.example/f.svg#b"/>' +
      '<pattern id="p1" href="#g0"/></defs>' +
      '<text><textPath href="https://evil.example/t.svg#c">hi</textPath></text>' +
      '<animateMotion><mpath xlink:href="https://evil.example/m.svg#d"/></animateMotion>' +
      '<a href="https://docs.example.com/ok"><rect width="1" height="1"/></a>' +
      "</svg>";
    const refsOut = sanitizeSvgToDataUrl(externalRefsSvg);
    expect(refsOut?.startsWith("data:image/svg+xml;base64,")).toBe(true);
    const refsDecoded = atob(refsOut!.slice("data:image/svg+xml;base64,".length));
    expect(refsDecoded).not.toContain("evil.example");
    expect(refsDecoded).toContain('href="#g0"');
    expect(refsDecoded).toContain('href="https://docs.example.com/ok"');
  });
});
