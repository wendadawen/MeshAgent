// 浮层焦点陷阱、Popover 翻转、Lightbox 缩放与下拉/搜索/行内编辑控件专项回归测试。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EditableText } from "../src/components/EditableText";
import { InlineSearchBar } from "../src/components/InlineSearchBar";
import {
  Dialog,
  Lightbox,
  Popover,
  registerEscapeHandler,
  suppressNextClick,
  useFocusTrap,
} from "../src/components/overlays";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { Select } from "../src/components/Select";

function mockMatchMedia(matches: boolean) {
  const listeners = new Set<() => void>();
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query.includes("959px") ? matches : false,
    media: query,
    onchange: null,
    addEventListener: (_: string, fn: () => void) => listeners.add(fn),
    removeEventListener: (_: string, fn: () => void) => listeners.delete(fn),
    addListener: (fn: () => void) => listeners.add(fn),
    removeListener: (fn: () => void) => listeners.delete(fn),
    dispatchEvent: () => true,
  }));
}

function fireTimed(target: EventTarget, event: Event, timeStamp: number) {
  Object.defineProperty(event, "timeStamp", { value: timeStamp });
  target.dispatchEvent(event);
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("overlayCore 与 overlays 回归", () => {
  it("BUG-157: useFocusTrap 包含 details > summary 并排除折叠 details 内元素", () => {
    function Harness() {
      const ref = useRef<HTMLDivElement>(null);
      useFocusTrap(ref, true);
      return (
        <div ref={ref} tabIndex={-1} data-testid="dlg">
          <button type="button">首按钮</button>
          <details>
            <summary data-testid="sum">展开详情</summary>
            <button type="button">隐藏内按钮</button>
          </details>
        </div>
      );
    }
    render(<Harness />);
    const first = screen.getByRole("button", { name: "首按钮" });
    const summary = screen.getByTestId("sum");
    summary.focus();
    fireEvent.keyDown(summary, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(summary);
  });

  it("BUG-261: suppressNextClick 缺少 pointerup 时超时自动清理，不永久吞点击", () => {
    vi.useFakeTimers();
    const down = new Event("pointerdown", { bubbles: true }) as PointerEvent;
    Object.defineProperty(down, "pointerType", { value: "touch" });
    Object.defineProperty(down, "pointerId", { value: 7 });
    suppressNextClick(down);

    act(() => {
      vi.advanceTimersByTime(2100);
    });

    const clicked = vi.fn();
    document.body.addEventListener("click", clicked, { once: true });
    const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true, detail: 1 });
    document.body.dispatchEvent(clickEv);
    expect(clicked).toHaveBeenCalledTimes(1);
    expect(clickEv.defaultPrevented).toBe(false);
  });

  it("BUG-367: 全局 registerEscapeHandler 拦截 WKWebView compositionend 后 24ms 内伴随 Escape", () => {
    const onEsc = vi.fn(() => true);
    const off = registerEscapeHandler(onEsc, 2);
    const input = document.createElement("input");
    document.body.appendChild(input);

    fireTimed(input, new CompositionEvent("compositionend", { bubbles: true }), 1000);
    fireTimed(input, new KeyboardEvent("keydown", { key: "Escape", bubbles: true }), 1010);
    expect(onEsc).not.toHaveBeenCalled();

    fireTimed(input, new KeyboardEvent("keydown", { key: "Escape", bubbles: true }), 1040);
    expect(onEsc).toHaveBeenCalledTimes(1);

    input.remove();
    off();
  });

  it("BUG-824: Dialog 焦点陷阱放行其内打开的桌面 Portal Popover 内部 Tab 并在边缘回收", () => {
    mockMatchMedia(false);
    function Harness() {
      const [popOpen, setPopOpen] = useState(true);
      return (
        <Dialog title="外层弹窗" onClose={() => undefined}>
          <button type="button">弹窗首按钮</button>
          {popOpen ? (
            <Popover placement="below-start" onDismiss={() => setPopOpen(false)}>
              <button type="button">弹层按钮一</button>
              <button type="button">弹层按钮二</button>
            </Popover>
          ) : null}
        </Dialog>
      );
    }
    render(<Harness />);
    const popBtn1 = screen.getByRole("button", { name: "弹层按钮一" });
    const popBtn2 = screen.getByRole("button", { name: "弹层按钮二" });
    popBtn1.focus();
    const innerTabEv = new KeyboardEvent("keydown", {
      key: "Tab",
      bubbles: true,
      cancelable: true,
    });
    popBtn1.dispatchEvent(innerTabEv);
    expect(innerTabEv.defaultPrevented).toBe(false);

    popBtn2.focus();
    const edgeTabEv = new KeyboardEvent("keydown", {
      key: "Tab",
      bubbles: true,
      cancelable: true,
    });
    popBtn2.dispatchEvent(edgeTabEv);
    expect(edgeTabEv.defaultPrevented).toBe(true);
  });

  it("BUG-825/826: 嵌套弹窗触发按钮 disabled 或 mobileSheet 跳过回焦时回退外层 Dialog 容器", () => {
    mockMatchMedia(true);
    function Harness() {
      const [showB, setShowB] = useState(false);
      const [disableTrigger, setDisableTrigger] = useState(false);
      const [showSheet, setShowSheet] = useState(false);
      return (
        <div>
          <Dialog title="弹窗A" onClose={() => undefined}>
            <button type="button" disabled={disableTrigger} onClick={() => setShowB(true)}>
              打开B
            </button>
            <input aria-label="输入框" />
            <button type="button" onClick={() => setShowSheet(true)}>
              开抽屉
            </button>
            {showB ? (
              <Dialog title="弹窗B" onClose={() => setShowB(false)}>
                <button
                  type="button"
                  onClick={() => {
                    setDisableTrigger(true);
                    setShowB(false);
                  }}
                >
                  禁用并关B
                </button>
              </Dialog>
            ) : null}
            {showSheet ? (
              <Popover
                placement="below-start"
                mobileSheet
                sheetTitle="选择"
                onDismiss={() => setShowSheet(false)}
              >
                <button type="button" onClick={() => setShowSheet(false)}>
                  关闭抽屉
                </button>
              </Popover>
            ) : null}
          </Dialog>
        </div>
      );
    }
    render(<Harness />);
    const dlgA = screen.getByRole("dialog", { name: "弹窗A" });

    fireEvent.click(screen.getByRole("button", { name: "打开B" }));
    fireEvent.click(screen.getByRole("button", { name: "禁用并关B" }));
    expect(document.activeElement).toBe(dlgA);

    const input = screen.getByLabelText("输入框");
    input.focus();
    fireEvent.click(screen.getByRole("button", { name: "开抽屉" }));
    const sheet = screen.getByRole("dialog", { name: "选择" });
    expect(sheet.getAttribute("aria-modal")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "关闭抽屉" }));
    expect(document.activeElement).toBe(dlgA);
  });

  it("BUG-153/880: Popover mobileSheet 具备 role=dialog、aria-modal 与 aria-label", () => {
    mockMatchMedia(true);
    render(
      <Popover
        placement="below-start"
        mobileSheet
        sheetTitle="更多操作"
        onDismiss={() => undefined}
      >
        <button type="button">项1</button>
      </Popover>,
    );
    const dlg = screen.getByRole("dialog", { name: "更多操作" });
    expect(dlg.getAttribute("aria-modal")).toBe("true");
  });

  it("BUG-284/414: 桌面 Popover 支持移焦与 Esc 回焦，above-start 顶空不足翻转且极矮视口不溢出", () => {
    mockMatchMedia(false);
    Object.defineProperty(window, "innerHeight", { value: 100, configurable: true });
    Object.defineProperty(window, "innerWidth", { value: 400, configurable: true });

    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button type="button" onClick={() => setOpen((v) => !v)}>
            触发菜单
          </button>
          {open ? (
            <Popover placement="above-start" onDismiss={() => setOpen(false)}>
              <button type="button" onClick={() => setOpen(false)}>
                菜单项
              </button>
            </Popover>
          ) : null}
        </div>
      );
    }
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.hasAttribute("data-mesh-popover")) return new DOMRect(10, 0, 200, 180);
      return new DOMRect(10, 10, 80, 24);
    });
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(180);
    vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(200);

    render(<Harness />);
    const trigger = screen.getByRole("button", { name: "触发菜单" });
    trigger.focus();
    fireEvent.click(trigger);

    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    expect(document.activeElement).toBe(pop);
    expect(Number.parseInt(pop.style.getPropertyValue("--pop-max-h"), 10)).toBeLessThanOrEqual(84);
    expect(Number.parseInt(pop.style.getPropertyValue("--pop-y"), 10)).toBeGreaterThanOrEqual(8);

    const closeBtn = screen.getByRole("button", { name: "菜单项" });
    closeBtn.focus();
    fireEvent.keyDown(closeBtn, { key: "Escape" });
    fireEvent.click(closeBtn);
    expect(document.activeElement).toBe(trigger);
  });

  it("BUG-704/829: Lightbox 仅遮罩按下+松手才关闭，且支持键盘/按钮/Ctrl+Wheel 缩放", () => {
    const onClose = vi.fn();
    render(<Lightbox src="https://example.com/a.png" onClose={onClose} />);
    const dlg = screen.getByRole("dialog", { name: "图片预览" });
    const img = dlg.querySelector("img")!;

    fireEvent.pointerDown(img);
    fireEvent.click(dlg);
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(dlg, { key: "+" });
    expect(img.getAttribute("data-zoom")).toBe("1.5");
    fireEvent.wheel(dlg, { deltaY: -100, ctrlKey: true });
    expect(img.getAttribute("data-zoom")).toBe("1.75");
    fireEvent.keyDown(dlg, { key: "0" });
    expect(img.getAttribute("data-zoom")).toBe("1");

    fireEvent.pointerDown(dlg);
    fireEvent.click(dlg);
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe("SearchableSelect / Select / InlineSearchBar / EditableText 回归", () => {
  it("BUG-034/413/835: 清空按钮回车不误提交；缩扩不突跳回旧 activeIdx；空标签无重复 key", () => {
    mockMatchMedia(false);
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const onChange = vi.fn();
    const groups5 = [
      {
        label: "",
        options: [
          { value: "a", label: "A" },
          { value: "b", label: "B" },
          { value: "c", label: "C" },
          { value: "d", label: "D" },
          { value: "e", label: "E" },
        ],
      },
      {
        label: "",
        options: [],
      },
    ];
    const groups2 = [{ label: "", options: groups5[0]!.options.slice(0, 2) }];

    const view = render(
      <SearchableSelect value="a" groups={groups5} onChange={onChange} title="选分支" />,
    );
    fireEvent.click(screen.getByRole("button", { name: "A" }));

    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: "a" } });
    const clearBtn = screen.getByRole("button", { name: "清空搜索" });
    clearBtn.focus();
    fireEvent.keyDown(clearBtn, { key: "Enter" });
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.getByRole("listbox")).toBeTruthy();

    fireEvent.change(input, { target: { value: "" } });
    for (let i = 0; i < 4; i += 1) fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(screen.getAllByRole("option")[4]!.id).toBe(input.getAttribute("aria-activedescendant"));

    view.rerender(
      <SearchableSelect value="a" groups={groups2} onChange={onChange} title="选分支" />,
    );
    view.rerender(
      <SearchableSelect value="a" groups={groups5} onChange={onChange} title="选分支" />,
    );
    expect(screen.getAllByRole("option")[1]!.id).toBe(input.getAttribute("aria-activedescendant"));

    const dupKeyMsg = errSpy.mock.calls.find((c) => String(c[0]).includes("same key"));
    expect(dupKeyMsg).toBeUndefined();
  });

  it("BUG-730/836: 祖先 hidden 时自动收起下拉 Portal；mobileSheet 遮罩 pointerdown 不击穿 onDismiss", async () => {
    mockMatchMedia(true);
    const { container } = render(
      <div data-testid="pane">
        <SearchableSelect
          value="main"
          groups={[{ options: [{ value: "main", label: "main" }] }]}
          title="分支"
        />
      </div>,
    );
    fireEvent.click(screen.getByRole("button", { name: "main" }));
    expect(document.querySelector("[data-ss-pop]")).toBeTruthy();

    const ovl = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    fireEvent.pointerDown(ovl);
    expect(document.querySelector("[data-ss-pop]")).toBeTruthy();

    const pane = container.querySelector<HTMLElement>('[data-testid="pane"]')!;
    pane.hidden = true;
    await act(async () => {
      await Promise.resolve();
    });
    expect(document.querySelector("[data-ss-pop]")).toBeNull();
  });

  it("BUG-834: Select 打开期间分组缩小卸载当前聚焦选项后重焦新 currentIdx", () => {
    mockMatchMedia(false);
    const g3 = [
      {
        label: "",
        options: [
          { value: "1", label: "一" },
          { value: "2", label: "二" },
          { value: "3", label: "三" },
        ],
      },
    ];
    const g1 = [{ label: "", options: [{ value: "1", label: "一" }] }];

    const view = render(<Select value="3" groups={g3} title="选数字" />);
    fireEvent.click(screen.getByRole("combobox", { name: "选数字" }));
    expect(document.activeElement).toBe(screen.getByRole("option", { name: "三" }));

    view.rerender(<Select value="1" groups={g1} title="选数字" />);
    expect(document.activeElement).toBe(screen.getByRole("option", { name: "一" }));
  });

  it("BUG-286/734/885: InlineSearchBar 在非输入框按钮按 Esc 或全局 Esc 均可关闭并回焦", () => {
    const opener = document.createElement("button");
    opener.textContent = "打开搜索";
    document.body.appendChild(opener);
    opener.focus();

    const onClose = vi.fn();
    const view = render(
      <InlineSearchBar
        query="abc"
        total={2}
        activeIndex={0}
        placeholder="查找"
        inputAriaLabel="查找输入框"
        clearable
        onChange={() => undefined}
        onPrev={() => undefined}
        onNext={() => undefined}
        onClose={onClose}
      />,
    );

    const nextBtn = screen.getByTitle("下一条匹配");
    nextBtn.focus();
    fireEvent.keyDown(nextBtn, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    view.unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });

  it("BUG-288/868: EditableText Enter 提交或 Esc 取消后焦点回到展示文字，不掉回 body", () => {
    const onCommit = vi.fn();
    render(<EditableText value="原标题" onCommit={onCommit} />);
    fireEvent.click(screen.getByRole("button", { name: "原标题" }));
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "新标题" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onCommit).toHaveBeenCalledWith("新标题");
    expect(document.activeElement?.getAttribute("role")).toBe("button");

    fireEvent.click(screen.getByRole("button", { name: "原标题" }));
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Escape" });
    expect(document.activeElement?.getAttribute("role")).toBe("button");
  });
});
