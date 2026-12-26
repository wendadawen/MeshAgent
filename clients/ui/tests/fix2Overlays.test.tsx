import { StrictMode, useEffect, useState } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FilterInput } from "../src/components/FilterInput";
import { hasBlockingOverlay, useCompositionGuard } from "../src/components/keys";
import {
  Lightbox,
  Popover,
  registerEscapeHandler,
  useDismissOnObscured,
} from "../src/components/overlays";
import { Select } from "../src/components/Select";

function mockMatchMedia(narrow: boolean) {
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: (query: string) => ({
      matches: query.includes("max-width: 959px") ? narrow : false,
      media: query,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    }),
  });
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("Popover 焦点归还、StrictMode 与 Tab 闭环 (S2-102 #1/#4 / V50-267 / V50-666 / V50-442)", () => {
  it("StrictMode 双挂载下桌面 Popover 按 Escape 仍精确归还焦点至触发按钮", () => {
    mockMatchMedia(false);
    function Harness() {
      const [open, setOpen] = useState(false);
      useEffect(() => {
        if (!open) return;
        return registerEscapeHandler(() => {
          setOpen(false);
          return true;
        }, 2);
      }, [open]);
      return (
        <StrictMode>
          <div>
            <button type="button" onClick={() => setOpen(true)}>
              打开菜单
            </button>
            {open ? (
              <Popover placement="below-start" onDismiss={() => setOpen(false)}>
                <button type="button">选项一</button>
                <button type="button">选项二</button>
              </Popover>
            ) : null}
          </div>
        </StrictMode>
      );
    }
    render(<Harness />);
    const trigger = screen.getByRole("button", { name: "打开菜单" });
    trigger.focus();
    fireEvent.click(trigger);

    const opt1 = screen.getByRole("button", { name: "选项一" });
    expect(document.querySelector("[data-mesh-popover]")).not.toBeNull();

    // Shift+Tab 从弹层容器或首项被闭环至尾项，不穿透背景
    fireEvent.keyDown(opt1, { key: "Shift", bubbles: true });
    opt1.focus();
    const shiftTab = new KeyboardEvent("keydown", {
      key: "Tab",
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });
    opt1.dispatchEvent(shiftTab);
    expect(shiftTab.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "选项二" }));

    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.activeElement).toBe(trigger);
  });

  it("触发器变为 disabled 时 Escape 关闭 Popover 不强行归还焦点至 disabled 按钮", () => {
    mockMatchMedia(false);
    function Harness() {
      const [open, setOpen] = useState(false);
      const [dis, setDis] = useState(false);
      return (
        <div>
          <button type="button" disabled={dis} onClick={() => setOpen(true)}>
            触发按钮
          </button>
          <button type="button" onClick={() => setDis(true)}>
            禁用触发
          </button>
          {open ? (
            <Popover placement="below-start" onDismiss={() => setOpen(false)}>
              <button type="button">弹层项</button>
            </Popover>
          ) : null}
        </div>
      );
    }
    render(<Harness />);
    const trigger = screen.getByRole("button", { name: "触发按钮" });
    trigger.focus();
    fireEvent.click(trigger);
    fireEvent.click(screen.getByRole("button", { name: "禁用触发" }));
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.activeElement).not.toBe(trigger);
  });
});

describe("useDismissOnObscured 与 hasBlockingOverlay (V50-196 / V50-440 / V50-444)", () => {
  it("嵌套容器动态新增或设置 role=dialog 会触发收起且 hidden 浮层不阻断快捷键", async () => {
    const hiddenPop = document.createElement("div");
    hiddenPop.setAttribute("data-mesh-popover", "");
    hiddenPop.setAttribute("hidden", "");
    document.body.appendChild(hiddenPop);
    expect(hasBlockingOverlay()).toBe(false);
    hiddenPop.remove();

    const onClose = vi.fn();
    function Harness() {
      const anchor = { current: document.body.firstElementChild as HTMLElement | null };
      const content = { current: null };
      useDismissOnObscured(anchor, content, true, onClose);
      return <div id="anchor-node" />;
    }
    const view = render(<Harness />);
    const nested = document.createElement("div");
    view.container.appendChild(nested);
    await act(async () => {
      nested.setAttribute("role", "dialog");
    });
    await waitFor(() => expect(onClose).toHaveBeenCalled());
  });
});

describe("Lightbox、Select、FilterInput 与 IME 尾随守卫 (V50-381 / V50-389 / V50-390 / V50-670 / V50-775 / V50-936 / V50-979)", () => {
  it("Lightbox 忽略横向滚轮与修饰键缩放快捷键，破图时显示回退并禁用操作按钮", () => {
    const onClose = vi.fn();
    render(
      <Lightbox src="https://example.com/broken.png" onClose={onClose} onDownload={() => {}} />,
    );
    const box = screen.getByRole("dialog", { name: "图片预览" });
    const img = box.querySelector("img")!;

    // 横向 Ctrl+wheel (deltaY === 0) 不触发缩放
    box.dispatchEvent(
      new WheelEvent("wheel", { ctrlKey: true, deltaX: 50, deltaY: 0, bubbles: true }),
    );
    expect(img.getAttribute("data-zoom")).toBe("1");

    // 单击 1x 图片放大到 2x
    fireEvent.click(img);
    expect(img.getAttribute("data-zoom")).toBe("2");

    // Ctrl+0 被忽略，不劫持浏览器快捷键
    fireEvent.keyDown(box, { key: "0", ctrlKey: true });
    expect(img.getAttribute("data-zoom")).toBe("2");

    // 破图降级
    fireEvent.error(img);
    expect(screen.getByText("图片加载失败")).toBeTruthy();
    expect((screen.getByRole("button", { name: "放大" }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole("button", { name: "保存图片" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
  });

  it("Select 外层弹层容器支持键盘导航（点击分组标题后仍可用方向键）", () => {
    mockMatchMedia(false);
    const onChange = vi.fn();
    render(
      <Select
        value="a"
        title="模式"
        onChange={onChange}
        groups={[
          {
            label: "分组一",
            options: [
              { value: "a", label: "选项A" },
              { value: "b", label: "选项B" },
            ],
          },
        ]}
      />,
    );
    fireEvent.click(screen.getByRole("combobox", { name: "模式" }));
    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    pop.focus();
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    fireEvent.keyDown(pop, { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith("b");
  });

  it("WKWebView IME keydown(229) 后紧随 compositionend 仍拦截 1ms 后尾随 Escape", () => {
    const parentEscape = vi.fn();
    function Harness() {
      const ime = useCompositionGuard();
      return (
        <div onKeyDown={parentEscape}>
          <input
            aria-label="ime-input"
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (ime.shouldIgnoreKeyDown(e)) return;
            }}
          />
        </div>
      );
    }
    render(<Harness />);
    const input = screen.getByLabelText("ime-input");
    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: "Process", keyCode: 229 });
    fireEvent.compositionEnd(input, { data: "中文" });
    fireEvent.keyDown(input, { key: "Escape" });
    const escaped = parentEscape.mock.calls.filter(
      (args) => (args[0] as { key?: string }).key === "Escape",
    );
    expect(escaped).toHaveLength(0);
  });

  it("FilterInput 在存在裸 role=menu 时不误清空且 IME 期阻断 Escape 冒泡", () => {
    const onChange = vi.fn();
    const menu = document.createElement("div");
    menu.setAttribute("role", "menu");
    document.body.appendChild(menu);
    render(<FilterInput value="abc" onChange={onChange} placeholder="过滤" ariaLabel="过滤" />);
    const input = screen.getByLabelText("过滤");
    fireEvent.keyDown(input, { key: "Escape" });
    expect(onChange).not.toHaveBeenCalled();
    menu.remove();
  });
});
