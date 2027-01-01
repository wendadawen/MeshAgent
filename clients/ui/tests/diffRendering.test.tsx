import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiffFileSection, DiffRow, isLineSelected } from "../src/components/DiffFileSection";
import { parseUnifiedDiff } from "../src/components/diffParser";
import { DiffLines } from "../src/components/DiffLines";
import { computeLineIndents, detectIndentStep } from "../src/components/syntaxEnhance";
import {
  collectSplitSearchMatches,
  collectUnifiedSearchMatches,
  MAX_DIFF_SEARCH_MATCHES,
} from "../src/components/diffContext";
import { InlineSearchBar } from "../src/components/InlineSearchBar";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});
describe("Diff 解析、选行、虚拟化与 CRLF 缩进参考线回归", () => {
  it("CRLF 缩进参考线", () => {
    const crlfLines = ["function f() {\r", "  \r", "    run();\r", "\r", "    done();\r", "}\r"];
    expect(detectIndentStep(crlfLines, "typescript")).toBe(4);
    expect(Array.from(computeLineIndents(crlfLines, 4))).toEqual([0, 0, 1, 1, 1, 0]);
  });
  it("DiffFileSection 区分 old/new 侧选行、DiffRow 支持删除行批注、DiffLines 跨阈值折叠保持单容器", () => {
    const diff = [
      "diff --git a/src/demo.ts b/src/demo.ts",
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -10,1 +10,1 @@",
      "-const oldVal = 1;",
      "+const newVal = 2;",
    ].join("\n");
    const block = parseUnifiedDiff(diff)[0]!;
    const delLine = block.lines.find((l) => l.kind === "del")!;
    const addLine = block.lines.find((l) => l.kind === "add")!;

    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(false);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", delLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(true);
    expect(
      isLineSelected("src/demo.ts", addLine, {
        filePath: "src/demo.ts",
        startLine: 10,
        endLine: 10,
        side: "old",
      }),
    ).toBe(false);

    const onLineClick = vi.fn();
    const secView = render(
      <DiffFileSection
        block={block}
        collapsed={false}
        showHeader={false}
        selectable
        selectedRange={{ filePath: "src/demo.ts", startLine: 10, endLine: 10 }}
        onToggle={() => {}}
        onLineClick={onLineClick}
      />,
    );
    expect(secView.container.querySelectorAll('[data-selected="true"]')).toHaveLength(1);
    const selectBtns = screen.getAllByRole("button", { name: "选择第 10 行" });
    expect(selectBtns).toHaveLength(1);
    fireEvent.click(selectBtns[0]!);
    expect(onLineClick).toHaveBeenCalledWith(
      expect.objectContaining({ line: 10, newLine: 10, oldLine: null }),
    );
    secView.unmount();

    const onDelClick = vi.fn();
    const rowView = render(
      <DiffRow
        filePath="old.ts"
        line={{ kind: "del", oldLine: 7, newLine: null, text: "-removed", targetLine: null }}
        selectable
        selected={false}
        onLineClick={onDelClick}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "选择已删除第 7 行" }));
    expect(onDelClick).toHaveBeenCalledWith(
      expect.objectContaining({ filePath: "old.ts", line: 7, oldLine: 7, newLine: null }),
    );
    rowView.unmount();

    const makeBlock = (name: string, n: number) =>
      [
        `diff --git a/${name} b/${name}`,
        `--- a/${name}`,
        `+++ b/${name}`,
        `@@ -1,1 +1,${n} @@`,
        ...Array.from({ length: n }, (_, i) => `+${name}-line-${i}`),
      ].join("\n");
    const { container } = render(
      <DiffLines diff={`${makeBlock("a.ts", 130)}\n${makeBlock("b.ts", 130)}`} />,
    );
    const pre = container.querySelector("pre") as HTMLElement;
    expect(pre.style.getPropertyValue("--diff-header-h")).toBe("32px");
    expect(pre.querySelectorAll("section")).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: "a.ts" }));
    expect(pre.querySelectorAll("section")).toHaveLength(1);
    expect(pre.querySelector('[data-diff-file="a.ts"]')).not.toBeNull();
    expect(pre.querySelector('[data-diff-file="b.ts"]')).not.toBeNull();
  });
  it("Diff 搜索上限 5,000 + UI 截断提示；split 非换行大文件分批挂载", () => {
    const line = {
      kind: "add" as const,
      oldLine: null,
      newLine: 1,
      text: `+${"a".repeat(6_000)}`,
      targetLine: 1,
    };
    const unifiedHits = collectUnifiedSearchMatches([{ rowKey: "r0", line }], "a");
    expect(unifiedHits).toHaveLength(MAX_DIFF_SEARCH_MATCHES);

    const splitHits = collectSplitSearchMatches(
      [
        [
          {
            kind: "pair",
            key: "p0",
            left: null,
            right: line,
            leftIdx: null,
            rightIdx: 0,
            wordDiff: null,
          },
        ],
      ],
      "a",
    );
    expect(splitHits).toHaveLength(MAX_DIFF_SEARCH_MATCHES);

    render(
      <InlineSearchBar
        floating
        preserveSpaces
        query="a"
        total={MAX_DIFF_SEARCH_MATCHES}
        truncated
        activeIndex={0}
        placeholder="查找 Diff…"
        inputAriaLabel="在 Diff 内查找"
        barAriaLabel="Diff 内搜索"
        onChange={vi.fn()}
        onPrev={vi.fn()}
        onNext={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.getByText(`1 / ${MAX_DIFF_SEARCH_MATCHES}+`)).toBeTruthy();
    cleanup();

    const bigDiff = [
      "diff --git a/big.ts b/big.ts",
      "--- a/big.ts",
      "+++ b/big.ts",
      "@@ -1,500 +1,500 @@",
      ...Array.from({ length: 500 }, (_, i) => `+const v${i} = ${i};`),
    ].join("\n");
    const { container } = render(<DiffLines diff={bigDiff} variant="pane" layout="split" />);
    const renderedAdds = container.querySelectorAll('[data-diff-kind="add"]').length;
    expect(renderedAdds).toBeGreaterThan(0);
    expect(renderedAdds).toBeLessThanOrEqual(200);
  });
});
