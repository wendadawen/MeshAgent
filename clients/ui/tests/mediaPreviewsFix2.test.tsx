// 第二轮修复回归测试（Cluster 3）：CanvasPreview/Charts/types/runtime.js、ImageZoomView 与 PdfPreview/usePdfNavigation。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CanvasChart } from "../src/views/workspace/canvas/CanvasCharts";
import CanvasPreview from "../src/views/workspace/canvas/CanvasPreview";
import { parseCanvasReply } from "../src/views/workspace/canvas/types";
import runtimeSource from "../src/views/workspace/canvas/runtime.js?raw";
import { ImageZoomView, clampImagePan } from "../src/views/workspace/ImageZoomView";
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

class FakeWorker {
  static instances: FakeWorker[] = [];
  onmessage: ((ev: MessageEvent<unknown>) => void) | null = null;
  onerror: ((ev: ErrorEvent) => void) | null = null;
  onmessageerror: (() => void) | null = null;
  terminated = false;
  postMessage = vi.fn();
  terminate = vi.fn(() => {
    this.terminated = true;
  });
  constructor() {
    FakeWorker.instances.push(this);
  }
}

describe("fix2 Cluster 3: CanvasPreview / types / Charts", () => {
  const origWorker = globalThis.Worker;

  beforeEach(() => {
    FakeWorker.instances = [];
    globalThis.Worker = FakeWorker as unknown as typeof Worker;
  });

  afterEach(() => {
    globalThis.Worker = origWorker;
    cleanup();
    vi.restoreAllMocks();
  });

  it("V50-595: parseCanvasReply 拒绝 null/数字/数组/缺 tree 的空对象", () => {
    expect(() => parseCanvasReply("null")).toThrow();
    expect(() => parseCanvasReply("123")).toThrow();
    expect(() => parseCanvasReply("[]")).toThrow();
    expect(() => parseCanvasReply("{}")).toThrow();
    expect(parseCanvasReply('{"tree":null,"view":[],"state":"{}"}')).toEqual({
      tree: null,
      view: [],
      state: "{}",
    });
  });

  it("V50-586/587 & S2-111 #4/#5: Worker 返回 null/空错误串/对象错误均优雅降级并终止 Worker", async () => {
    const loadData = vi.fn(async () => "{}");
    const { getByRole, unmount } = render(
      <CanvasPreview
        source=""
        identity="id-1"
        loadData={loadData}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    await waitFor(() => expect(FakeWorker.instances.length).toBe(1));
    const w1 = FakeWorker.instances[0]!;
    await act(async () => {
      w1.onmessage?.({ data: null } as MessageEvent<unknown>);
    });
    expect(w1.terminated).toBe(true);
    expect(getByRole("alert").textContent).toContain("画布返回了无效消息");
    unmount();

    const v2 = render(
      <CanvasPreview
        source=""
        identity="id-2"
        loadData={loadData}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    await waitFor(() => expect(FakeWorker.instances.length).toBe(2));
    const w2 = FakeWorker.instances[1]!;
    await act(async () => {
      w2.onmessage?.({ data: { type: "error", message: "" } } as MessageEvent<unknown>);
    });
    expect(w2.terminated).toBe(true);
    expect(v2.getByRole("alert").textContent).toContain("画布预览失败");
    v2.unmount();

    const v3 = render(
      <CanvasPreview
        source=""
        identity="id-3"
        loadData={loadData}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    await waitFor(() => expect(FakeWorker.instances.length).toBe(3));
    const w3 = FakeWorker.instances[2]!;
    await act(async () => {
      w3.onmessage?.({
        data: { type: "error", message: { code: "BAD", detail: "boom" } },
      } as MessageEvent<unknown>);
    });
    expect(v3.getByRole("alert").textContent).toContain("画布预览失败");
  });

  it("V50-596 & S2-111 #13: 归一化堆叠柱状图求和溢出 Infinity 时提示超出范围", () => {
    const { getByText } = render(
      <CanvasChart
        type="BarChart"
        props={{
          normalized: true,
          categories: ["Q1"],
          series: [
            { name: "A", data: [1e308] },
            { name: "B", data: [1e308] },
          ],
        }}
      />,
    );
    expect(getByText("图表数值超出范围")).toBeTruthy();
  });

  it("V50-603: CanvasPreview 在缺少 root.scrollTo 的环境下不抛错", async () => {
    const loadData = vi.fn(async () => "{}");
    const { container } = render(
      <CanvasPreview
        source=""
        identity="id-4"
        loadData={loadData}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    const root = container.firstChild as HTMLDivElement;
    Object.defineProperty(root, "scrollTo", { value: undefined, configurable: true });
    await waitFor(() => expect(FakeWorker.instances.length).toBe(1));
    await act(async () => {
      FakeWorker.instances[0]!.onmessage?.({
        data: {
          type: "render",
          payload: JSON.stringify({
            tree: null,
            view: [{ type: "scroll", top: 120 }],
            state: "{}",
          }),
        },
      } as MessageEvent<unknown>);
    });
    expect(root.getAttribute("aria-busy")).toBe("false");
  });
});

describe("fix2 Cluster 3: ImageZoomView -0、键盘缩放、连发滚轮与错误态防护", () => {
  afterEach(() => {
    cleanup();
  });

  it("V50-395: clampImagePan 不产生 -0，支持 + / - / 0 键盘缩放", () => {
    const p = clampImagePan(
      { x: 0, y: 0 },
      1,
      { width: 400, height: 300 },
      { width: 200, height: 100 },
    );
    expect(Object.is(p.x, -0)).toBe(false);
    expect(Object.is(p.y, -0)).toBe(false);

    const view = render(<ImageZoomView src="data:image/png;base64,AA==" alt="demo" meta="png" />);
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    fireEvent.keyDown(stage, { key: "+" });
    expect(stage.getAttribute("data-zoom-percent")).toBe("125");
    fireEvent.keyDown(stage, { key: "-" });
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
    fireEvent.keyDown(stage, { key: "+" });
    fireEvent.keyDown(stage, { key: "0" });
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
  });

  it("S2-111 #12: 连续 Ctrl+wheel 累乘不丢步，错误态禁用双击与捏合缩放", () => {
    const view = render(<ImageZoomView src="data:image/png;base64,AA==" alt="demo" meta="png" />);
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    act(() => {
      for (let i = 0; i < 4; i += 1) {
        fireEvent.wheel(stage, { deltaY: -100, ctrlKey: true });
      }
    });
    expect(Number(stage.getAttribute("data-zoom-percent"))).toBeGreaterThanOrEqual(150);

    fireEvent.click(view.getByRole("button", { name: "适应" }));
    fireEvent.pointerDown(stage, { pointerId: 1, button: 0, clientX: 0, clientY: 0 });
    fireEvent.pointerDown(stage, { pointerId: 2, button: 0, clientX: 10, clientY: 0 });
    const img = view.container.querySelector("img") as HTMLImageElement;
    fireEvent.error(img);
    fireEvent.pointerMove(stage, { pointerId: 2, clientX: 100, clientY: 0 });
    fireEvent.doubleClick(stage);
    expect(stage.getAttribute("data-zoom-mode")).toBe("fit");
    expect(stage.getAttribute("data-zoom-percent")).toBe("100");
  });
});

describe("fix2 Cluster 3: PdfPreview 重试/加密解锁/错误格式化/负页数与 reduced-motion", () => {
  beforeEach(() => {
    pdfMocks.getDocument.mockReset();
    pdfMocks.TextLayer.mockReset();
    pdfMocks.TextLayer.mockImplementation(createPdfTextLayerMock());
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("V50-588/597/598: 非 Error 对象不显示 [object Object]，失败态支持重试，加密支持解锁，负页数显示 0 / 0", async () => {
    const { default: PdfPreview } = await import("../src/views/workspace/PdfPreview");
    const mockDoc = {
      numPages: -1,
      getOutline: vi.fn(async () => null),
    };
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
        promise: Promise.resolve(mockDoc),
        destroy: () => Promise.resolve(),
      }));

    const view = render(<PdfPreview base64="JVBERi0=" />);
    const alert = await view.findByRole("alert");
    expect(alert.textContent).not.toContain("[object Object]");
    expect(alert.textContent).toContain("损坏的 PDF");

    fireEvent.click(view.getByRole("button", { name: "重试" }));
    const pwInput = await view.findByLabelText("PDF 解锁密码");
    fireEvent.change(pwInput, { target: { value: "secret123" } });
    fireEvent.click(view.getByRole("button", { name: "解锁" }));

    expect(await view.findByText("PDF 文件暂无页面")).toBeTruthy();
    expect(view.getByText("0 / 0")).toBeTruthy();
  });

  it("S2-111 #8/#14: runtime.js 对循环引用与 undefined 键不崩溃且不输出误删存档的 {}", async () => {
    const vm = await import("node:vm");
    const sandbox: Record<string, unknown> = {
      module: { exports: {} },
    };
    sandbox.globalThis = sandbox;
    vm.runInNewContext(runtimeSource, sandbox);
    const sdk = (sandbox.require as (name: string) => Record<string, unknown>)(
      "meshagent/canvas",
    ) as {
      useCanvasState: (k: string, d: unknown) => [unknown, (v: unknown) => void];
      createElement: (t: unknown, p: unknown) => unknown;
    };
    let setVal: (v: unknown) => void = () => undefined;
    (sandbox.module as { exports: { default: () => unknown } }).exports.default = () => {
      const [, set] = sdk.useCanvasState("flag", "init");
      setVal = set;
      return sdk.createElement("Text", null);
    };
    const start = sandbox.meshCanvasStart as (t: string, d: string, p: string) => string;
    const ev = sandbox.meshCanvasTheme as (t: string) => string;
    start("light", "{}", "{}");

    // 1. 设为 undefined 时不能输出 "{}"（避免宿主 removeItem）
    setVal(undefined);
    const undefRes = JSON.parse(ev("dark")) as { state: string };
    expect(undefRes.state).toBe("");

    // 2. 存入循环引用时不得抛 TypeError
    const circ: Record<string, unknown> = {};
    circ.self = circ;
    setVal(circ);
    const circRes = JSON.parse(ev("light")) as { state: string };
    expect(circRes.state).toBe("");
  });
});
