// Batch 2 工作区 Canvas / PDF / ImageZoom 缺陷回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CanvasChart } from "../src/views/workspace/canvas/CanvasCharts";
import { CanvasContent } from "../src/views/workspace/canvas/CanvasNodes";
import { CanvasDetails, CanvasTextField } from "../src/views/workspace/canvas/canvasFields";
import CanvasPreview from "../src/views/workspace/canvas/CanvasPreview";
import { applyCanvasStyle } from "../src/views/workspace/canvas/canvasStyle";
import type { CanvasReply, CanvasRequest } from "../src/views/workspace/canvas/types";
import { clampImagePan, clampImageZoom, ImageZoomView } from "../src/views/workspace/ImageZoomView";
import { flattenOutline, type OutlineNode } from "../src/views/workspace/usePdfNavigation";

describe("Batch 2: Canvas / ImageZoom / PDF", () => {
  afterEach(() => {
    cleanup();
    localStorage.clear();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("BUG-033/801: CanvasDetails 非受控触发 onOpenChange，受控无回调拒绝篡改 open", () => {
    const onOpenChange = vi.fn();
    const { container } = render(
      <CanvasDetails
        props={{}}
        className=""
        defaultOpen={false}
        onOpenChange={onOpenChange}
        summary="标题"
      >
        <div>内容</div>
      </CanvasDetails>,
    );
    const details = container.querySelector("details")!;
    details.open = true;
    fireEvent(details, new Event("toggle"));
    expect(onOpenChange).toHaveBeenCalledWith(true);

    const controlled = render(
      <CanvasDetails
        props={{}}
        className=""
        controlledOpen={false}
        defaultOpen={false}
        summary="受控"
      >
        <div>内容</div>
      </CanvasDetails>,
    );
    const ctrlDetails = controlled.container.querySelector("details")!;
    ctrlDetails.open = true;
    fireEvent(ctrlDetails, new Event("toggle"));
    expect(ctrlDetails.open).toBe(false);
  });

  it("BUG-408/799/800: CanvasTextField 无 onChange 失焦回弹；在途草稿不被无关重绘覆盖", () => {
    const noHandler = render(
      <CanvasTextField
        props={{ value: "locked" }}
        multiline={false}
        hasOnChange={false}
        onChange={vi.fn()}
      />,
    );
    const inp1 = noHandler.container.querySelector("input")!;
    fireEvent.focus(inp1);
    fireEvent.change(inp1, { target: { value: "tampered" } });
    fireEvent.blur(inp1);
    expect(inp1.value).toBe("locked");
    noHandler.unmount();

    const withHandler = render(
      <CanvasTextField
        props={{ value: "v1" }}
        multiline={false}
        hasOnChange={true}
        onChange={vi.fn()}
      />,
    );
    const inp2 = withHandler.container.querySelector("input")!;
    fireEvent.focus(inp2);
    fireEvent.change(inp2, { target: { value: "draft" } });
    fireEvent.blur(inp2);
    // 无关 props 引用变更但 value 未变：保留草稿等待 Worker 确认
    withHandler.rerender(
      <CanvasTextField
        props={{ value: "v1" }}
        multiline={false}
        hasOnChange={true}
        onChange={vi.fn()}
      />,
    );
    expect(inp2.value).toBe("draft");
    // Worker 返回规范化新值：立即同步
    withHandler.rerender(
      <CanvasTextField
        props={{ value: "v2" }}
        multiline={false}
        hasOnChange={true}
        onChange={vi.fn()}
      />,
    );
    expect(inp2.value).toBe("v2");
  });

  it("BUG-407/795/796: CanvasContent 区分单节点 key 与数组命名空间，svgAttrValue 拦截 Infinity", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const renderer = { onEvent: vi.fn(), onOpenLink: vi.fn() };
    const { container } = render(
      <CanvasContent
        value={[
          { marker: "mesh-canvas-node", type: "Text", props: { key: "1", children: "A" } },
          { marker: "mesh-canvas-node", type: "Text", props: { children: "B" } },
          {
            marker: "mesh-canvas-node",
            type: "svg",
            props: { width: "Infinity", height: "1e999", viewBox: "0 0 10 10" },
          },
        ]}
        renderer={renderer}
      />,
    );
    const svg = container.querySelector("svg")!;
    expect(svg.getAttribute("width")).toBeNull();
    expect(svg.getAttribute("height")).toBeNull();
    const dupKeyWarnings = errSpy.mock.calls.filter((args) =>
      String(args[0]).includes("two children with the same key"),
    );
    expect(dupKeyWarnings).toHaveLength(0);
  });

  it("BUG-794: applyCanvasStyle 忽略 NaN columns", () => {
    const div = document.createElement("div");
    applyCanvasStyle(div, { columns: Number.NaN });
    expect(div.style.getPropertyValue("grid-template-columns")).toBe("");
  });

  it("BUG-409/804/871: CanvasChart 拦截全 NaN 堆叠图与无效 referenceLines 并安全截断 Emoji", () => {
    const stackedEmpty = render(
      <CanvasChart
        type="BarChart"
        props={{
          stacked: true,
          categories: ["😀".repeat(12)],
          series: [{ name: "S1", data: [Number.NaN] }],
          referenceLines: [{ value: Number.NaN, label: "bad" }],
        }}
      />,
    );
    expect(stackedEmpty.getByText("图表缺少有效数据")).toBeTruthy();
    stackedEmpty.unmount();

    const validChart = render(
      <CanvasChart
        type="BarChart"
        props={{
          beginAtZero: false,
          categories: ["A".repeat(15) + "😀"],
          series: [{ name: "S1", data: [100] }],
          referenceLines: [{ value: Number.NaN, label: "ghost" }],
        }}
      />,
    );
    const textEls = [...validChart.container.querySelectorAll("text")].map((el) => el.textContent);
    const loneSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;
    expect(textEls.every((t) => !loneSurrogate.test(t ?? ""))).toBe(true);
    expect(textEls.some((t) => t?.includes("ghost"))).toBe(false);
  });

  it("BUG-802: CanvasPreview 收到空串溢出哨兵 '' 时不抹除既有 localStorage", async () => {
    const key = 'mesh.canvas.state:["h","s","big.canvas.tsx"]';
    localStorage.setItem(key, '{"saved":true}');
    class OverflowWorker {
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
                    state: "",
                  }),
                },
              }),
            ),
          );
        }
      });
    }
    vi.stubGlobal("Worker", OverflowWorker);
    render(
      <CanvasPreview
        source=""
        identity='["h","s","big.canvas.tsx"]'
        loadData={async () => "{}"}
        refreshTick={0}
        onOpenLink={vi.fn()}
        onSource={vi.fn()}
      />,
    );
    await waitFor(() => expect(localStorage.getItem(key)).toBe('{"saved":true}'));
  });

  it("BUG-805/806/807/809/810: ImageZoomView 钳制非有限值、忽略横向滚轮、处理图片失败与适应按下态", () => {
    expect(clampImageZoom(Number.POSITIVE_INFINITY)).toBe(5);
    expect(clampImageZoom(Number.NEGATIVE_INFINITY)).toBe(0.25);
    expect(clampImageZoom(Number.NaN)).toBe(1);
    expect(
      clampImagePan(
        { x: Number.NaN, y: Number.POSITIVE_INFINITY },
        2,
        { width: 100, height: 100 },
        { width: 200, height: 200 },
      ),
    ).toEqual({ x: 0, y: 150 });

    const { container, getByRole } = render(
      <ImageZoomView src="data:image/png;base64,abc" alt="test" meta="PNG" />,
    );
    const vp = container.querySelector("[data-zoom-mode]")!;
    // 横向滚轮（deltaY === 0）不得缩小图片
    fireEvent.wheel(vp, { ctrlKey: true, deltaX: 40, deltaY: 0 });
    expect(vp.getAttribute("data-zoom-percent")).toBe("100");
    // 放大至 125% 后「适应」按钮不再显示按下态
    fireEvent.click(getByRole("button", { name: "放大图片" }));
    expect(getByRole("button", { name: "适应" }).getAttribute("aria-pressed")).toBe("false");
    // 图片加载失败后显示错误提示并禁用缩放
    fireEvent.error(container.querySelector("img")!);
    expect(getByRole("alert").textContent).toContain("图片加载失败");
    expect((getByRole("button", { name: "放大图片" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("BUG-814: flattenOutline 安全拦截循环引用与 null 节点", () => {
    const cyclic: OutlineNode = { title: "root", dest: null, items: [] };
    cyclic.items!.push(null as unknown as OutlineNode, cyclic, { title: "child", dest: null });
    const flat = flattenOutline([cyclic]);
    expect(flat.map((n) => n.title)).toEqual(["root", "child"]);
  });
});
