// 工作区预览、下拉选择返回键与图片实际尺寸平移回归单测（覆盖缺陷 6/7/8）。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Select } from "../src/components/Select";
import { dispatchBack, registerBackHandler } from "../src/state/back";
import { addReviewAnnotation, clearReviewAnnotationsForHub } from "../src/state/reviewAnnotations";
import { useMesh } from "../src/state/store";
import type { FileContent } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { ImageZoomView, clampImagePan } from "../src/views/workspace/ImageZoomView";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

const mkFile = (path: string, content: string): FileContent => ({
  path,
  content,
  size: content.length,
  truncated: false,
  binary: false,
  mime_type: null,
  data_base64: null,
});

describe("Select 返回键、FilePreviewPane 审阅连贯性与 ImageZoomView 100% 边缘平移", () => {
  beforeEach(() => {
    clearReviewAnnotationsForHub("hub-fix");
    resetMeshState({
      hubId: "hub-fix",
      connection: testConnectedState("hub-fix", "HubFix"),
      composerInsert: null,
    });
  });

  afterEach(() => {
    clearReviewAnnotationsForHub("hub-fix");
    cleanup();
    vi.restoreAllMocks();
  });

  it("Select 打开弹层/底部抽屉时，Android 返回键优先关闭 Select 且不穿透底层页面", () => {
    const parentBack = vi.fn(() => true);
    const unreg = registerBackHandler(parentBack);
    try {
      render(
        <Select
          title="更新源"
          value="auto"
          groups={[
            {
              options: [
                { value: "auto", label: "自动" },
                { value: "direct", label: "直连 GitHub" },
              ],
            },
          ]}
        />,
      );
      fireEvent.click(screen.getByRole("combobox", { name: "更新源" }));
      expect(screen.getByRole("listbox", { name: "更新源" })).toBeTruthy();
      expect(document.querySelector("[data-ss-pop]")).not.toBeNull();

      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(screen.queryByRole("listbox")).toBeNull();
      expect(parentBack).not.toHaveBeenCalled();

      // 关闭后再按一次返回才交给底层页面。
      act(() => {
        expect(dispatchBack()).toBe(true);
      });
      expect(parentBack).toHaveBeenCalledTimes(1);
    } finally {
      unreg();
    }
  });

  it("同行号 jumpTick 跳转后首次点击 Diff 或预览不会弹回源码", async () => {
    vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "--- a/readme.md\n+++ b/readme.md\n@@ -1 +1 @@\n-old\n+new\n",
      truncated: false,
      source: "unstaged",
      has_unstaged: true,
      has_staged: false,
    });
    const mdFile = mkFile("readme.md", "# Title\nline 2\nline 3\n");
    const view = render(
      <FilePreviewPane
        sessionId="s1"
        file={mdFile}
        gitStatus="M"
        jumpTick={1}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    // 初始为 Markdown 预览态。
    expect(view.getByRole("heading", { name: "Title" })).toBeTruthy();

    // 同文件带行号 jumpTick 跳到第 2 行源码。
    view.rerender(
      <FilePreviewPane
        sessionId="s1"
        file={mdFile}
        gitStatus="M"
        highlightLine={2}
        jumpTick={2}
        onBack={() => {}}
        onRefresh={() => {}}
      />,
    );
    expect(view.queryByRole("heading", { name: "Title" })).toBeNull();

    // 首次点击「Diff」应稳定留在 Diff 视图，不能弹回源码。
    fireEvent.click(view.getByRole("button", { name: "Diff" }));
    await waitFor(() => expect(view.container.textContent).toContain("+new"));

    // 首次点击「预览」也应稳定留在预览视图。
    fireEvent.click(view.getByRole("button", { name: "预览" }));
    expect(view.getByRole("heading", { name: "Title" })).toBeTruthy();
  });

  it("全屏审阅中点击直接引用或一键汇总回流批注时自动退出全屏，不遮挡输入框", () => {
    const file = mkFile("src/demo.ts", "const a = 1;\nconst b = 2;\n");
    const { container } = render(
      <aside data-workspace-panel="true">
        <FilePreviewPane sessionId="s1" file={file} onBack={() => {}} onRefresh={() => {}} />
      </aside>,
    );
    const panel = container.querySelector('[data-workspace-panel="true"]') as HTMLElement;

    // 1. 全屏下选行 -> 点击「直接引用」自动退出全屏并写入 composerInsert。
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "全屏阅读" }));
    expect(panel.getAttribute("data-fullscreen-child")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "选择第 1 行" }));
    fireEvent.click(screen.getByRole("button", { name: "直接引用" }));
    expect(panel.hasAttribute("data-fullscreen-child")).toBe(false);
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
    expect(useMesh.getState().composerInsert?.text).toContain("@src/demo.ts:L1");

    // 2. 暂存批注后再次进入全屏 -> 点击「一键汇总回流输入框」自动退出全屏。
    addReviewAnnotation({
      sessionId: "s1",
      hubId: "hub-fix",
      path: "src/demo.ts",
      startLine: 2,
      endLine: 2,
      note: "检查边界",
    });
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "全屏阅读" }));
    expect(panel.getAttribute("data-fullscreen-child")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "一键汇总回流输入框" }));
    expect(panel.hasAttribute("data-fullscreen-child")).toBe(false);
    expect(document.querySelector('[data-fullscreen-overlay="true"]')).toBeNull();
    expect(useMesh.getState().composerInsert?.text).toContain("检查边界");
  });

  it("clampImagePan 与 ImageZoomView 在 100% 实际尺寸下允许拖到大图真实边缘", () => {
    // 4000x3000 图片在 600x400 视口内 100% 显示，横向最大余量 (4000-600)/2 = 1700，纵向 (3000-400)/2 = 1300。
    expect(
      clampImagePan(
        { x: 2500, y: -2000 },
        1,
        { width: 600, height: 400 },
        { width: 4000, height: 3000 },
      ),
    ).toEqual({ x: 1700, y: -1300 });

    // 小于视口尺寸的图片余量为 0，不会漂出视野。
    expect(
      clampImagePan(
        { x: 100, y: 100 },
        1,
        { width: 600, height: 400 },
        { width: 200, height: 150 },
      ),
    ).toEqual({ x: 0, y: 0 });

    const view = render(<ImageZoomView src="data:image/png;base64,AA==" alt="big" meta="png" />);
    const stage = view.container.querySelector("[data-zoom-mode]") as HTMLDivElement;
    const img = view.container.querySelector("img") as HTMLImageElement;
    vi.spyOn(stage, "clientWidth", "get").mockReturnValue(600);
    vi.spyOn(stage, "clientHeight", "get").mockReturnValue(400);
    Object.defineProperty(img, "naturalWidth", { value: 4000, configurable: true });
    Object.defineProperty(img, "naturalHeight", { value: 3000, configurable: true });

    fireEvent.click(screen.getByRole("button", { name: "原寸", pressed: false }));
    expect(stage.getAttribute("data-zoom-mode")).toBe("actual");

    fireEvent.pointerDown(stage, { pointerId: 1, button: 0, clientX: 0, clientY: 0 });
    fireEvent.pointerMove(stage, { pointerId: 1, button: 0, clientX: -1650, clientY: 1250 });
    fireEvent.pointerUp(stage, { pointerId: 1, button: 0, clientX: -1650, clientY: 1250 });
    expect(img.style.transform).toContain("translate3d(-1650px, 1250px, 0");
    expect(img.style.transform).toContain("scale(1)");
  });
});
