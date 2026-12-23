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
  let autoResolve = false;
  let pageWidth = 600;
  let pageHeight = 800;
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
    setAutoResolve: (v: boolean) => {
      autoResolve = v;
    },
    setPageSize: (w: number, h: number) => {
      pageWidth = w;
      pageHeight = h;
    },
  };
});

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: {},
  TextLayer: pdfMock.TextLayer,
  getDocument: () => ({
    promise: Promise.resolve({
      numPages: 2,
      getPage: pdfMock.getPage,
      getOutline: pdfMock.getOutline,
      destroy: pdfMock.docDestroy,
    }),
    destroy: pdfMock.destroy,
  }),
}));

const origDpr = window.devicePixelRatio;

beforeEach(() => {
  pdfMock.TextLayer.mockImplementation(createPdfTextLayerMock());
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  pdfMock.finish.clear();
  pdfMock.setAutoResolve(false);
  pdfMock.setPageSize(600, 800);
  Object.defineProperty(window, "devicePixelRatio", { value: origDpr, configurable: true });
});

describe("Android PDF 内嵌预览", () => {
  it("翻页后只在新页面完成渲染时显示画布，并释放解析任务", async () => {
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    const draw = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: draw }) as unknown as CanvasRenderingContext2D,
    );
    const download = vi.fn();
    const { getByTitle, getByLabelText, unmount } = render(
      <PdfPreview base64="AA==" onDownload={download} />,
    );

    await waitFor(() => expect(pdfMock.finish.has(1)).toBe(true));
    await act(async () => pdfMock.finish.get(1)?.());
    expect(getByLabelText("PDF 第 1 页").hasAttribute("hidden")).toBe(false);

    fireEvent.click(getByTitle("下一页"));
    expect(getByLabelText("PDF 第 2 页").hasAttribute("hidden")).toBe(true);
    await waitFor(() => expect(pdfMock.finish.has(2)).toBe(true));
    await act(async () => pdfMock.finish.get(2)?.());
    expect(getByLabelText("PDF 第 2 页").hasAttribute("hidden")).toBe(false);
    expect(draw).toHaveBeenCalledTimes(2);

    fireEvent.click(getByTitle("下载 PDF"));
    expect(download).toHaveBeenCalledOnce();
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

    const view = render(<PdfPreview base64="JVBERi0=" onDownload={() => {}} />);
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
    await waitFor(() => expect(view.getByText("1 / 1")).toBeTruthy());
    const spans = textLayerEl.querySelectorAll("span");
    expect(spans.length).toBe(2);
    expect(spans[0]?.className).toContain("textHitActive");
    expect(spans[1]?.className).toContain("textHitActive");

    view.rerender(<PdfPreview base64="JVBERi0x" onDownload={() => {}} />);
    await waitFor(() => expect(view.queryByLabelText("在 PDF 中查找")).toBeNull());
  });

  it("Android 返回键按搜索栏优先于目录抽屉的顺序逐级关闭，不穿透退出预览", async () => {
    pdfMock.setAutoResolve(true);
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(360);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
      () => ({ drawImage: vi.fn() }) as unknown as CanvasRenderingContext2D,
    );

    const view = render(<PdfPreview base64="JVBERi0=" onDownload={() => {}} />);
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
});
