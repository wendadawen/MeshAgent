// 交互与 Diff 回归测试：图片选择器连点防重入、代码编辑默认展开精简 Diff 预览、Diff hunk 边界守卫与通知点入消绿点。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { parseUnifiedDiff } from "../src/components/diffParser";
import { ToolCard } from "../src/components/ToolCard";
import { useSingleImagePicker } from "../src/views/composer/composerImages";

function PickerHarness(props: { onPick: (files: File[]) => void }) {
  const ref = useRef<HTMLInputElement>(null);
  const { picking, openPicker, onInputChange } = useSingleImagePicker(ref, props.onPick);
  return (
    <div>
      <button type="button" disabled={picking} onClick={openPicker}>
        添加图片
      </button>
      <input ref={ref} type="file" accept="image/*" multiple hidden onChange={onInputChange} />
    </div>
  );
}

describe("ux fixes batch", () => {
  afterEach(() => {
    vi.useRealTimers();
    cleanup();
  });

  it("连续点击添加图片只触发一次文件选择器，选完、取消与切回窗口均可靠解锁", () => {
    vi.useFakeTimers();
    const onPick = vi.fn();
    const view = render(<PickerHarness onPick={onPick} />);
    const btn = screen.getByRole("button", { name: "添加图片" });
    const input = view.container.querySelector<HTMLInputElement>('input[type="file"]');
    if (!input) throw new Error("缺少文件输入");
    const clickSpy = vi.spyOn(input, "click").mockImplementation(() => {});

    // 1. 同一帧连点两次只触发一次原生选择器。
    fireEvent.click(btn);
    fireEvent.click(btn);
    expect(clickSpy).toHaveBeenCalledTimes(1);
    expect(btn.hasAttribute("disabled")).toBe(true);

    // 2. 选图完成后立即解锁，下一次点击正常触发。
    const img = new File([new Uint8Array([1, 2, 3])], "a.png", { type: "image/png" });
    fireEvent.change(input, { target: { files: [img] } });
    expect(onPick).toHaveBeenCalledWith([img]);
    expect(btn.hasAttribute("disabled")).toBe(false);

    // 3. 弹出系统相册切后台（blur）期间保持锁定，取消或返回前台（focus）后解锁。
    fireEvent.click(btn);
    expect(clickSpy).toHaveBeenCalledTimes(2);
    act(() => {
      window.dispatchEvent(new Event("blur"));
      vi.advanceTimersByTime(5_000);
    });
    expect(btn.hasAttribute("disabled")).toBe(true);
    act(() => {
      window.dispatchEvent(new Event("focus"));
      vi.advanceTimersByTime(350);
    });
    expect(btn.hasAttribute("disabled")).toBe(false);

    // 4. 原生 cancel 事件立即解锁。
    fireEvent.click(btn);
    expect(clickSpy).toHaveBeenCalledTimes(3);
    act(() => {
      input.dispatchEvent(new Event("cancel"));
    });
    expect(btn.hasAttribute("disabled")).toBe(false);

    // 5. 无 blur 环境中兜底超时自动解锁，不会卡死按钮。
    fireEvent.click(btn);
    expect(clickSpy).toHaveBeenCalledTimes(4);
    act(() => {
      vi.advanceTimersByTime(850);
    });
    expect(btn.hasAttribute("disabled")).toBe(false);
    clickSpy.mockRestore();
  });

  it("代码修改工具默认展开精简 Diff 预览，点击可展开完整 Diff 并支持彻底折叠", () => {
    const bodyLines = Array.from({ length: 12 }, (_, i) => `+const line${i + 1} = ${i + 1};`);
    const diff = [
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -1,2 +1,14 @@",
      " const header = 0;",
      "-const oldVal = 1;",
      ...bodyLines,
    ].join("\n");

    const view = render(
      <ToolCard
        name="edit_file"
        input="Edit File src/demo.ts"
        output={diff}
        ok={true}
        duration="0.1s"
      />,
    );

    // 顶栏剥离冗余 File 前缀并显示增删计数，默认展开精简 Diff 预览（最多 7 行）与剩余提示。
    expect(screen.getByText("src/demo.ts")).toBeTruthy();
    expect(screen.getByText("+12")).toBeTruthy();
    expect(screen.getByText("-1")).toBeTruthy();
    const preview = view.container.querySelector("[data-edit-diff-preview]");
    expect(preview).not.toBeNull();
    expect(screen.getByText(/还有 7 行变更/)).toBeTruthy();

    // 点击精简预览直接展开完整 Diff 卡片。
    fireEvent.click(preview!);
    expect(view.container.querySelector('[data-diff-file="src/demo.ts"]')).not.toBeNull();

    // 再点顶栏彻底收起，不再保留预览区。
    fireEvent.click(screen.getByRole("button", { name: /src\/demo\.ts/ }));
    expect(view.container.querySelector('[data-diff-file="src/demo.ts"]')).toBeNull();
    expect(view.container.querySelector("[data-edit-diff-preview]")).toBeNull();
  });

  it("非编辑类工具保持默认收起不展示预览", () => {
    const view = render(
      <ToolCard name="bash" input="echo hi" output="hi" ok={true} duration="0.1s" />,
    );
    expect(view.container.querySelector("[data-edit-diff-preview]")).toBeNull();
  });

  it("parseUnifiedDiff 在活跃 hunk 内不把删掉的 `-- ` 或新增的 `++ ` 误判为新文件头", () => {
    const raw = [
      "--- a/docs/guide.md",
      "+++ b/docs/guide.md",
      "@@ -1,3 +1,3 @@",
      " title",
      "--- old separator",
      "+++ new separator",
      " footer",
    ].join("\n");
    const blocks = parseUnifiedDiff(raw);
    expect(blocks).toHaveLength(1);
    expect(blocks[0]?.path).toBe("docs/guide.md");
    expect(blocks[0]?.added).toBe(1);
    expect(blocks[0]?.removed).toBe(1);
  });
});
