import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DecisionCommandPreview, hasDangerToken } from "../src/components/DecisionCommandPreview";
import { DiffRow } from "../src/components/DiffFileSection";
import { parseDiffGitHeader, parseUnifiedDiff } from "../src/components/diffParser";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("QuestionStepper 快捷键与安全校验 (S2-102 #2 / V50-615 / V50-663 / V50-669 / V50-976)", () => {
  const emptyDraft: QuestionDraftState = {
    step: 0,
    picked: {},
    customs: {},
    singleDraft: "",
  };

  it("聚焦侧栏 aside 按钮时按数字键 1 不误选提交", () => {
    const onSubmit = vi.fn();
    render(
      <div>
        <aside>
          <button type="button">侧栏会话</button>
        </aside>
        <QuestionStepper
          items={[
            {
              id: "q1",
              prompt: "请选择",
              multi_select: false,
              options: [{ id: "o1", label: "选项A" }],
            },
          ]}
          draft={emptyDraft}
          onDraftChange={() => {}}
          submitting={false}
          instantSingle
          onSubmit={onSubmit}
        />
      </div>,
    );
    const sideBtn = screen.getByRole("button", { name: "侧栏会话" });
    sideBtn.focus();
    fireEvent.keyDown(sideBtn, { key: "1" });
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("自定义输入框内 AltGr+1 与长按 repeat 被忽略，纯空白选项不可提交", () => {
    const onSubmit = vi.fn();
    const onDraftChange = vi.fn();
    render(
      <QuestionStepper
        items={[
          {
            id: "q1",
            prompt: "请选择",
            multi_select: false,
            options: [
              { id: "o1", label: "   " },
              { id: "o2", label: "有效项" },
            ],
          },
        ]}
        draft={emptyDraft}
        onDraftChange={onDraftChange}
        submitting={false}
        instantSingle
        onSubmit={onSubmit}
      />,
    );
    const input = screen.getByPlaceholderText("其他回答");
    input.focus();
    fireEvent.keyDown(input, { key: "2", ctrlKey: true, altKey: true });
    expect(onSubmit).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "2", repeat: true });
    expect(onSubmit).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "1" });
    expect(onSubmit).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "2" });
    expect(onSubmit).toHaveBeenCalledWith("有效项");
  });

  it("多题 Alt+1 在输入框内不触发自动翻页且重复 item.id 不报错", () => {
    vi.useFakeTimers();
    const onDraftChange = vi.fn();
    const { container } = render(
      <QuestionStepper
        items={[
          {
            id: "dup",
            prompt: "第一题",
            multi_select: false,
            options: [{ id: "o1", label: "甲" }],
          },
          {
            id: "dup",
            prompt: "第二题",
            multi_select: false,
            options: [{ id: "o1", label: "乙" }],
          },
        ]}
        draft={emptyDraft}
        onDraftChange={onDraftChange}
        submitting={false}
        onSubmit={() => {}}
      />,
    );
    const input = container.querySelector("input")!;
    input.focus();
    fireEvent.keyDown(input, { key: "1", altKey: true, code: "Digit1" });
    vi.advanceTimersByTime(500);
    expect(onDraftChange).toHaveBeenCalledWith({ picked: { dup: ["o1"] } });
    expect(onDraftChange).not.toHaveBeenCalledWith({ step: 1 });
    vi.useRealTimers();
  });
});

describe("DecisionCommandPreview 不可见字符与高危检测 (V50-274 / V50-278 / V50-318 / V50-975)", () => {
  it("检测 U+061C ALM 并保留合法 Emoji ZWJ 家庭字符", () => {
    const { container, rerender } = render(<DecisionCommandPreview command={"echo \u061Cevil"} />);
    expect(container.textContent).toContain("含不可见或控制字符");
    expect(container.textContent).toContain("BIDI U+061C");

    rerender(<DecisionCommandPreview command={"echo 👨‍👩‍👧‍👦"} />);
    expect(container.textContent).not.toContain("含不可见或控制字符");
    expect(container.textContent).toContain("👨‍👩‍👧‍👦");
  });

  it("识别续行 rm、git push -f 与 bash -c 高危命令", () => {
    expect(hasDangerToken("rm \\\n-rf /tmp/x")).toBe(true);
    expect(hasDangerToken("git push -f origin main")).toBe(true);
    expect(hasDangerToken("bash -c 'echo hi'")).toBe(true);
  });
});

describe("diffParser 与 DiffFileSection (V50-197 / V50-221 / V50-348 / V50-352 / V50-439)", () => {
  it("重复 b/ 路径解析为线性时间，裸 \\r 与 GIT binary patch 不破坏块结构", () => {
    const huge = `diff --git ${"a/x b/".repeat(400)}end`;
    const t0 = performance.now();
    const parsed = parseDiffGitHeader(huge);
    expect(performance.now() - t0).toBeLessThan(100);
    expect(parsed).not.toBeNull();

    const crDiff =
      "diff --git a/a.ts b/a.ts\r--- a/a.ts\r+++ b/a.ts\r@@ -1,1 +1,1 @@\r-old\r+new1\r";
    const blocks = parseUnifiedDiff(crDiff);
    expect(blocks).toHaveLength(1);
    expect(blocks[0]!.added).toBe(1);
    expect(blocks[0]!.removed).toBe(1);

    const binDiff = [
      "diff --git a/img.png b/img.png",
      "GIT binary patch",
      "--- a/fake",
      "+++ b/fake",
      "literal 0",
    ].join("\n");
    expect(parseUnifiedDiff(binDiff)).toHaveLength(1);
  });

  it("合并 diff 的 +-mixed 行正确递进 newLine，截断 hunk 后新 hunk 头仍正常解析", () => {
    const combined = ["diff --cc file.ts", "@@@ -1,2 -1,2 +1,2 @@@", " ctx", "+-mixed"].join("\n");
    const blocks = parseUnifiedDiff(combined);
    const mixed = blocks[0]!.lines.find((l) => l.text === "+-mixed");
    expect(mixed?.newLine).toBe(2);

    const shortHunk = [
      "diff --git a/a.txt b/a.txt",
      "--- a/a.txt",
      "+++ b/a.txt",
      "@@ -10,3 +20,3 @@",
      " line1",
      "@@ -1,1 +1,1 @@",
      " line3",
    ].join("\n");
    const b2 = parseUnifiedDiff(shortHunk)[0]!;
    expect(b2.lines.find((l) => l.text === " line3")?.newLine).toBe(1);
  });

  it("已删除行支持点击选中批注", () => {
    const onLineClick = vi.fn();
    render(
      <DiffRow
        filePath="old.ts"
        line={{ kind: "del", oldLine: 7, newLine: null, text: "-removed", targetLine: null }}
        selectable
        selected={false}
        onLineClick={onLineClick}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "选择已删除第 7 行" }));
    expect(onLineClick).toHaveBeenCalledWith(
      expect.objectContaining({ filePath: "old.ts", line: 7, oldLine: 7, newLine: null }),
    );
  });
});
