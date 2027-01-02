import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { createRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useCompositionGuard } from "../src/components/keys";
import { Popover } from "../src/components/overlays";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { Select } from "../src/components/Select";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("选择控件的定位、键盘与输入法交互", () => {
  it("P1-10: Popover contentRef 精确定位点内/点外、Select 键盘导航与 role=option、SearchableSelect 粗指针聚焦与委托", () => {
    // 1. 窄屏桌面视口（max-width: 959px 但 pointer: fine）：
    //    SearchableSelect 仍触发搜索框自动聚焦，且点击抽屉标题栏不误判为点外关闭
    const rafQueue: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    let coarsePointer = false;
    let narrowSheet = true;
    vi.stubGlobal("matchMedia", (query: string) => ({
      get matches() {
        if (query === "(pointer: coarse)") return coarsePointer;
        if (query === "(max-width: 959px)") return narrowSheet;
        return false;
      },
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    }));

    const onSearchChange = vi.fn();
    const ss = render(
      <div>
        <SearchableSelect
          value="a"
          sheetTitle="模型抽屉标题"
          groups={[
            {
              options: [
                { value: "a", label: "模型 A" },
                { value: "b", label: "模型 B" },
                { value: "c", label: "模型 C" },
              ],
            },
          ]}
          onChange={onSearchChange}
        />
        <div data-mesh-popover="" data-testid="other-popover">
          其他浮层
        </div>
      </div>,
    );

    const ssTrigger = screen.getByRole("button", { name: /模型 A/ });
    fireEvent.click(ssTrigger);
    // 尚未刷 rAF、焦点仍在触发器时，触发器在 open 态把 ArrowDown/End/Enter 委托给 handleKeyDown
    fireEvent.keyDown(ssTrigger, { key: "End" });
    const searchInput = screen.getByRole("combobox");
    act(() => {
      while (rafQueue.length) rafQueue.shift()!(0);
    });
    expect(document.activeElement).toBe(searchInput);

    // 点击窄屏底部抽屉标题栏（popSheetHead）属于 contentRef 内部，不得误关抽屉
    fireEvent.pointerDown(screen.getByText("模型抽屉标题"));
    expect(screen.queryByRole("listbox")).not.toBeNull();

    // 在触发器上按 Enter 提交刚才 End 选中的末项 "c"
    fireEvent.keyDown(ssTrigger, { key: "Enter" });
    expect(onSearchChange).toHaveBeenCalledWith("c");
    expect(screen.queryByRole("listbox")).toBeNull();

    // 粗指针触屏（pointer: coarse）打开 SearchableSelect 时不自动聚焦输入框拉起软键盘
    coarsePointer = true;
    rafQueue.length = 0;
    fireEvent.click(ssTrigger);
    expect(rafQueue).toHaveLength(0);
    // 点击外部其他 [data-mesh-popover] 元素能够准确收起当前浮层
    fireEvent.pointerDown(screen.getByTestId("other-popover"));
    expect(screen.queryByRole("listbox")).toBeNull();
    ss.unmount();

    // 2. Select 渲染 role="option"、支持 ArrowDown/ArrowUp/Home/End/Enter/Tab 键盘导航与 contentRef 点内保护
    coarsePointer = false;
    narrowSheet = false;
    const popContentRef = createRef<HTMLDivElement>();
    const onSelectChange = vi.fn();
    render(
      <div>
        <Popover placement="below-start" contentRef={popContentRef}>
          <span>独立浮层</span>
        </Popover>
        <Select
          title="主题选择"
          value="system"
          onChange={onSelectChange}
          groups={[
            {
              label: "外观",
              options: [
                { value: "system", label: "跟随系统" },
                { value: "light", label: "浅色" },
                { value: "dark", label: "深色" },
              ],
            },
          ]}
        />
      </div>,
    );
    expect(popContentRef.current?.textContent).toContain("独立浮层");

    const selTrigger = screen.getByRole("combobox", { name: "主题选择" });
    selTrigger.focus();
    fireEvent.keyDown(selTrigger, { key: "ArrowDown" });
    const options = screen.getAllByRole("option");
    expect(options).toHaveLength(3);
    expect(options[0]?.getAttribute("aria-selected")).toBe("true");

    fireEvent.keyDown(options[0]!, { key: "End" });
    expect(document.activeElement).toBe(options[2]);
    fireEvent.keyDown(options[2]!, { key: "Home" });
    expect(document.activeElement).toBe(options[0]);
    fireEvent.keyDown(options[0]!, { key: "ArrowDown" });
    expect(document.activeElement).toBe(options[1]);
    fireEvent.keyDown(options[1]!, { key: "Enter" });
    expect(onSelectChange).toHaveBeenCalledWith("light");
    expect(document.activeElement).toBe(selTrigger);

    // Tab 收起浮层并归还焦点到触发器；点击其他 Popover 同样精确收起 Select
    fireEvent.click(selTrigger);
    fireEvent.keyDown(screen.getAllByRole("option")[0]!, { key: "Tab" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(selTrigger);

    fireEvent.click(selTrigger);
    fireEvent.pointerDown(popContentRef.current!);
    expect(screen.queryByRole("listbox")).toBeNull();
  });

  it("QuestionStepper 多题单选再次点击取消选中且不自动翻页，useCompositionGuard 拦截同帧 Escape", () => {
    vi.useFakeTimers();
    const items = [
      {
        id: "q1",
        prompt: "第一题",
        options: [
          { id: "a", label: "选项 A" },
          { id: "b", label: "选项 B" },
        ],
        multi_select: false,
        required: false,
        allow_text: true,
      },
      {
        id: "q2",
        prompt: "第二题",
        options: [{ id: "c", label: "选项 C" }],
        multi_select: false,
        required: false,
        allow_text: true,
      },
    ];

    let latestDraft: QuestionDraftState = {
      step: 0,
      picked: {},
      customs: {},
      singleDraft: "",
    };
    function Harness() {
      const [draft, setDraft] = useState<QuestionDraftState>(latestDraft);
      latestDraft = draft;
      return (
        <QuestionStepper
          items={items}
          draft={draft}
          onDraftChange={(patch) => setDraft((prev) => ({ ...prev, ...patch }))}
          submitting={false}
          onSubmit={() => undefined}
          autoAdvanceMs={200}
        />
      );
    }

    render(<Harness />);
    const optA = screen.getByRole("button", { name: "选项 A" });

    // 首次点击选中 A，在 200ms 自动翻页前再次点击 A -> 取消选中置为 [] 且取消自动翻页
    fireEvent.click(optA);
    expect(latestDraft.picked.q1).toEqual(["a"]);
    act(() => {
      vi.advanceTimersByTime(100);
    });
    fireEvent.click(optA);
    expect(latestDraft.picked.q1).toEqual([]);
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(latestDraft.step).toBe(0);

    // useCompositionGuard 同时拦截 compositionend 后 24ms 内的伴随 Enter 与 Escape，超过窗口后正常放行
    const { result } = renderHook(() => useCompositionGuard());
    const makeCompEnd = (timeStamp: number) =>
      ({ timeStamp }) as unknown as React.CompositionEvent<HTMLInputElement>;
    const makeKey = (key: string, timeStamp: number) =>
      ({
        key,
        keyCode: key === "Escape" ? 27 : 13,
        timeStamp,
        nativeEvent: { isComposing: false },
      }) as unknown as React.KeyboardEvent<HTMLInputElement>;

    act(() => {
      result.current.onCompositionStart();
      result.current.onCompositionEnd(makeCompEnd(1000));
    });
    expect(result.current.shouldIgnoreKeyDown(makeKey("Escape", 1012))).toBe(true);
    // 伴随键消费一次后，后续真实 Escape 立即放行以关闭弹层
    expect(result.current.shouldIgnoreKeyDown(makeKey("Escape", 1016))).toBe(false);

    act(() => {
      result.current.onCompositionStart();
      result.current.onCompositionEnd(makeCompEnd(2000));
    });
    expect(result.current.shouldIgnoreKeyDown(makeKey("Escape", 2030))).toBe(false);
  });
});
