// PDF 翻页渲染保护、高 DPR 文本层缩放对齐、跨 span 短语高亮与切文件复位搜索测试。
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { dispatchBack } from "../src/state/back";
import PdfPreview from "../src/views/workspace/PdfPreview";
import { createPdfTextLayerMock } from "./fixtures/stubs";

const pdfMock = vi.hoisted(() => {
  const finish = new Map<number, () => void>();
  const cancel = vi.fn();
  const TextLayer = vi.fn();
  const getDocumentCalls: Array<Record<string, unknown>> = [];
  let autoResolve = false;
  let pageWidth = 600;
  let pageHeight = 800;
  let rejectFirstPassword = false;
  const pageItems: Record<number, { str: string }[]> = {
    1: [{ str: "cross" }, { str: "span" }],
    2: [{ str: "other" }],
  };
  const getPage = vi.fn(async (page: number) => ({
    getViewport: ({ scale }: { scale: number }) => ({
      width: pageWidth * scale,
      height: pageHeight * scale,
      scale,
    }),
    render: () => ({
      promise: autoResolve
        ? Promise.resolve()
        : new Promise<void>((resolve) => finish.set(page, resolve)),
      cancel,
    }),
    getTextContent: async () => ({ items: pageItems[page] ?? [] }),
    cleanup: vi.fn(),
  }));
  const destroy = vi.fn(async () => {});
  const docDestroy = vi.fn(async () => {});
  const getOutline = vi.fn(async () => [{ title: "第一章", dest: [0] }]);
  return {
    finish,
    cancel,
    getPage,
    getOutline,
    destroy,
    docDestroy,
    TextLayer,
    getDocumentCalls,
    setAutoResolve: (v: boolean) => {
      autoResolve = v;
    },
    setPageSize: (w: number, h: number) => {
      pageWidth = w;
      pageHeight = h;
    },
    setRejectFirstPassword: (v: boolean) => {
      rejectFirstPassword = v;
    },
    setPageItems: (items: Record<number, { str: string }[]>) => {
      Object.assign(pageItems, items);
    },
    shouldRejectPassword: () => {
      if (rejectFirstPassword) {
        rejectFirstPassword = false;
        return true;
      }
      return false;
    },
  };
});

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: {},
  TextLayer: pdfMock.TextLayer,
  getDocument: (source: Record<string, unknown>) => {
    pdfMock.getDocumentCalls.push(source);
    if (pdfMock.shouldRejectPassword()) {
      return {
        promise: Promise.reject({ name: "PasswordException", code: 1 }),
        destroy: pdfMock.destroy,
      };
    }
    return {
      promise: Promise.resolve({
        numPages: 2,
        getPage: pdfMock.getPage,
        getOutline: pdfMock.getOutline,
        destroy: pdfMock.docDestroy,
      }),
      destroy: pdfMock.destroy,
    };
  },
}));

const origDpr = window.devicePixelRatio;

beforeEach(() => {
  pdfMock.TextLayer.mockImplementation(createPdfTextLayerMock());
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  pdfMock.finish.clear();
  pdfMock.getDocumentCalls.length = 0;
  pdfMock.setAutoResolve(false);
  pdfMock.setPageSize(600, 800);
  pdfMock.setRejectFirstPassword(false);
  pdfMock.setPageItems({ 1: [{ str: "cross" }, { str: "span" }], 2: [{ str: "other" }] });
  Object.defineProperty(window, "devicePixelRatio", { value: origDpr, configurable: true });
});

describe("Android PDF 内嵌预览", () => {
  it("翻页后只在新页面完成渲染时显示画布，并释放解析任务", async () => {
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    const draw = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: draw }) as unknown as CanvasRenderingContext2D,
    );
    const { getByTitle, getByLabelText, unmount } = render(<PdfPreview base64="AA==" />);

    await waitFor(() => expect(pdfMock.finish.has(1)).toBe(true));
    await act(async () => pdfMock.finish.get(1)?.());
    expect(getByLabelText("PDF 第 1 页").hasAttribute("hidden")).toBe(false);

    fireEvent.click(getByTitle("下一页"));
    expect(getByLabelText("PDF 第 2 页").hasAttribute("hidden")).toBe(true);
    await waitFor(() => expect(pdfMock.finish.has(2)).toBe(true));
    await act(async () => pdfMock.finish.get(2)?.());
    expect(getByLabelText("PDF 第 2 页").hasAttribute("hidden")).toBe(false);
    expect(draw).toHaveBeenCalledTimes(2);

    const canvasEl = getByLabelText("PDF 第 2 页") as HTMLCanvasElement;
    expect(canvasEl.width).toBeGreaterThan(0);
    unmount();
    expect(pdfMock.destroy).toHaveBeenCalledOnce();
    expect(pdfMock.docDestroy).toHaveBeenCalledOnce();
    expect(canvasEl.width).toBe(0);
    expect(canvasEl.height).toBe(0);
  });

  it("高 DPR 钳制时文本层按 CSS 宽度缩放、跨 span 短语高亮且切文件重置搜索", async () => {
    pdfMock.setAutoResolve(true);
    pdfMock.setPageSize(2000, 2000);
    Object.defineProperty(window, "devicePixelRatio", { value: 3, configurable: true });
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1600);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: vi.fn() }) as unknown as CanvasRenderingContext2D,
    );

    const view = render(<PdfPreview base64="JVBERi0=" />);
    await view.findByText("1 / 2");
    const textLayerEl = view.getByLabelText("PDF 可选文本层");
    await waitFor(() => {
      expect(Number(textLayerEl.style.getPropertyValue("--total-scale-factor"))).toBeCloseTo(
        0.8,
        4,
      );
    });

    fireEvent.click(view.getByTitle("搜索 PDF"));
    fireEvent.change(await view.findByLabelText("在 PDF 中查找"), {
      target: { value: "cross span" },
    });
    await waitFor(() => {
      expect(view.getByText("1 / 1")).toBeTruthy();
      const spans = textLayerEl.querySelectorAll("span");
      expect(spans.length).toBe(2);
      expect(spans[0]?.className).toContain("textHitActive");
      expect(spans[1]?.className).toContain("textHitActive");
    });

    view.rerender(<PdfPreview base64="JVBERi0x" />);
    await waitFor(() => expect(view.queryByLabelText("在 PDF 中查找")).toBeNull());
  });

  it("Android 返回键按搜索栏优先于目录抽屉的顺序逐级关闭，不穿透退出预览", async () => {
    pdfMock.setAutoResolve(true);
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: vi.fn() }) as unknown as CanvasRenderingContext2D,
    );

    const view = render(<PdfPreview base64="JVBERi0=" />);
    const outlineBtn = await view.findByTitle("文档目录");
    fireEvent.click(outlineBtn);
    expect(view.getByLabelText("PDF 目录大纲")).toBeTruthy();

    fireEvent.click(view.getByTitle("搜索 PDF"));
    expect(await view.findByLabelText("在 PDF 中查找")).toBeTruthy();

    // 第一次返回关闭搜索栏，保留目录抽屉。
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(view.queryByLabelText("在 PDF 中查找")).toBeNull();
    expect(view.getByLabelText("PDF 目录大纲")).toBeTruthy();

    // 第二次返回关闭目录抽屉。
    act(() => {
      expect(dispatchBack()).toBe(true);
    });
    expect(view.queryByLabelText("PDF 目录大纲")).toBeNull();
    expect(dispatchBack()).toBe(false);
  });

  it("换文件时立即重置密码不泄漏旧密码，且多空白文本层与跨页搜索高亮一致", async () => {
    pdfMock.setAutoResolve(true);
    pdfMock.setRejectFirstPassword(true);
    pdfMock.setPageItems({ 1: [{ str: "foo   bar" }], 2: [{ str: "other" }] });
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: vi.fn() }) as unknown as CanvasRenderingContext2D,
    );

    const view = render(<PdfPreview base64="JVBERi0=" />);
    fireEvent.change(await view.findByLabelText("PDF 解锁密码"), {
      target: { value: "secret123" },
    });
    fireEvent.click(view.getByRole("button", { name: "解锁" }));
    await view.findByText("1 / 2");

    // 验证多空白文本层命中 "foo bar" 高亮
    fireEvent.click(view.getByTitle("搜索 PDF"));
    fireEvent.change(await view.findByLabelText("在 PDF 中查找"), {
      target: { value: "foo bar" },
    });
    await waitFor(() => {
      expect(view.getByText("1 / 1")).toBeTruthy();
      const spans = view.getByLabelText("PDF 可选文本层").querySelectorAll("span");
      expect(spans[0]?.className).toContain("textHitActive");
    });

    // 切换 base64 后新文档的首个 getDocument 调用绝不能携带旧密码。
    const callsBefore = pdfMock.getDocumentCalls.length;
    view.rerender(<PdfPreview base64="JVBERi0x" />);
    await waitFor(() => expect(pdfMock.getDocumentCalls.length).toBeGreaterThan(callsBefore));
    expect(pdfMock.getDocumentCalls[callsBefore]?.password).toBeUndefined();
  });
});
