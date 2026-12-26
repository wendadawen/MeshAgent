// 决策卡片、ToolCard、ContextChart、基础控件、虚拟窗口与异步锁专项回归测试。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  within,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useKeyedLock, useSubmitLock } from "../src/components/asyncHooks";
import { ContextChart } from "../src/components/ContextChart";
import { ProgressBar, Segmented } from "../src/components/controls";
import { ApprovalCard, QuestionCard } from "../src/components/DecisionCards";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { ToolCard, ToolGroup } from "../src/components/ToolCard";
import { useVirtualWindow } from "../src/components/useVirtualWindow";
import type { ContextSample, QuestionItem } from "../src/protocol";

function hasLoneSurrogate(text: string): boolean {
  for (let i = 0; i < text.length; i += 1) {
    const code = text.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = text.charCodeAt(i + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return true;
      i += 1;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return true;
    }
  }
  return false;
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("QuestionStepper / DecisionCards / ToolCard 回归", () => {
  const twoQuestions: QuestionItem[] = [
    {
      id: "q1",
      prompt: "第一题",
      multi_select: false,
      options: [
        { id: "a", label: "甲" },
        { id: "b", label: "乙" },
      ],
    },
    {
      id: "q2",
      prompt: "第二题",
      multi_select: true,
      options: [
        { id: "c", label: "丙" },
        { id: "d", label: "丁" },
      ],
    },
  ];

  it("BUG-035/837: 聚焦补充说明或外部切换新题组时取消单选 200ms 自动翻页定时器", () => {
    vi.useFakeTimers();
    const onDraftChange = vi.fn();
    const draft: QuestionDraftState = { step: 0, picked: {}, customs: {}, singleDraft: "" };
    const view = render(
      <QuestionStepper
        items={twoQuestions}
        draft={draft}
        onDraftChange={onDraftChange}
        submitting={false}
        onSubmit={() => undefined}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "甲" }));
    fireEvent.focus(screen.getByPlaceholderText("补充说明"));
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(onDraftChange).not.toHaveBeenCalledWith({ step: 1 });

    onDraftChange.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "乙" }));
    view.rerender(
      <QuestionStepper
        items={[
          { ...twoQuestions[0]!, id: "new-q1", prompt: "新第一题" },
          { ...twoQuestions[1]!, id: "new-q2", prompt: "新第二题" },
        ]}
        draft={{ step: 0, picked: {}, customs: {}, singleDraft: "" }}
        onDraftChange={onDraftChange}
        submitting={false}
        onSubmit={() => undefined}
      />,
    );
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(onDraftChange).not.toHaveBeenCalledWith({ step: 1 });
  });

  it("BUG-295/412/838: 非数组 picked 防白屏；step=NaN 钳位；提交中禁圆点；多选连按 1/2 不丢失", () => {
    const polluted = JSON.parse(
      '{"step": null, "picked": {"q2": "bad"}, "customs": {}, "singleDraft": ""}',
    );
    polluted.step = Number.NaN;
    const onDraftChange = vi.fn();
    const view = render(
      <QuestionStepper
        items={twoQuestions}
        draft={polluted as QuestionDraftState}
        onDraftChange={onDraftChange}
        submitting
        onSubmit={() => undefined}
      />,
    );
    expect(screen.getByText("第一题")).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>("tab", { name: "第 2 题" }).disabled).toBe(true);

    onDraftChange.mockClear();
    view.rerender(
      <QuestionStepper
        items={twoQuestions}
        draft={{ step: 1, picked: {}, customs: {}, singleDraft: "" }}
        onDraftChange={onDraftChange}
        submitting={false}
        onSubmit={() => undefined}
      />,
    );
    fireEvent.keyDown(window, { key: "1" });
    fireEvent.keyDown(window, { key: "2" });
    expect(onDraftChange).toHaveBeenLastCalledWith({ picked: { q2: ["c", "d"] } });
  });

  it("BUG-326/839/886: 审批卡支持 disabled、切换请求重置拒绝框、Esc 关拒绝框回焦触发按钮", () => {
    const view = render(
      <ApprovalCard
        tool="bash"
        command="rm -rf /tmp/a"
        reason={null}
        decision={null}
        by="human"
        cancelled={false}
        disabled
      />,
    );
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "允许执行" }).disabled).toBe(true);

    view.rerender(
      <ApprovalCard
        tool="bash"
        command="rm -rf /tmp/a"
        reason={null}
        decision={null}
        by="human"
        cancelled={false}
      />,
    );
    const toggle = screen.getByRole("button", { name: "拒绝并说明" });
    fireEvent.click(toggle);
    const denyInput = screen.getByLabelText("拒绝原因");
    fireEvent.change(denyInput, { target: { value: "太危险" } });
    fireEvent.keyDown(denyInput, { key: "Escape" });
    expect(document.activeElement).toBe(toggle);

    fireEvent.click(toggle);
    fireEvent.change(screen.getByLabelText("拒绝原因"), { target: { value: "旧原因" } });
    view.rerender(
      <ApprovalCard
        tool="bash"
        command="echo new"
        reason={null}
        decision={null}
        by="human"
        cancelled={false}
      />,
    );
    expect(screen.queryByLabelText("拒绝原因")).toBeNull();
  });

  it("BUG-839: 非受控 QuestionCard 切换新请求重置 localDraft", () => {
    const view = render(
      <QuestionCard prompt="旧问题" answer={null} by="human" cancelled={false} />,
    );
    const input = screen.getByPlaceholderText<HTMLInputElement>("其他回答");
    fireEvent.change(input, { target: { value: "旧草稿" } });
    expect(input.value).toBe("旧草稿");

    view.rerender(<QuestionCard prompt="新问题" answer={null} by="human" cancelled={false} />);
    expect(screen.getByPlaceholderText<HTMLInputElement>("其他回答").value).toBe("");
  });

  it("BUG-026/128/192/258/783: ToolCard/ToolGroup forceOpen 收起不锁死、放开搜索截断、不劈断代理对且卸载取消 rAF", () => {
    const longEmoji = `${"😀".repeat(1200)}尾部命中关键词`;
    const view = render(
      <ToolCard
        name="bash"
        input={JSON.stringify({ command: `echo ${"🚀".repeat(1005)}` })}
        output={longEmoji}
        ok
        duration="1s"
        forceOpen
        searchHit
      />,
    );
    expect(screen.getByText(/尾部命中关键词/)).toBeTruthy();
    expect(hasLoneSurrogate(view.container.textContent ?? "")).toBe(false);

    fireEvent.click(screen.getByRole("button", { expanded: true }));
    expect(screen.queryByText(/尾部命中关键词/)).toBeNull();
    view.rerender(
      <ToolCard
        name="bash"
        input={JSON.stringify({ command: "echo ok" })}
        output={longEmoji}
        ok
        duration="1s"
        forceOpen={false}
        searchHit={false}
      />,
    );
    expect(screen.getByRole("button").getAttribute("aria-expanded")).toBe("false");
    view.unmount();

    const cancelSpy = vi.spyOn(window, "cancelAnimationFrame");
    vi.spyOn(window, "requestAnimationFrame").mockReturnValue(42);
    const groupView = render(
      <ToolGroup
        items={[
          {
            id: "t1",
            name: "bash",
            input: '{"command":"ls"}',
            output: "a",
            ok: true,
            duration: null,
          },
          {
            id: "t2",
            name: "bash",
            input: '{"command":"pwd"}',
            output: "b",
            ok: true,
            duration: null,
          },
        ]}
        totalDuration={null}
        live={false}
        activeSearchPartId="t1"
      />,
    );
    fireEvent.click(within(groupView.container).getAllByRole("button")[1]!);
    groupView.unmount();
    expect(cancelSpy).toHaveBeenCalledWith(42);
  });
});

describe("ContextChart / controls / useVirtualWindow / asyncHooks 回归", () => {
  it("BUG-410/496/879: ContextChart 处理 NaN/Infinity/负数/peak=0/999500/非法时间戳", () => {
    const pts: ContextSample[] = [
      { seq: 1, ts: Number.NaN, used: -50, limit: 0 },
      { seq: 2, ts: 1_700_000_000_000, used: 999_500, limit: 0 },
    ];
    const { container } = render(
      <ContextChart
        points={pts}
        peak={0}
        compactions={Number.NaN}
        limit={1_000_000}
        autoCompactThreshold={800_000}
      />,
    );
    expect(container.textContent).not.toContain("NaN");
    expect(container.textContent).not.toContain("1000k");
    expect(container.textContent).not.toContain("Invalid Date");
    expect(container.textContent).toContain("1.0M");
    expect(container.textContent).toContain("100%");
    for (const el of container.querySelectorAll("circle, line, path, rect")) {
      for (const attr of ["cx", "cy", "x", "y", "x1", "x2", "y1", "y2", "d"]) {
        const val = el.getAttribute(attr);
        if (val) expect(val).not.toContain("NaN");
      }
    }
  });

  it("BUG-411/884: ProgressBar NaN 归零；Segmented 支持 roving tabIndex 与方向键切换", () => {
    const { container } = render(<ProgressBar percent={Number.NaN} variant="thin" warnAt={80} />);
    expect(container.querySelectorAll("rect")[1]!.getAttribute("width")).toBe("0");

    const onChange = vi.fn();
    render(
      <Segmented
        value="a"
        options={[
          ["a", "甲"],
          ["b", "乙"],
          ["c", "丙"],
        ]}
        onChange={onChange}
      />,
    );
    const radios = screen.getAllByRole("radio");
    expect(radios[0]!.tabIndex).toBe(0);
    expect(radios[1]!.tabIndex).toBe(-1);
    radios[0]!.focus();
    fireEvent.keyDown(radios[0]!, { key: "ArrowRight" });
    expect(onChange).toHaveBeenCalledWith("b");
    expect(document.activeElement).toBe(radios[1]);
  });

  it("BUG-219/830/831/832/833: useVirtualWindow 守卫 rowHeight=0/NaN、count 缩减钳位、初始 count=0 与退出虚拟化清零 spacer", () => {
    const scroller = document.createElement("div");
    Object.defineProperty(scroller, "clientHeight", { value: 200, configurable: true });
    scroller.scrollTop = 5000;
    document.body.appendChild(scroller);

    const rBad = renderHook(() =>
      useVirtualWindow({
        count: 100,
        rowHeight: 0,
        threshold: 20,
        overscan: 2,
        resolveScroller: () => scroller,
      }),
    );
    expect(rBad.result.current.virtualized).toBe(false);
    expect(Number.isFinite(rBad.result.current.topPx)).toBe(true);

    const rShrink = renderHook(
      ({ count }) =>
        useVirtualWindow({
          count,
          rowHeight: 20,
          threshold: 20,
          overscan: 2,
          resolveScroller: () => scroller,
        }),
      { initialProps: { count: 300 } },
    );
    rShrink.rerender({ count: 150 });
    expect(rShrink.result.current.end - rShrink.result.current.start).toBeGreaterThan(5);

    const rGrow = renderHook(
      ({ count }) =>
        useVirtualWindow({
          count,
          rowHeight: 20,
          threshold: 20,
          overscan: 2,
          resolveScroller: () => null,
        }),
      { initialProps: { count: 0 } },
    );
    rGrow.rerender({ count: 80 });
    expect(rGrow.result.current.end).toBeGreaterThan(5);

    function SpacerHarness({ count }: { count: number }) {
      const vw = useVirtualWindow({
        count,
        rowHeight: 20,
        threshold: 20,
        overscan: 2,
        resolveScroller: () => scroller,
      });
      return (
        <div>
          <div ref={vw.topSpacerRef} data-testid="top-sp" />
          <div ref={vw.bottomSpacerRef} data-testid="bot-sp" />
        </div>
      );
    }
    const sv = render(<SpacerHarness count={100} />);
    sv.rerender(<SpacerHarness count={5} />);
    expect(sv.getByTestId("top-sp").style.height).toBe("0px");
    expect(sv.getByTestId("bot-sp").style.height).toBe("0px");
    scroller.remove();
  });

  it("BUG-956: useSubmitLock 与 useKeyedLock 卸载或 reset 后不调用 onError", async () => {
    const onSubmitErr = vi.fn();
    let rejectSubmit!: (err: Error) => void;
    const subHook = renderHook(() => useSubmitLock(onSubmitErr));
    act(() => {
      subHook.result.current.run(
        () =>
          new Promise((_, rej) => {
            rejectSubmit = rej;
          }),
      );
    });
    subHook.unmount();
    await act(async () => {
      rejectSubmit(new Error("late"));
      await Promise.resolve();
    });
    expect(onSubmitErr).not.toHaveBeenCalled();

    const onKeyErr = vi.fn();
    let rejectKey!: (err: Error) => void;
    const keyHook = renderHook(() => useKeyedLock(onKeyErr));
    act(() => {
      keyHook.result.current.run(
        "k1",
        () =>
          new Promise((_, rej) => {
            rejectKey = rej;
          }),
      );
    });
    act(() => {
      keyHook.result.current.reset();
    });
    await act(async () => {
      rejectKey(new Error("stale"));
      await Promise.resolve();
    });
    expect(onKeyErr).not.toHaveBeenCalled();
  });
});
