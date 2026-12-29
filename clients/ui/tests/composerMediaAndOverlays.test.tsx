// 附件图片防 OOM 与 Canvas 回落、撤销栈粘贴、切 Hub 守卫、Select/Popover/QuickSwitcher 与 Mermaid 队列回归测试。
// Select 单次键盘触发、overlayCore 监听过滤与 IME、QuickSwitcher 视口、ImageAttachments、Mermaid 队列与 Lightbox。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ImageAttachments } from "../src/components/ImageAttachments";
import { Lightbox } from "../src/components/Lightbox";
import { MermaidBlock } from "../src/components/MermaidBlock";
import { useDismissOnObscured, useViewportReposition } from "../src/components/overlayCore";
import { Popover } from "../src/components/overlays";
import { Select } from "../src/components/Select";
import { useMesh } from "../src/state/store";
import { Composer } from "../src/views/composer/Composer";
import * as ComposerParts from "../src/views/composer/ComposerParts";
import {
  compressImageIfNeeded,
  readImageDimensions,
  verifyImageDecodable,
} from "../src/views/composer/imageCompress";
import { QuickSwitcher } from "../src/views/sidebar/QuickSwitcher";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

function makePngBytes(width: number, height: number, totalSize = 64): Uint8Array<ArrayBuffer> {
  const buf = new Uint8Array(Math.max(totalSize, 24));
  buf.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0);
  const view = new DataView(buf.buffer);
  view.setUint32(8, 13, false);
  buf.set([0x49, 0x48, 0x44, 0x52], 12);
  view.setUint32(16, width, false);
  view.setUint32(20, height, false);
  return buf;
}

function makeGifBytes(width: number, height: number): Uint8Array<ArrayBuffer> {
  const buf = new Uint8Array(10);
  buf.set([0x47, 0x49, 0x46, 0x38, 0x39, 0x61], 0);
  const view = new DataView(buf.buffer);
  view.setUint16(6, width, true);
  view.setUint16(8, height, true);
  return buf;
}

function makeWebpVp8xBytes(width: number, height: number): Uint8Array<ArrayBuffer> {
  const buf = new Uint8Array(30);
  buf.set([0x52, 0x49, 0x46, 0x46], 0);
  buf.set([0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38, 0x58], 8);
  const w = width - 1;
  const h = height - 1;
  buf[24] = w & 0xff;
  buf[25] = (w >> 8) & 0xff;
  buf[26] = (w >> 16) & 0xff;
  buf[27] = h & 0xff;
  buf[28] = (h >> 8) & 0xff;
  buf[29] = (h >> 16) & 0xff;
  return buf;
}

function makeJpegBytes(width: number, height: number): Uint8Array<ArrayBuffer> {
  const buf = new Uint8Array(16);
  buf.set([0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08], 0);
  const view = new DataView(buf.buffer);
  view.setUint16(7, height, false);
  view.setUint16(9, width, false);
  return buf;
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("图片解码防 OOM、OffscreenCanvas 回落 DOM Canvas、粘贴撤销栈与切 Hub 守卫", () => {
  it("readImageDimensions 准确识别 PNG/GIF/WebP/JPEG 尺寸头", async () => {
    expect(await readImageDimensions(new Blob([makePngBytes(4000, 3000)]))).toEqual({
      width: 4000,
      height: 3000,
    });
    expect(await readImageDimensions(new Blob([makeGifBytes(640, 480)]))).toEqual({
      width: 640,
      height: 480,
    });
    expect(await readImageDimensions(new Blob([makeWebpVp8xBytes(1920, 1080)]))).toEqual({
      width: 1920,
      height: 1080,
    });
    expect(await readImageDimensions(new Blob([makeJpegBytes(1200, 1600)]))).toEqual({
      width: 1200,
      height: 1600,
    });
  });

  it("16000×16000 PNG 预检直接拦截不调 createImageBitmap；4000×3000 传 resizeWidth 降采样", async () => {
    const origBitmap = (globalThis as { createImageBitmap?: unknown }).createImageBitmap;
    const origOffscreen = (globalThis as { OffscreenCanvas?: unknown }).OffscreenCanvas;
    const bitmapMock = vi.fn(async () => ({ width: 2048, height: 1536, close: vi.fn() }));
    (globalThis as { createImageBitmap?: unknown }).createImageBitmap = bitmapMock;

    try {
      const bomb = new File([makePngBytes(16_000, 16_000, 400 * 1024)], "bomb.png", {
        type: "image/png",
      });
      expect(await verifyImageDecodable(bomb)).toBe(false);
      expect(await compressImageIfNeeded(bomb, "image/png")).toBeNull();
      expect(bitmapMock).not.toHaveBeenCalled();

      // 未识别头但解码返回超像素位图时也会关闭位图并拒绝。
      bitmapMock.mockResolvedValueOnce({ width: 16_000, height: 16_000, close: vi.fn() });
      const unknownBomb = new File([new Uint8Array(400 * 1024)], "raw.png", { type: "image/png" });
      expect(await compressImageIfNeeded(unknownBomb, "image/png")).toBeNull();

      // OffscreenCanvas.convertToBlob 返回 null 时继续 fallthrough 到 DOM <canvas>.toBlob。
      class FakeOffscreenCanvas {
        width = 0;
        height = 0;
        constructor(w: number, h: number) {
          this.width = w;
          this.height = h;
        }
        getContext() {
          return { drawImage: vi.fn() };
        }
        async convertToBlob() {
          return null;
        }
      }
      (globalThis as { OffscreenCanvas?: unknown }).OffscreenCanvas = FakeOffscreenCanvas;
      const webpBlob = new Blob([new Uint8Array(50 * 1024)], { type: "image/webp" });
      const domToBlob = vi.fn((cb: BlobCallback) => cb(webpBlob));
      const origCreateElement = document.createElement.bind(document);
      vi.spyOn(document, "createElement").mockImplementation((tag: string) => {
        if (tag === "canvas") {
          return {
            width: 0,
            height: 0,
            getContext: () => ({ drawImage: vi.fn() }),
            toBlob: domToBlob,
          } as unknown as HTMLCanvasElement;
        }
        return origCreateElement(tag);
      });

      const normal = new File([makePngBytes(4000, 3000, 400 * 1024)], "photo.png", {
        type: "image/png",
      });
      const result = await compressImageIfNeeded(normal, "image/png");
      expect(bitmapMock).toHaveBeenLastCalledWith(normal, {
        imageOrientation: "from-image",
        resizeWidth: 2048,
        resizeQuality: "high",
      });
      expect(domToBlob).toHaveBeenCalledTimes(1);
      expect(result).toEqual({ blob: webpBlob, mime: "image/webp" });

      // 无需缩放的常规图片也显式传 imageOrientation: "from-image"。
      const small = new File([makePngBytes(1024, 768, 400 * 1024)], "small.png", {
        type: "image/png",
      });
      await compressImageIfNeeded(small, "image/png");
      expect(bitmapMock).toHaveBeenLastCalledWith(small, {
        imageOrientation: "from-image",
      });
    } finally {
      (globalThis as { createImageBitmap?: unknown }).createImageBitmap = origBitmap;
      (globalThis as { OffscreenCanvas?: unknown }).OffscreenCanvas = origOffscreen;
    }
  });

  it("JPEG SOF 位于 256 KB 之后仍按段头跳读拦截超分辨率；超过 256 段安全放弃", async () => {
    const buildAppSegment = (payloadLen: number) => {
      const seg = new Uint8Array(2 + 2 + payloadLen);
      seg[0] = 0xff;
      seg[1] = 0xe1;
      const v = new DataView(seg.buffer);
      v.setUint16(2, 2 + payloadLen, false);
      return seg;
    };
    const appSegs = Array.from({ length: 6 }, () => buildAppSegment(60_000));
    const sof = new Uint8Array(11);
    sof.set([0xff, 0xc0, 0x00, 0x0b, 0x08], 0);
    const sofView = new DataView(sof.buffer);
    sofView.setUint16(5, 16_000, false);
    sofView.setUint16(7, 16_000, false);
    const largeExifJpeg = new File([new Uint8Array([0xff, 0xd8]), ...appSegs, sof], "big.jpg", {
      type: "image/jpeg",
    });
    expect(largeExifJpeg.size).toBeGreaterThan(350 * 1024);
    expect(await readImageDimensions(largeExifJpeg)).toEqual({ width: 16_000, height: 16_000 });

    const origBitmap = (globalThis as { createImageBitmap?: unknown }).createImageBitmap;
    const bitmapMock = vi.fn();
    (globalThis as { createImageBitmap?: unknown }).createImageBitmap = bitmapMock;
    try {
      expect(await verifyImageDecodable(largeExifJpeg)).toBe(false);
      expect(await compressImageIfNeeded(largeExifJpeg, "image/jpeg")).toBeNull();
      expect(bitmapMock).not.toHaveBeenCalled();
    } finally {
      (globalThis as { createImageBitmap?: unknown }).createImageBitmap = origBitmap;
    }

    const manyApp = Array.from({ length: 260 }, () => buildAppSegment(4));
    const noisyJpeg = new Blob([new Uint8Array([0xff, 0xd8]), ...manyApp, sof]);
    expect(await readImageDimensions(noisyJpeg)).toBeNull();
  });

  it("sanitizeImageName 对齐后端 session_validate.rs 规则并按 255 码点保留扩展名截断", () => {
    expect(ComposerParts.sanitizeImageName("my..photo.png")).toBe("my.photo.png");
    expect(ComposerParts.sanitizeImageName("dir/sub\\a...b.jpg")).toBe("a.b.jpg");
    expect(ComposerParts.sanitizeImageName("a\u202Egpj\u200B\u0000.png")).toBe("agpj.png");
    expect(ComposerParts.sanitizeImageName("..")).toBe("粘贴的图片.png");
    expect(ComposerParts.sanitizeImageName("   ")).toBe("粘贴的图片.png");
    expect(ComposerParts.sanitizeImageName("../../")).toBe("粘贴的图片.png");

    const dotEdge = ComposerParts.sanitizeImageName(`${"a".repeat(250)}.b.png`);
    expect(dotEdge).toBe(`${"a".repeat(250)}.png`);
    expect(dotEdge.includes("..")).toBe(false);
    expect(Array.from(dotEdge).length).toBeLessThanOrEqual(255);

    const emojiLong = ComposerParts.sanitizeImageName(`${"😀".repeat(260)}.webp`);
    expect(Array.from(emojiLong).length).toBe(255);
    expect(emojiLong.endsWith(".webp")).toBe(true);
    expect(emojiLong.includes("..")).toBe(false);
  });

  it("composerImages 精确按 16 MiB Base64 字节总上限拦截，不放行超出后端网关阈值的附件", async () => {
    const s1 = testSession({ id: "fix13-b64" });
    resetMeshState({ hubId: "hub-1", sessions: [s1], activeId: s1.id, toasts: [] });
    const exact8MiB = "A".repeat(8 * 1024 * 1024);
    const seq = ["0", "1", "2"];
    let idx = 0;
    vi.spyOn(ComposerParts, "readImage").mockImplementation(async (f, mime) => {
      const ch = seq[idx++] ?? "9";
      return {
        name: f.name,
        mime_type: mime || "image/png",
        data_base64: idx <= 2 ? `${ch}${exact8MiB.slice(1)}` : "QUFB",
      };
    });
    const view = render(<Composer session={s1} />);
    const input = screen.getByRole("textbox");
    const mb6 = 6 * 1024 * 1024;
    const f1 = Object.defineProperty(new File(["x"], "p1.png", { type: "image/png" }), "size", {
      value: mb6,
    });
    const f2 = Object.defineProperty(new File(["x"], "p2.png", { type: "image/png" }), "size", {
      value: mb6,
    });
    const f3 = new File(["x"], "tiny.png", { type: "image/png" });
    fireEvent.paste(input, { clipboardData: { files: [f1, f2, f3] } });
    // 卸载视图避免 jsdom 对两段 8 MiB data URL 执行极慢的 URL 解析，直接断言队列入账结果。
    view.unmount();
    await waitFor(() => expect(useMesh.getState().drafts[s1.id]?.images).toHaveLength(2));
    expect(
      useMesh.getState().toasts.some((t) => t.text.includes("图片总大小不能超过 16 MB（编码后）")),
    ).toBe(true);
  });

  it("混合粘贴优先 execCommand(insertText) 保留撤销栈；切 Hub 后不误弹不支持图片 Toast", async () => {
    const s1 = testSession({ id: "fix13-s1" });
    resetMeshState({ hubId: "hub-1", sessions: [s1], activeId: s1.id, toasts: [] });
    const readGate = deferred<{ name: string; mime_type: string; data_base64: string } | null>();
    vi.spyOn(ComposerParts, "readImage").mockReturnValueOnce(readGate.promise);

    const origExec = document.execCommand;
    const execMock = vi.fn((cmd: string, _ui?: boolean, value?: string) => {
      if (cmd !== "insertText") return false;
      const active = document.activeElement;
      if (active instanceof HTMLTextAreaElement && value) {
        active.value = `${active.value}${value}`;
        return true;
      }
      return false;
    });
    document.execCommand = execMock as typeof document.execCommand;
    try {
      const view = render(<Composer session={s1} />);
      const input = screen.getByRole<HTMLTextAreaElement>("textbox");
      input.focus();
      fireEvent.paste(input, {
        clipboardData: {
          files: [new File(["x"], "shot.png", { type: "image/png" })],
          getData: (t: string) => (t === "text/plain" ? "保留撤销" : ""),
        },
      });
      expect(execMock).toHaveBeenCalledWith("insertText", false, "保留撤销");
      expect(input.value).toBe("保留撤销");

      // 在异步读图挂起期间切换 Hub 并让新模型不支持图片，不应误弹 toast。
      act(() => {
        useMesh.setState({ hubId: "hub-2", toasts: [] });
      });
      await act(async () => {
        readGate.resolve({ name: "shot.png", mime_type: "image/png", data_base64: "QUFB" });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useMesh.getState().toasts).toHaveLength(0);
      view.unmount();
    } finally {
      document.execCommand = origExec;
    }
  });
});

describe("Select 单次键盘触发、overlayCore 监听过滤与 IME、QuickSwitcher 视口", () => {
  it("Select 在 option 上按 ArrowDown 仅移动 1 格、Enter/Space 仅触发一次 onChange、Escape 关闭回焦", () => {
    const onChange = vi.fn();
    render(
      <Select
        title="选项"
        value="a"
        onChange={onChange}
        groups={[
          {
            options: [
              { value: "a", label: "甲" },
              { value: "b", label: "乙" },
              { value: "c", label: "丙" },
            ],
          },
        ]}
      />,
    );
    const trigger = screen.getByRole("combobox", { name: "选项" });
    fireEvent.click(trigger);
    const optA = screen.getByRole("option", { name: "甲" });
    expect(document.activeElement).toBe(optA);

    fireEvent.keyDown(optA, { key: "ArrowDown" });
    const optB = screen.getByRole("option", { name: "乙" });
    expect(document.activeElement).toBe(optB);

    fireEvent.keyDown(optB, { key: "Enter" });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith("b");
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);

    fireEvent.click(trigger);
    fireEvent.keyDown(screen.getByRole("option", { name: "甲" }), { key: " " });
    expect(onChange).toHaveBeenCalledTimes(1); // value 已是 a，且不应二次回调

    fireEvent.click(trigger);
    fireEvent.keyDown(screen.getByRole("option", { name: "甲" }), { key: "Escape" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("useDismissOnObscured 忽略流式文本节点不跑全量 querySelectorAll，仍拦截新增 dialog", async () => {
    const onClose = vi.fn();
    const qsSpy = vi.spyOn(document, "querySelectorAll");
    function Harness() {
      const anchorRef = useRef<HTMLDivElement>(null);
      const popRef = useRef<HTMLDivElement>(null);
      useDismissOnObscured(anchorRef, popRef, true, onClose);
      return (
        <div>
          <div ref={anchorRef} />
          <div ref={popRef} />
        </div>
      );
    }
    const { container } = render(<Harness />);
    qsSpy.mockClear();

    await act(async () => {
      container.appendChild(document.createTextNode("流式文本增量"));
      const span = document.createElement("span");
      span.textContent = "叶子节点";
      container.appendChild(span);
      await Promise.resolve();
    });
    expect(qsSpy).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    const dlg = document.createElement("div");
    dlg.setAttribute("role", "dialog");
    await act(async () => {
      document.body.appendChild(dlg);
      await Promise.resolve();
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    dlg.remove();
  });

  it("useViewportReposition 忽略内部与非布局 transitionrun，并在 transitioncancel 及时停 rAF", () => {
    const place = vi.fn();
    const rafMock = vi.spyOn(window, "requestAnimationFrame").mockImplementation(() => 42);
    const cafMock = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);
    function Harness() {
      const ref = useRef<HTMLDivElement>(null);
      useViewportReposition(ref, place);
      return (
        <div ref={ref} data-testid="pop-target">
          <span data-testid="pop-child" />
        </div>
      );
    }
    render(<Harness />);
    place.mockClear();
    rafMock.mockClear();
    cafMock.mockClear();

    const fireTrans = (el: Element, type: string, propertyName: string) => {
      const ev = new Event(type, { bubbles: true });
      Object.defineProperty(ev, "propertyName", { value: propertyName });
      el.dispatchEvent(ev);
    };
    fireTrans(screen.getByTestId("pop-child"), "transitionrun", "width");
    fireTrans(document.body, "transitionrun", "opacity");
    expect(rafMock).not.toHaveBeenCalled();

    fireTrans(document.body, "transitionrun", "width");
    expect(rafMock).toHaveBeenCalledTimes(1);
    fireTrans(document.body, "transitioncancel", "width");
    expect(cafMock).toHaveBeenCalledWith(42);
  });

  it("Popover 忽略 WKWebView keyCode=229/Process 输入法按键；QuickSwitcher 绑定 --ovl-top/--ovl-h", () => {
    const origVv = window.visualViewport;
    const listeners = new Map<string, Set<EventListener>>();
    const fakeVv = {
      offsetTop: 12,
      offsetLeft: 0,
      width: 390,
      height: 360,
      addEventListener: (t: string, cb: EventListener) => {
        if (!listeners.has(t)) listeners.set(t, new Set());
        listeners.get(t)!.add(cb);
      },
      removeEventListener: (t: string, cb: EventListener) => {
        listeners.get(t)?.delete(cb);
      },
    };
    Object.defineProperty(window, "visualViewport", { value: fakeVv, configurable: true });
    try {
      const popView = render(
        <Popover placement="below-start">
          <button type="button">项</button>
        </Popover>,
      );
      const item = screen.getByRole("button", { name: "项" });
      item.focus();
      const imeEv = new KeyboardEvent("keydown", {
        key: "Process",
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(imeEv, "keyCode", { value: 229 });
      window.dispatchEvent(imeEv);
      expect(imeEv.defaultPrevented).toBe(false);
      popView.unmount();

      resetMeshState({ hubId: "h1", sessions: [testSession({ id: "s1" })], activeId: "s1" });
      render(<QuickSwitcher open onClose={() => undefined} />);
      const ovl = document.querySelector<HTMLElement>('[role="dialog"]')?.parentElement;
      expect(ovl?.style.getPropertyValue("--ovl-top")).toBe("12px");
      expect(ovl?.style.getPropertyValue("--ovl-h")).toBe("360px");

      fakeVv.height = 280;
      act(() => listeners.get("resize")?.forEach((cb) => cb(new Event("resize"))));
      expect(ovl?.style.getPropertyValue("--ovl-h")).toBe("280px");
    } finally {
      Object.defineProperty(window, "visualViewport", { value: origVv, configurable: true });
    }
  });
});

describe("ImageAttachments / MermaidBlock 队列 / Lightbox 纯函数回归", () => {
  it("ImageAttachments 通过 WeakSet 标记破图且替换新对象后可重新尝试加载", () => {
    const img1 = { name: "a.png", mime_type: "image/png", data_base64: "QUFB" };
    const view = render(<ImageAttachments images={[img1]} />);
    const el = view.container.querySelector("img")!;
    fireEvent.error(el);
    expect(view.container.querySelectorAll("img")).toHaveLength(0);

    const img1Retry = { ...img1 };
    view.rerender(<ImageAttachments images={[img1Retry]} />);
    expect(view.container.querySelectorAll("img")).toHaveLength(1);
  });

  it("MermaidBlock 取消时仍等待原始 render() settle 并清理临时 DOM 后再释放队列", async () => {
    const first = deferred<{ svg: string }>();
    let firstId = "";
    const callOrder: string[] = [];
    mermaidMock.render.mockImplementation((id) => {
      callOrder.push(id);
      if (!firstId) {
        firstId = id;
        return first.promise;
      }
      return Promise.resolve({
        svg: `<svg xmlns="http://www.w3.org/2000/svg"><text>第二张</text></svg>`,
      });
    });

    const v1 = render(<MermaidBlock code="graph TD; A-->B;" />);
    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
    v1.unmount();

    const lateNode = document.createElement("div");
    lateNode.id = `d${firstId}`;
    document.body.appendChild(lateNode);

    render(<MermaidBlock code="graph TD; C-->D;" />);
    await Promise.resolve();
    await Promise.resolve();
    expect(mermaidMock.render).toHaveBeenCalledTimes(1);

    await act(async () => {
      first.resolve({ svg: `<svg xmlns="http://www.w3.org/2000/svg"><text>第一张</text></svg>` });
      await Promise.resolve();
    });
    await screen.findByText("第二张");
    expect(mermaidMock.render).toHaveBeenCalledTimes(2);
    expect(document.getElementById(`d${firstId}`)).toBeNull();
  });

  it("MermaidBlock 遇到永不 settle 的 api.render 超时及宽限期满后释放队列且迟到仍清理 DOM", async () => {
    vi.useFakeTimers();
    const hung = deferred<{ svg: string }>();
    let hungId = "";
    mermaidMock.render.mockImplementation((id) => {
      if (!hungId) {
        hungId = id;
        return hung.promise;
      }
      return Promise.resolve({
        svg: `<svg xmlns="http://www.w3.org/2000/svg"><text>队列已恢复</text></svg>`,
      });
    });

    const flush = async (ticks = 12) => {
      for (let i = 0; i < ticks; i += 1) await Promise.resolve();
    };

    render(<MermaidBlock code="graph TD; HANG-->LOOP;" />);
    await act(flush);
    expect(mermaidMock.render).toHaveBeenCalledTimes(1);

    const lateNode = document.createElement("div");
    lateNode.id = `d${hungId}`;
    document.body.appendChild(lateNode);

    render(<MermaidBlock code="graph TD; OK-->NEXT;" />);
    await act(flush);
    expect(mermaidMock.render).toHaveBeenCalledTimes(1);

    // 8s 渲染超时：第一张立即降级显示源码提示，队列处于 4s 额外等待宽限期内尚未放行第二张。
    await act(async () => {
      vi.advanceTimersByTime(8_000);
      await flush();
    });
    expect(screen.getByText("语法待完善 · 已显示源码")).toBeTruthy();
    expect(mermaidMock.render).toHaveBeenCalledTimes(1);

    // 再经过 4s 宽限期满：即使 hung 仍未 settle，队列强制释放并完成第二张渲染。
    await act(async () => {
      vi.advanceTimersByTime(4_000);
      await flush();
    });
    expect(mermaidMock.render).toHaveBeenCalledTimes(2);
    expect(screen.getByText("队列已恢复")).toBeTruthy();

    // 迟到的原始 promise 最终 settle 时仍会清理残留临时节点。
    await act(async () => {
      hung.resolve({ svg: `<svg xmlns="http://www.w3.org/2000/svg"><text>迟到图</text></svg>` });
      await flush();
    });
    expect(document.getElementById(`d${hungId}`)).toBeNull();
  });

  it("Lightbox 在 StrictMode 下缩放与重置保持纯函数状态更新", () => {
    render(
      <StrictMode>
        <Lightbox src="https://example.com/ok.png" onClose={() => undefined} />
      </StrictMode>,
    );
    const dlg = screen.getByRole("dialog", { name: "图片预览" });
    const img = dlg.querySelector("img")!;
    fireEvent.keyDown(dlg, { key: "+" });
    expect(img.getAttribute("data-zoom")).toBe("1.5");
    fireEvent.keyDown(dlg, { key: "0" });
    expect(img.getAttribute("data-zoom")).toBe("1");
  });
});
