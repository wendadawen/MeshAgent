// 第 2 轮纯展示组件回归单测：Portal、焦点陷阱、ARIA 键盘导航、选项去重与表单防重入。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { QuestionCard } from "../src/components/DecisionCards";
import { EditableText } from "../src/components/EditableText";
import { Dialog, Lightbox, Popover } from "../src/components/overlays";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { Select } from "../src/components/Select";
import * as hubActions from "../src/state/hubActions";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { deferred } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("纯展示组件 Portal、焦点陷阱与 ARIA 键盘导航", () => {
  it("Dialog 与 Lightbox 统一 Portal 到 document.body 并约束 Tab 焦点陷阱", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "外层触发器";
    document.body.appendChild(trigger);
    trigger.focus();

    const { container, unmount } = render(
      <Dialog title="测试弹窗" onClose={() => undefined}>
        <button type="button">内部按钮</button>
      </Dialog>,
    );
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    const dlg = document.body.querySelector('[role="dialog"]') as HTMLElement;
    expect(dlg).not.toBeNull();
    expect(dlg.contains(document.activeElement)).toBe(true);

    const innerBtn = screen.getByRole("button", { name: "内部按钮" });
    innerBtn.focus();
    fireEvent.keyDown(document, { key: "Tab" });
    expect(dlg.contains(document.activeElement)).toBe(true);

    unmount();
    expect(document.activeElement).toBe(trigger);

    const lb = render(<Lightbox src="data:image/png;base64,QUFB" onClose={() => undefined} />);
    expect(lb.container.querySelector('[role="dialog"]')).toBeNull();
    const lbEl = document.body.querySelector('[aria-label="图片预览"]') as HTMLElement;
    expect(lbEl).not.toBeNull();
    expect(lbEl.contains(document.activeElement)).toBe(true);
    lb.unmount();
    trigger.remove();
  });

  it("QuestionCard 支持跨平台 altKeyLabel，QuestionStepper 补齐 tabpanel 关联与方向键切换", () => {
    const view = render(
      <QuestionCard
        prompt="选择部署方式"
        options={[{ id: "o1", label: "本地" }]}
        answer={null}
        by="human"
        cancelled={false}
        altKeyLabel="Alt+"
      />,
    );
    const input = screen.getByPlaceholderText("其他回答");
    fireEvent.focus(input);
    expect(view.container.querySelector("kbd")?.textContent).toBe("Alt+1");
    view.unmount();

    const onDraft = vi.fn();
    const draft: QuestionDraftState = { step: 0, picked: {}, customs: {}, singleDraft: "" };
    render(
      <QuestionStepper
        items={[
          {
            id: "q1",
            prompt: "第一题",
            options: [],
            multi_select: false,
            required: false,
            allow_text: true,
          },
          {
            id: "q2",
            prompt: "第二题",
            options: [],
            multi_select: false,
            required: false,
            allow_text: true,
          },
        ]}
        draft={draft}
        onDraftChange={onDraft}
        submitting={false}
        onSubmit={() => undefined}
        altKeyLabel="⌥"
      />,
    );
    const tabs = screen.getAllByRole("tab");
    const panel = screen.getByRole("tabpanel");
    expect(tabs[0]?.getAttribute("aria-controls")).toBe(panel.id);
    fireEvent.keyDown(tabs[0]!, { key: "ArrowRight" });
    expect(onDraft).toHaveBeenCalledWith({ step: 1 });
  });

  it("SearchableSelect 在 Dialog 内按 Tab 归还 triggerRef 焦点再关闭，并关联 ARIA 属性", () => {
    render(
      <Dialog title="配置" onClose={() => undefined}>
        <SearchableSelect
          value="a"
          groups={[
            {
              options: [
                { value: "a", label: "选项甲" },
                { value: "b", label: "选项乙" },
              ],
            },
          ]}
        />
      </Dialog>,
    );
    const trigger = screen.getByRole("button", { name: "选项甲" });
    fireEvent.click(trigger);

    const combo = screen.getByRole("combobox");
    const listbox = screen.getByRole("listbox");
    expect(trigger.getAttribute("aria-controls")).toBe(listbox.id);
    expect(combo.getAttribute("aria-controls")).toBe(listbox.id);
    expect(combo.getAttribute("aria-activedescendant")).toBeTruthy();

    fireEvent.keyDown(combo, { key: "Tab" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("DecisionCards 重名选项按 id 区分且带 aria-pressed；SearchableSelect 禁用收起且 Tab 关闭", () => {
    const onAnswer = vi.fn();
    render(
      <QuestionCard
        items={[
          {
            id: "q1",
            prompt: "选一项",
            multi_select: true,
            required: false,
            allow_text: true,
            options: [
              { id: "a1", label: "同名项" },
              { id: "a2", label: "同名项" },
            ],
          },
        ]}
        answer={null}
        by="human"
        cancelled={false}
        onAnswer={onAnswer}
      />,
    );
    const opts = screen.getAllByRole("button", { name: "同名项" });
    fireEvent.click(opts[0]!);
    expect(opts[0]!.getAttribute("aria-pressed")).toBe("true");
    expect(opts[1]!.getAttribute("aria-pressed")).toBe("false");

    const { rerender } = render(
      <SearchableSelect value="a" groups={[{ options: [{ value: "a", label: "甲" }] }]} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "甲" }));
    expect(document.querySelector("[data-ss-pop]")).not.toBeNull();
    fireEvent.keyDown(screen.getByPlaceholderText("搜索…"), { key: "Tab" });
    expect(document.querySelector("[data-ss-pop]")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "甲" }));
    expect(document.querySelector("[data-ss-pop]")).not.toBeNull();
    rerender(
      <SearchableSelect value="a" disabled groups={[{ options: [{ value: "a", label: "甲" }] }]} />,
    );
    expect(document.querySelector("[data-ss-pop]")).toBeNull();
  });

  it("EditableText 支持 Enter 进入编辑与 cancelTick 取消；AddHubDialog 提交中禁用取消", async () => {
    const onCommit = vi.fn();
    const { rerender } = render(<EditableText value="旧标题" onCommit={onCommit} cancelTick={0} />);
    const trigger = screen.getByRole("button", { name: "旧标题" });
    fireEvent.keyDown(trigger, { key: "Enter" });
    expect(screen.getByDisplayValue("旧标题")).toBeTruthy();
    rerender(<EditableText value="旧标题" onCommit={onCommit} cancelTick={1} />);
    expect(screen.queryByDisplayValue("旧标题")).toBeNull();

    const addGate = deferred<boolean>();
    vi.spyOn(hubActions, "addHub").mockImplementation(() => addGate.promise);
    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-test" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect((screen.getByRole("button", { name: "取消" }) as HTMLButtonElement).disabled).toBe(true);
    await act(async () => {
      addGate.resolve(false);
      await Promise.resolve();
    });
  });

  it("Popover 仅豁免显式 data-ss-pop：普通 listbox 弹层保持 Tab 闭环，Select 与空匹配 SearchableSelect 放行 Tab", () => {
    // (a) 含 role="listbox" 但无 data-ss-pop 的普通 Popover（如 CodeOutlinePopover）：Tab 在弹层内闭环不逃逸。
    const popView = render(
      <Popover placement="below-start">
        <div role="listbox" aria-label="大纲">
          <button type="button" role="option" aria-selected={false}>
            符号一
          </button>
          <button type="button" role="option" aria-selected={false}>
            符号二
          </button>
        </div>
      </Popover>,
    );
    const [sym1, sym2] = screen.getAllByRole("option");
    sym2!.focus();
    const trapEv = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    sym2!.dispatchEvent(trapEv);
    expect(trapEv.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(sym1);
    popView.unmount();

    // (b) Select（带 data-ss-pop）：Tab 正常收起并归还焦点至触发器。
    const selView = render(
      <Select
        title="模式"
        value="a"
        groups={[
          {
            options: [
              { value: "a", label: "甲" },
              { value: "b", label: "乙" },
            ],
          },
        ]}
      />,
    );
    const selTrigger = screen.getByRole("combobox", { name: "模式" });
    fireEvent.click(selTrigger);
    const optA = screen.getByRole("option", { name: "甲" });
    optA.focus();
    fireEvent.keyDown(optA, { key: "Tab" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(selTrigger);
    selView.unmount();

    // (c) Dialog 外的 SearchableSelect 搜索无匹配时，在搜索框按 Tab 不被 Popover 抢先 preventDefault。
    render(
      <SearchableSelect value="a" groups={[{ options: [{ value: "a", label: "选项甲" }] }]} />,
    );
    const ssTrigger = screen.getByRole("button", { name: "选项甲" });
    fireEvent.click(ssTrigger);
    const searchInput = screen.getByRole("combobox");
    fireEvent.change(searchInput, { target: { value: "不存在的关键词" } });
    expect(screen.getByText("无匹配项")).toBeTruthy();
    expect(screen.queryAllByRole("option")).toHaveLength(0);
    searchInput.focus();
    const tabEv = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    act(() => {
      searchInput.dispatchEvent(tabEv);
    });
    expect(tabEv.defaultPrevented).toBe(false);
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(ssTrigger);
  });

  it("空 Select 与粗指针宽屏 SearchableSelect 聚焦 popRef 自管 Tab/Shift+Tab；普通弹层 tabIndex=-1 子容器 Shift+Tab 不逃逸", () => {
    // (a) 空选项 Select 聚焦 popRef 按 Tab 关闭并归焦至触发器。
    const emptySel = render(<Select title="空选择" value="" groups={[{ options: [] }]} />);
    const emptyTrigger = screen.getByRole("combobox", { name: "空选择" });
    fireEvent.click(emptyTrigger);
    const emptyPop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
    emptyPop.focus();
    const emptyTab = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    act(() => {
      emptyPop.dispatchEvent(emptyTab);
    });
    expect(emptyTab.defaultPrevented).toBe(false);
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(emptyTrigger);
    emptySel.unmount();

    // (b) 粗指针宽屏 SearchableSelect 聚焦 popRef 按 Shift+Tab 关闭并归焦至触发器。
    const origMatchMedia = window.matchMedia;
    vi.spyOn(window, "matchMedia").mockImplementation((query: string) => ({
      matches: query.includes("pointer: coarse"),
      media: query,
      onchange: null,
      addListener: () => undefined,
      removeListener: () => undefined,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
      dispatchEvent: () => false,
    }));
    try {
      const coarseSs = render(
        <SearchableSelect
          value="a"
          groups={[{ options: [{ value: "a", label: "宽屏粗指针项" }] }]}
        />,
      );
      const ssTrigger = screen.getByRole("button", { name: "宽屏粗指针项" });
      fireEvent.click(ssTrigger);
      const ssPop = document.querySelector<HTMLElement>("[data-mesh-popover]")!;
      expect(document.activeElement).toBe(ssPop);
      const shiftTab = new KeyboardEvent("keydown", {
        key: "Tab",
        shiftKey: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        ssPop.dispatchEvent(shiftTab);
      });
      expect(shiftTab.defaultPrevented).toBe(false);
      expect(screen.queryByRole("listbox")).toBeNull();
      expect(document.activeElement).toBe(ssTrigger);
      coarseSs.unmount();
    } finally {
      window.matchMedia = origMatchMedia;
    }

    // (c) 普通 Popover 内聚焦 tabIndex=-1 的 listbox 按 Shift+Tab 回绕至最后一项不逃逸。
    const popView = render(
      <Popover placement="below-start">
        <div role="listbox" tabIndex={-1} aria-label="大纲">
          <button type="button" role="option" aria-selected={false}>
            项一
          </button>
          <button type="button" role="option" aria-selected={false}>
            项二
          </button>
        </div>
      </Popover>,
    );
    const listEl = screen.getByRole("listbox", { name: "大纲" });
    const [, opt2] = screen.getAllByRole("option");
    listEl.focus();
    const wrapEv = new KeyboardEvent("keydown", {
      key: "Tab",
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });
    listEl.dispatchEvent(wrapEv);
    expect(wrapEv.defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(opt2);
    popView.unmount();
  });
});
