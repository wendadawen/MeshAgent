// Batch 4 工作区 WebTab / WebStage / Workspace 缺陷回归测试。

import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { WebOverlayDialogs } from "../src/views/workspace/WebOverlayDialogs";
import { clampStageZoom, mapStagePoint, normalizeWebUrl } from "../src/views/workspace/webViewport";

describe("Batch 4: WebTab / WebStage / WebOverlayDialogs", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("BUG-264: normalizeWebUrl 严格校验 URL 结构，拒绝畸形 http: / https:// / http:javascript:", () => {
    expect(normalizeWebUrl("http:")).toBeNull();
    expect(normalizeWebUrl("https://")).toBeNull();
    expect(normalizeWebUrl("http:javascript:alert(1)")).toBeNull();
    expect(normalizeWebUrl("javascript:alert(1)")).toBeNull();
    expect(normalizeWebUrl("localhost:5173")).toBe("http://localhost:5173/");
    expect(normalizeWebUrl("example.com/a")).toBe("https://example.com/a");
  });

  it("BUG-614: clampStageZoom 与 mapStagePoint 拦截 NaN 与非正缩放比", () => {
    expect(clampStageZoom({ width: 400, height: 300 }, Number.NaN, 10, 10)).toEqual({
      scale: 1,
      tx: 0,
      ty: 0,
    });
    expect(
      clampStageZoom({ width: 400, height: 300 }, 2, Number.NaN, Number.POSITIVE_INFINITY),
    ).toEqual({
      scale: 2,
      tx: 0,
      ty: 0,
    });

    const el = document.createElement("div");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      right: 400,
      bottom: 300,
      width: 400,
      height: 300,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    expect(mapStagePoint(el, 200, 150, { width: 0, height: 0 })).toBeNull();
    const pt = mapStagePoint(el, 200, 150, { width: 800, height: 600 }, { scale: 0, tx: 0, ty: 0 });
    expect(pt).toEqual({ x: 400, y: 300 });
  });

  it("BUG-156/623: WebOverlayDialogs 具备 dialog/aria-modal 且多文件仅逗号空格时禁用提交", () => {
    const view = render(
      <WebOverlayDialogs
        dialog={{
          tabId: "t1",
          dialogType: "confirm",
          message: "确认继续？",
          defaultPrompt: "",
        }}
        selectMenu={null}
        fileChooser={null}
        onRespondDialog={vi.fn()}
        onSubmitSelect={vi.fn()}
        onCloseSelect={vi.fn()}
        onSubmitFiles={vi.fn()}
        onCancelFiles={vi.fn()}
      />,
    );
    const dlg = view.getByRole("dialog");
    expect(dlg.getAttribute("aria-modal")).toBe("true");
    view.unmount();

    const fileView = render(
      <WebOverlayDialogs
        dialog={null}
        selectMenu={null}
        fileChooser={{ tabId: "t1", backendNodeId: 1, mode: "multiple", accept: [] }}
        onRespondDialog={vi.fn()}
        onSubmitSelect={vi.fn()}
        onCloseSelect={vi.fn()}
        onSubmitFiles={vi.fn()}
        onCancelFiles={vi.fn()}
      />,
    );
    expect(fileView.getByRole("dialog").getAttribute("aria-modal")).toBe("true");
    const input = fileView.getByLabelText("上传文件路径");
    fireEvent.change(input, { target: { value: " , , " } });
    const submitBtn = fileView.getByRole("button", { name: "提交文件" }) as HTMLButtonElement;
    expect(submitBtn.disabled).toBe(true);
  });
});
