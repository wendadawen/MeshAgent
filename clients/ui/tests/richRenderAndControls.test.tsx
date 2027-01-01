// 富文本渲染与通用控件回归：diffParser 解析边界、松散列表流式与单树定稿、remarkSafeMath 边界、Popover/Select/SearchableSelect/QuestionStepper 与 IME Escape 守卫。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { createRef, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Markdown } from "../src/components/Markdown";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  splitStreamingBlocks,
  updateStreamingBlocks,
} from "../src/components/markdownBlocks";
import { parseDiffGitHeader, parseUnifiedDiff, unquoteGitPath } from "../src/components/diffParser";
import { useCompositionGuard } from "../src/components/keys";
import { Popover } from "../src/components/overlays";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { normalizeMathDelimiters } from "../src/components/remarkSafeMath";
import { SearchableSelect } from "../src/components/SearchableSelect";
import { Select } from "../src/components/Select";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("富文本渲染与通用交互控件回归", () => {
  it("P1-7: parseUnifiedDiff 处理 CRLF/尾换行/hunk 精确退出、Git C 八进制与空格路径、重命名修改防裂变", () => {
    // 1. CRLF 与末尾换行不产生幽灵 ctx 行与越界 EOF+1 行号，同时保留紧随的 `\ No newline at end of file`
    const crlfDiff = [
      "diff --git a/src/eof.ts b/src/eof.ts",
      "--- a/src/eof.ts\t2026-12-24 08:00:00 +0800",
      "+++ b/src/eof.ts\t2026-12-24 08:00:01 +0800",
      "@@ -1,2 +1,2 @@",
      " const a = 1;",
      "-const b = 2;",
      "+const b = 3;",
      "\\ No newline at end of file",
      "",
    ].join("\r\n");
    const eofBlocks = parseUnifiedDiff(crlfDiff);
    expect(eofBlocks).toHaveLength(1);
    expect(eofBlocks[0]?.path).toBe("src/eof.ts");
    const codeLines = eofBlocks[0]!.lines.filter((l) => l.kind !== "hunk" && l.kind !== "meta");
    expect(codeLines).toHaveLength(3);
    expect(codeLines.map((l) => [l.kind, l.oldLine, l.newLine])).toEqual([
      ["ctx", 1, 1],
      ["del", 2, null],
      ["add", null, 2],
    ]);
    expect(eofBlocks[0]!.lines.at(-1)).toMatchObject({
      kind: "meta",
      text: "\\ No newline at end of file",
    });

    // 2. unquoteGitPath 解码 UTF-8 八进制、转义字符与剥离行尾时间戳；parseDiffGitHeader 支持空格路径与 --cc/--combined
    expect(
      unquoteGitPath('"a/src/\\344\\270\\255\\346\\226\\207\\t\\"v1\\"\\\\end.ts"\t2026'),
    ).toBe('a/src/中文\t"v1"\\end.ts');
    expect(parseDiffGitHeader("diff --git a/dir b/my file.ts b/dir b/my file.ts")).toEqual({
      oldPath: "dir b/my file.ts",
      newPath: "dir b/my file.ts",
    });
    expect(parseDiffGitHeader('diff --cc "src/\\344\\270\\255\\346\\226\\207.ts"')).toEqual({
      oldPath: "src/中文.ts",
      newPath: "src/中文.ts",
    });
    expect(parseDiffGitHeader("diff --combined crates/app/main.rs")).toEqual({
      oldPath: "crates/app/main.rs",
      newPath: "crates/app/main.rs",
    });

    // 3. 重命名伴随修改（diff --git a/old b/new + --- a/old + +++ b/new）不裂变为两张重复卡片
    const renameDiff = [
      "diff --git a/src/old_name.ts b/src/new_name.ts",
      "similarity index 86%",
      "rename from src/old_name.ts",
      "rename to src/new_name.ts",
      "index 1111111..2222222 100644",
      "--- a/src/old_name.ts",
      "+++ b/src/new_name.ts",
      "@@ -1,1 +1,1 @@",
      "-export const oldVal = 1;",
      "+export const newVal = 2;",
      "",
    ].join("\n");
    const renameBlocks = parseUnifiedDiff(renameDiff);
    expect(renameBlocks).toHaveLength(1);
    expect(renameBlocks[0]).toMatchObject({
      path: "src/new_name.ts",
      added: 1,
      removed: 1,
      hasFileHeader: true,
    });

    // 无 diff --git 头的拼接多文件 patch 仍正确切分为独立文件块
    const concatNoGit = [
      "--- a/one.ts",
      "+++ b/one.ts",
      "@@ -1 +1 @@",
      "-a",
      "+b",
      "--- a/two.ts",
      "+++ b/two.ts",
      "@@ -1 +1 @@",
      "-c",
      "+d",
      "",
    ].join("\n");
    expect(parseUnifiedDiff(concatNoGit).map((b) => b.path)).toEqual(["one.ts", "two.ts"]);
  });

  it("P1-8: markdownBlocks 与 Markdown 流式保护松散列表/缩进续段，且无 Mermaid 时结束流式收敛单树定稿", () => {
    const looseDoc = [
      `${"前导说明文字用于越过流式 320 字符分块阈值。".repeat(20)}`,
      "",
      "1. 第一步说明",
      "",
      "   两空格后的缩进续段",
      "",
      "    四空格续段也不得在流式期误劈成顶层代码块",
      "",
      "2. 第二步说明",
      "",
      "结尾普通段落。",
    ].join("\n");

    // 松散列表/缩进续段已由 splitStreamingBlocks 保持单块，不触发跨块引用定义误判；仅真实引用/脚注定义返回 true。
    expect(hasCrossBlockDefinitions(looseDoc)).toBe(false);
    expect(hasCrossBlockDefinitions("参见 [ref]\n\n[ref]: https://example.com")).toBe(true);
    expect(
      hasCrossBlockDefinitions("普通首段\n\n```ts\n  const x = 1;\n\n  const y = 2;\n```"),
    ).toBe(false);

    const fullSplit = splitStreamingBlocks(looseDoc);
    expect(fullSplit).toHaveLength(3);
    expect(fullSplit[1]).toContain("1. 第一步说明");
    expect(fullSplit[1]).toContain("四空格续段");
    expect(fullSplit[1]).toContain("2. 第二步说明");

    const cache = createStreamingBlockCache();
    for (let len = 1; len <= looseDoc.length; len += 1) {
      updateStreamingBlocks(cache, looseDoc.slice(0, len));
    }
    expect(cache.blocks).toEqual(fullSplit.map((b) => normalizeMathDelimiters(b)));

    // 流式期间与流式结束后均保持单个 <ol> 且原地保留 sticky 块不整棵卸载重挂，定稿 DOM 结构与直接挂载一致
    const streamed = render(<Markdown text={looseDoc} streaming />);
    const olBeforeFinish = streamed.container.querySelector("ol");
    expect(streamed.container.querySelectorAll("ol")).toHaveLength(1);
    expect(streamed.container.querySelectorAll("ol > li")).toHaveLength(2);

    streamed.rerender(<Markdown text={looseDoc} streaming={false} />);
    expect(streamed.container.querySelector("ol")).toBe(olBeforeFinish);
    const normalizeHtml = (html: string) => html.replace(/>\s+</g, "><");
    const streamedHtml = normalizeHtml(streamed.container.innerHTML);
    streamed.unmount();
    const fresh = render(<Markdown text={looseDoc} />);
    expect(normalizeHtml(fresh.container.innerHTML)).toBe(streamedHtml);
  });

  it("P1-9: remarkSafeMath 跳过闭合 $$ 区间、校验偶反斜杠排除 \\\\[6pt]，并过滤行内数字引用与裸中文 \\[...\\]", async () => {
    const md = [
      "$$",
      "a = 1 \\\\[6pt]",
      "b = 2",
      "$$",
      "",
      "散文中的换行记号 \\\\[6pt] 与转义括号 \\\\(不是公式\\\\) 绝不跨段吞噬后文 arr\\] 或 end\\)。",
      "",
      "参见文献 \\[1\\]、\\[2, 3\\] 及参数 \\[仅限测试环境说明\\]，满足行内公式 \\[E = mc^2\\] 与偶反斜杠 \\\\\\[x + y = 1\\]。",
    ].join("\n");

    const { container } = render(<Markdown text={md} />);
    await waitFor(() => expect(container.querySelectorAll(".katex-display")).toHaveLength(3));
    expect(container.querySelector(".katex-error")).toBeNull();
    const text = container.textContent ?? "";
    expect(text).toContain("散文中的换行记号");
    expect(text).toContain("参见文献 [1]、[2, 3] 及参数 [仅限测试环境说明]");
  });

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
