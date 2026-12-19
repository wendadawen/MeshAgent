// 第 2 轮纯展示组件回归单测：Portal、焦点陷阱、ARIA 键盘导航、选项去重与表单防重入。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { QuestionCard } from "../src/components/DecisionCards";
import { EditableText } from "../src/components/EditableText";
import { Dialog, Lightbox } from "../src/components/overlays";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { SearchableSelect } from "../src/components/SearchableSelect";
import * as hubActions from "../src/state/hubActions";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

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
          { id: "q1", prompt: "第一题", options: [], multi_select: false },
          { id: "q2", prompt: "第二题", options: [], multi_select: false },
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
});
