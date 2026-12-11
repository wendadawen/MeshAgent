// PDF 翻页切换时必须等待对应页面绘制完成，避免显示上一页画面。
import { act, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import PdfPreview from "../src/views/workspace/PdfPreview";

const pdfMock = vi.hoisted(() => {
  const finish = new Map<number, () => void>();
  const cancel = vi.fn();
  const getPage = vi.fn(async (page: number) => ({
    getViewport: ({ scale }: { scale: number }) => ({ width: 600 * scale, height: 800 * scale }),
    render: () => ({
      promise: new Promise<void>((resolve) => finish.set(page, resolve)),
      cancel,
    }),
    cleanup: vi.fn(),
  }));
  const destroy = vi.fn(async () => {});
  return { finish, cancel, getPage, destroy };
});

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", () => ({
  GlobalWorkerOptions: {},
  getDocument: () => ({
    promise: Promise.resolve({ numPages: 2, getPage: pdfMock.getPage }),
    destroy: pdfMock.destroy,
  }),
}));

afterEach(() => {
  vi.restoreAllMocks();
  pdfMock.finish.clear();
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
    unmount();
    expect(pdfMock.destroy).toHaveBeenCalledOnce();
  });
});
