// 浮层焦点陷阱、Popover/Dialog/Lightbox、下拉/搜索/行内编辑控件与 IME Escape 守卫回归测试。

import { StrictMode, useEffect, useRef, useState } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EditableText } from "../src/components/EditableText";
import { FilterInput } from "../src/components/FilterInput";
import { InlineSearchBar } from "../src/components/InlineSearchBar";
import { hasBlockingOverlay, useCompositionGuard } from "../src/components/keys";
import {
  Dialog,
  Lightbox,
  Popover,
  registerEscapeHandler,
  suppressNextClick,
  useDismissOnObscured,
  useFocusTrap,
} from "../src/components/overlays";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { Select } from "../src/components/Select";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { deferred } from "./fixtures/domain";

const noop = () => undefined;
const btn = (name: string) => screen.getByRole<HTMLButtonElement>("button", { name });

function mockMatchMedia(narrow: boolean) {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: query.includes("959px") ? narrow : false,
    media: query,
    addEventListener: noop,
    removeEventListener: noop,
    addListener: noop,
    removeListener: noop,
    dispatchEvent: () => true,
  }));
}

const dispatchKey = (target: EventTarget, init: KeyboardEventInit, timeStamp?: number) => {
  const ev = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  if (timeStamp !== undefined) Object.defineProperty(ev, "timeStamp", { value: timeStamp });
  target.dispatchEvent(ev);
  return ev;
};

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Popover / Dialog / FocusTrap / 遮挡与返回栈回归", () => {
  it("StrictMode 桌面 Popover Shift+Tab 闭环与 Esc 回焦；触发器 disabled 时不强行回焦", () => {
    mockMatchMedia(false);
    function Harness() {
      const [open, setOpen] = useState(false);
      const [dis, setDis] = useState(false);
      useEffect(
        () => (open ? registerEscapeHandler(() => (setOpen(false), true), 2) : undefined),
        [open],
      );
      return (
        <StrictMode>
          <div>
            <button type="button" disabled={dis} onClick={() => setOpen(true)}>
              打开菜单
            </button>
            <button type="button" onClick={() => setDis(true)}>
              禁用触发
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
    const trigger = btn("打开菜单");
    trigger.focus();
    fireEvent.click(trigger);

    const opt1 = btn("选项一");
    opt1.focus();
    expect(dispatchKey(opt1, { key: "Tab", shiftKey: true }).defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(btn("选项二"));

    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.activeElement).toBe(trigger);

    fireEvent.click(trigger);
    fireEvent.click(btn("禁用触发"));
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.activeElement).not.toBe(trigger);
  });

  it("useFocusTrap 涵盖 details > summary；Dialog 放行桌面 Portal Popover 内部 Tab 并在边缘回收", () => {
    mockMatchMedia(false);
    function DetailsTrap() {
      const ref = useRef<HTMLDivElement>(null);
      useFocusTrap(ref, true);
      return (
        <div ref={ref} tabIndex={-1}>
          <button type="button">首按钮</button>
          <details>
            <summary data-testid="sum">展开详情</summary>
            <button type="button">隐藏内按钮</button>
          </details>
        </div>
      );
    }
    const v1 = render(<DetailsTrap />);
    const first = btn("首按钮");
    const summary = screen.getByTestId("sum");
    summary.focus();
    fireEvent.keyDown(summary, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(summary);
    v1.unmount();

    render(
      <Dialog title="外层弹窗" onClose={noop}>
        <button type="button">弹窗首按钮</button>
        <Popover placement="below-start" onDismiss={noop}>
          <button type="button">弹层按钮一</button>
          <button type="button">弹层按钮二</button>
        </Popover>
      </Dialog>,
    );
    const [popBtn1, popBtn2] = [btn("弹层按钮一"), btn("弹层按钮二")];
    popBtn1.focus();
    expect(dispatchKey(popBtn1, { key: "Tab" }).defaultPrevented).toBe(false);
    popBtn2.focus();
    expect(dispatchKey(popBtn2, { key: "Tab" }).defaultPrevented).toBe(true);
  });

  it("嵌套弹窗与移动端抽屉焦点回退安全，不弹回 textarea 且 StrictMode Dialog 保留 autoFocus", () => {
    mockMatchMedia(true);
    function NestedHarness() {
      const [showB, setShowB] = useState(false);
      const [dis, setDis] = useState(false);
      const [showSheet, setShowSheet] = useState(false);
      return (
        <Dialog title="弹窗A" onClose={noop}>
          <button type="button" disabled={dis} onClick={() => setShowB(true)}>
            打开B
          </button>
          <input aria-label="输入框" />
          <button type="button" onClick={() => setShowSheet(true)}>
            开抽屉
          </button>
          {showB && (
            <Dialog title="弹窗B" onClose={() => setShowB(false)}>
              <button type="button" onClick={() => (setDis(true), setShowB(false))}>
                禁用并关B
              </button>
            </Dialog>
          )}
          {showSheet && (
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
          )}
        </Dialog>
      );
    }
    const nested = render(<NestedHarness />);
    const dlgA = screen.getByRole("dialog", { name: "弹窗A" });
    fireEvent.click(btn("打开B"));
    fireEvent.click(btn("禁用并关B"));
    expect(document.activeElement).toBe(dlgA);

    screen.getByLabelText("输入框").focus();
    fireEvent.click(btn("开抽屉"));
    expect(screen.getByRole("dialog", { name: "选择" }).getAttribute("aria-modal")).toBe("true");
    fireEvent.click(btn("关闭抽屉"));
    expect(document.activeElement).toBe(dlgA);
    nested.unmount();

    const ta = document.createElement("textarea");
    const trigger = document.createElement("button");
    document.body.append(ta, trigger);
    try {
      ta.focus();
      const pop = render(
        <Popover placement="above-start" mobileSheet sheetTitle="菜单" onDismiss={noop}>
          <button type="button">选项</button>
        </Popover>,
      );
      expect(document.activeElement).not.toBe(ta);
      pop.unmount();
      expect(document.activeElement).not.toBe(ta);

      trigger.focus();
      const dlg = render(
        <StrictMode>
          <Dialog title="严格模式聚焦" onClose={noop}>
            <input autoFocus aria-label="严格输入" />
          </Dialog>
        </StrictMode>,
      );
      expect(document.activeElement).toBe(screen.getByLabelText("严格输入"));
      dlg.unmount();
      expect(document.activeElement).toBe(trigger);
    } finally {
      ta.remove();
      trigger.remove();
    }
  });

  it("Popover 矮视口翻转钳位、suppressNextClick 超时清理、useDismissOnObscured 与 hidden 浮层隔离", async () => {
    mockMatchMedia(false);
    const [origH, origW] = [window.innerHeight, window.innerWidth];
    Object.defineProperties(window, {
      innerHeight: { value: 100, configurable: true },
      innerWidth: { value: 400, configurable: true },
    });
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        return this.hasAttribute("data-mesh-popover")
          ? new DOMRect(10, 0, 200, 180)
          : new DOMRect(10, 10, 80, 24);
      });
    const hSpy = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(180);
    const wSpy = vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(200);
    function FlipHarness() {
      const [open, setOpen] = useState(false);
      const close = () => setOpen(false);
      return (
        <div>
          <button type="button" onClick={() => setOpen((v) => !v)}>
            触发菜单
          </button>
          {open && (
            <Popover placement="above-start" onDismiss={close}>
              <button type="button" onClick={close}>
                菜单项
              </button>
            </Popover>
          )}
        </div>
      );
    }
    const flipView = render(<FlipHarness />);
    const trigger = screen.getByRole("button", { name: "触发菜单" });
    trigger.focus();
    fireEvent.click(trigger);
    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    expect(document.activeElement).toBe(pop);
    expect(Number.parseInt(pop.style.getPropertyValue("--pop-max-h"), 10)).toBeLessThanOrEqual(84);
    expect(Number.parseInt(pop.style.getPropertyValue("--pop-y"), 10)).toBeGreaterThanOrEqual(8);
    const itemBtn = screen.getByRole("button", { name: "菜单项" });
    itemBtn.focus();
    fireEvent.keyDown(itemBtn, { key: "Escape" });
    fireEvent.click(itemBtn);
    expect(document.activeElement).toBe(trigger);
    flipView.unmount();
    [rectSpy, hSpy, wSpy].forEach((s) => s.mockRestore());
    Object.defineProperties(window, {
      innerHeight: { value: origH, configurable: true },
      innerWidth: { value: origW, configurable: true },
    });

    const hiddenPop = document.createElement("div");
    hiddenPop.setAttribute("data-mesh-popover", "");
    hiddenPop.setAttribute("hidden", "");
    document.body.appendChild(hiddenPop);
    expect(hasBlockingOverlay()).toBe(false);
    hiddenPop.remove();

    const onObscured = vi.fn();
    function ObscuredHarness() {
      useDismissOnObscured(
        { current: document.body.firstElementChild as HTMLElement | null },
        { current: null },
        true,
        onObscured,
      );
      return <div id="anchor-node" />;
    }
    const obsView = render(<ObscuredHarness />);
    const nested = document.createElement("div");
    obsView.container.appendChild(nested);
    await act(async () => nested.setAttribute("role", "dialog"));
    await waitFor(() => expect(onObscured).toHaveBeenCalled());
    obsView.unmount();

    vi.useFakeTimers();
    const down = new Event("pointerdown", { bubbles: true }) as PointerEvent;
    Object.defineProperties(down, { pointerType: { value: "touch" }, pointerId: { value: 7 } });
    suppressNextClick(down);
    act(() => vi.advanceTimersByTime(2100));
    const clicked = vi.fn();
    document.body.addEventListener("click", clicked, { once: true });
    const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true, detail: 1 });
    document.body.dispatchEvent(clickEv);
    expect([clicked.mock.calls.length, clickEv.defaultPrevented]).toEqual([1, false]);
  });

  it("Dialog closeDisabled 禁用关闭按钮，AddHubDialog 提交中禁用关闭并在完成后恢复", async () => {
    const lockedView = render(
      <Dialog title="锁定弹窗" closeDisabled onClose={noop}>
        <span>body</span>
      </Dialog>,
    );
    expect(btn("关闭").disabled).toBe(true);
    lockedView.unmount();

    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "addHub").mockImplementation(() => gate.promise);
    useMesh.setState({ dialog: { kind: "addHub" } });
    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-test" },
    });
    fireEvent.click(btn("连接"));
    expect(btn("关闭").disabled).toBe(true);
    expect(btn("取消").disabled).toBe(true);
    fireEvent.click(btn("关闭"));
    expect(useMesh.getState().dialog).not.toBeNull();
    await act(async () => {
      gate.resolve(false);
      await Promise.resolve();
    });
    expect(btn("关闭").disabled).toBe(false);
    fireEvent.click(btn("关闭"));
    expect(useMesh.getState().dialog).toBeNull();
  });
});

describe("Lightbox / Select / SearchableSelect / InlineSearchBar / EditableText / IME 回归", () => {
  it("Lightbox 遮罩起手才关闭、支持键盘与纵向 Ctrl+Wheel 缩放、忽略横向滚轮与 Ctrl+0、破图降级", () => {
    const onClose = vi.fn();
    render(<Lightbox src="https://example.com/a.png" onClose={onClose} onDownload={noop} />);
    const dlg = screen.getByRole("dialog", { name: "图片预览" });
    const img = dlg.querySelector("img")!;

    fireEvent.pointerDown(img);
    fireEvent.click(dlg);
    expect(onClose).not.toHaveBeenCalled();

    const zoom = () => img.getAttribute("data-zoom");
    dlg.dispatchEvent(
      new WheelEvent("wheel", { ctrlKey: true, deltaX: 50, deltaY: 0, bubbles: true }),
    );
    expect(zoom()).toBe("1");
    fireEvent.keyDown(dlg, { key: "+" });
    expect(zoom()).toBe("1.5");
    fireEvent.wheel(dlg, { deltaY: -100, ctrlKey: true });
    expect(zoom()).toBe("1.75");
    fireEvent.keyDown(dlg, { key: "0" });
    expect(zoom()).toBe("1");
    fireEvent.click(img);
    expect(zoom()).toBe("2");
    fireEvent.keyDown(dlg, { key: "0", ctrlKey: true });
    expect(zoom()).toBe("2");

    fireEvent.error(img);
    expect(screen.getByText("图片加载失败")).toBeTruthy();
    expect([btn("放大").disabled, btn("保存图片").disabled]).toEqual([true, true]);

    fireEvent.pointerDown(dlg);
    fireEvent.click(dlg);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("Select 外层容器方向键导航与分组缩减重焦；SearchableSelect 清空回车/缩扩/隐藏收起/抽屉防击穿", async () => {
    mockMatchMedia(false);
    const onSel = vi.fn();
    const opts3 = [
      { value: "1", label: "一" },
      { value: "2", label: "二" },
      { value: "3", label: "三" },
    ];
    const selEl = (value: string, n: number) => (
      <Select
        value={value}
        title="模式"
        onChange={onSel}
        groups={[{ label: "分组一", options: opts3.slice(0, n) }]}
      />
    );
    const selView = render(selEl("3", 3));
    fireEvent.click(screen.getByRole("combobox", { name: "模式" }));
    expect(document.activeElement).toBe(screen.getByRole("option", { name: "三" }));
    selView.rerender(selEl("1", 1));
    expect(document.activeElement).toBe(screen.getByRole("option", { name: "一" }));
    selView.rerender(selEl("1", 2));
    const pop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    pop.focus();
    fireEvent.keyDown(pop, { key: "ArrowDown" });
    fireEvent.keyDown(pop, { key: "Enter" });
    expect(onSel).toHaveBeenCalledWith("2");
    selView.unmount();

    const errSpy = vi.spyOn(console, "error").mockImplementation(noop);
    const onSS = vi.fn();
    const opts5 = ["a", "b", "c", "d", "e"].map((v) => ({ value: v, label: v.toUpperCase() }));
    const groups5 = [
      { label: "", options: opts5 },
      { label: "", options: [] },
    ];
    const ssEl = (groups: typeof groups5) => (
      <SearchableSelect value="a" groups={groups} onChange={onSS} title="选分支" />
    );
    const ssView = render(ssEl(groups5));
    fireEvent.click(screen.getByRole("button", { name: "A" }));
    const input = screen.getByRole("combobox");
    fireEvent.change(input, { target: { value: "a" } });
    const clearBtn = screen.getByRole("button", { name: "清空搜索" });
    clearBtn.focus();
    fireEvent.keyDown(clearBtn, { key: "Enter" });
    expect(onSS).not.toHaveBeenCalled();

    fireEvent.change(input, { target: { value: "" } });
    for (let i = 0; i < 4; i += 1) fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(screen.getAllByRole("option")[4]!.id).toBe(input.getAttribute("aria-activedescendant"));
    ssView.rerender(ssEl([{ label: "", options: opts5.slice(0, 2) }]));
    ssView.rerender(ssEl(groups5));
    expect(screen.getAllByRole("option")[1]!.id).toBe(input.getAttribute("aria-activedescendant"));
    expect(errSpy.mock.calls.find((c) => String(c[0]).includes("same key"))).toBeUndefined();
    ssView.unmount();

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
    fireEvent.pointerDown(document.querySelector<HTMLElement>("[data-mesh-popover]")!);
    expect(document.querySelector("[data-ss-pop]")).toBeTruthy();
    container.querySelector<HTMLElement>('[data-testid="pane"]')!.hidden = true;
    await act(async () => Promise.resolve());
    expect(document.querySelector("[data-ss-pop]")).toBeNull();
  });

  it("InlineSearchBar 越界钳位、非输入框 Esc 与多实例聚焦关闭回焦；EditableText 提交/取消回焦", () => {
    const bar = (
      label: string,
      onClose: () => void,
      extra?: { total?: number; activeIndex?: number; clearable?: boolean },
    ) => (
      <InlineSearchBar
        query="abc"
        total={extra?.total ?? 1}
        activeIndex={extra?.activeIndex ?? 0}
        placeholder={label}
        inputAriaLabel={label}
        clearable={extra?.clearable}
        onChange={noop}
        onPrev={noop}
        onNext={noop}
        onClose={onClose}
      />
    );
    const trigger = document.createElement("button");
    trigger.textContent = "打开搜索";
    document.body.appendChild(trigger);
    trigger.focus();

    const onClose = vi.fn();
    const view = render(bar("查找", onClose, { total: 3, activeIndex: 5, clearable: true }));
    expect(screen.getByText("3 / 3")).toBeTruthy();
    const nextBtn = screen.getByTitle("下一条匹配");
    nextBtn.focus();
    fireEvent.keyDown(nextBtn, { key: "Escape" });
    fireEvent.click(screen.getByRole("button", { name: "关闭搜索" }));
    expect(onClose).toHaveBeenCalledTimes(2);
    view.unmount();
    expect(document.activeElement).toBe(trigger);
    trigger.remove();

    const [closeA, closeB] = [vi.fn(), vi.fn()];
    const multi = render(
      <>
        {bar("搜索A", closeA)}
        {bar("搜索B", closeB)}
      </>,
    );
    screen.getByLabelText("搜索A").focus();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(closeA).toHaveBeenCalledTimes(1);
    expect(closeB).not.toHaveBeenCalled();
    multi.unmount();

    const onCommit = vi.fn();
    render(<EditableText value="原标题" onCommit={onCommit} />);
    fireEvent.click(screen.getByRole("button", { name: "原标题" }));
    const editInput = screen.getByRole("textbox");
    fireEvent.change(editInput, { target: { value: "新标题" } });
    fireEvent.keyDown(editInput, { key: "Enter" });
    expect(onCommit).toHaveBeenCalledWith("新标题");
    expect(document.activeElement?.getAttribute("role")).toBe("button");
    fireEvent.click(screen.getByRole("button", { name: "原标题" }));
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Escape" });
    expect(document.activeElement?.getAttribute("role")).toBe("button");
  });

  it("IME 组词 Escape 24ms 窗口、WKWebView keyCode 229 尾随 Escape 与裸 role=menu 防误清空", () => {
    const onGlobalClose = vi.fn(() => true);
    const off = registerEscapeHandler(onGlobalClose, 2);
    try {
      const fView = render(<FilterInput value="" onChange={noop} placeholder="搜索" />);
      const input = screen.getByPlaceholderText("搜索");
      const compEnd = new CompositionEvent("compositionend", { bubbles: true });
      fireEvent(input, compEnd);
      expect(dispatchKey(input, { key: "Escape" }, compEnd.timeStamp + 10).defaultPrevented).toBe(
        true,
      );
      expect(onGlobalClose).not.toHaveBeenCalled();
      dispatchKey(input, { key: "Escape" }, compEnd.timeStamp + 40);
      expect(onGlobalClose).toHaveBeenCalledTimes(1);
      fView.unmount();
    } finally {
      off();
    }

    const parentEscape = vi.fn();
    function ImeHarness() {
      const ime = useCompositionGuard();
      return (
        <div onKeyDown={parentEscape}>
          <input
            aria-label="ime-input"
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => void ime.shouldIgnoreKeyDown(e)}
          />
        </div>
      );
    }
    const imeView = render(<ImeHarness />);
    const imeInput = screen.getByLabelText("ime-input");
    fireEvent.compositionStart(imeInput);
    fireEvent.keyDown(imeInput, { key: "Process", keyCode: 229 });
    fireEvent.compositionEnd(imeInput, { data: "中文" });
    fireEvent.keyDown(imeInput, { key: "Escape" });
    expect(
      parentEscape.mock.calls.filter(([e]) => (e as { key?: string }).key === "Escape"),
    ).toHaveLength(0);
    imeView.unmount();

    const onChange = vi.fn();
    const menu = document.createElement("div");
    menu.setAttribute("role", "menu");
    document.body.appendChild(menu);
    try {
      render(<FilterInput value="abc" onChange={onChange} placeholder="过滤" ariaLabel="过滤" />);
      fireEvent.keyDown(screen.getByLabelText("过滤"), { key: "Escape" });
      expect(onChange).not.toHaveBeenCalled();
    } finally {
      menu.remove();
    }
  });
});
