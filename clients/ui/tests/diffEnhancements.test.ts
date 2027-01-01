// Diff 增强引擎单元测试：词级差异、前缀剥离、语法高亮与 <mark> 无损叠加、Side-by-Side 配对与组件行为。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import { getCachedSyntaxNodes, highlightDiffLine } from "../src/components/diffHighlight";
import { DiffLines } from "../src/components/DiffLines";
import { parseDiffGitHeader, parseUnifiedDiff } from "../src/components/diffParser";
import {
  buildBlockDiffModel,
  computeWordDiff,
  splitDiffLinePrefix,
} from "../src/components/diffWord";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function joinSegments(segs: readonly { text: string }[]): string {
  return segs.map((s) => s.text).join("");
}

function changedTexts(segs: readonly { text: string; changed: boolean }[]): string[] {
  return segs.filter((s) => s.changed).map((s) => s.text);
}

describe("parseDiffGitHeader 线性扫描与引号路径解析", () => {
  it('50KB 对抗性重复 ` "` 长行保持确定性线性结果，且正确解析带引号/转义/空格路径', () => {
    const evil = `diff --git a/${' "'.repeat(25_000)}b"`;
    const parsedEvil = parseDiffGitHeader(evil);
    expect(parsedEvil?.newPath).toBe("b");

    // 即使行中存在未转义引号截断，也不得回溯错配更早的 ` "`（仅由后续 unquoteGitPath 截断首段引号）。
    expect(parseDiffGitHeader('diff --git a/x "mid"end"')).toEqual({
      oldPath: "x",
      newPath: "mid",
    });

    const evilEscaped = `diff --git a/${' "'.repeat(25_000)}b\\"`;
    const parsedEsc = parseDiffGitHeader(evilEscaped);
    expect(parsedEsc).toEqual({ oldPath: "", newPath: " " });

    expect(parseDiffGitHeader('diff --git a/src/my file.ts "b/src/新 文件.ts"')).toEqual({
      oldPath: "src/my file.ts",
      newPath: "src/新 文件.ts",
    });
    expect(parseDiffGitHeader('diff --git a/x "b/foo\\"bar"')).toEqual({
      oldPath: "x",
      newPath: 'foo"bar',
    });
    expect(parseDiffGitHeader('diff --git a/x "b/foo\\\\"')).toEqual({
      oldPath: "x",
      newPath: "foo\\",
    });
    expect(parseDiffGitHeader('diff --git "a/dir 1/old.ts" "b/dir 2/new.ts"')).toEqual({
      oldPath: "dir 1/old.ts",
      newPath: "dir 2/new.ts",
    });
  });
});

describe("splitDiffLinePrefix 前缀无损剥离", () => {
  it("仅剥离单字符 diff 行首标记，不误吞代码自身 ++/--/缩进", () => {
    expect(
      splitDiffLinePrefix({ kind: "add", oldLine: null, newLine: 1, text: "+++i;", targetLine: 1 }),
    ).toEqual({ prefix: "+", content: "++i;" });
    expect(
      splitDiffLinePrefix({
        kind: "del",
        oldLine: 1,
        newLine: null,
        text: "--j;",
        targetLine: null,
      }),
    ).toEqual({ prefix: "-", content: "-j;" });
    expect(
      splitDiffLinePrefix({
        kind: "ctx",
        oldLine: 2,
        newLine: 2,
        text: "   code()",
        targetLine: 2,
      }),
    ).toEqual({ prefix: " ", content: "  code()" });
    expect(
      splitDiffLinePrefix({
        kind: "hunk",
        oldLine: null,
        newLine: null,
        text: "@@ -1 +1 @@",
        targetLine: null,
      }),
    ).toEqual({ prefix: "", content: "@@ -1 +1 @@" });
  });
});

describe("computeWordDiff 词级差异与安全降级", () => {
  it("精准定位中间变更并保持前后缀完整与拼接无损", () => {
    const oldLine = "const count = fetchItems(userId, limit);";
    const newLine = "const total = fetchItems(accountId, limit);";
    const res = computeWordDiff(oldLine, newLine);
    expect(res).not.toBeNull();
    expect(joinSegments(res!.oldSegments)).toBe(oldLine);
    expect(joinSegments(res!.newSegments)).toBe(newLine);
    expect(changedTexts(res!.oldSegments)).toEqual(["count", "userId"]);
    expect(changedTexts(res!.newSegments)).toEqual(["total", "accountId"]);
  });

  it("按符号与中文词边界切分", () => {
    const oldLine = 'const label = "旧标题"; return cfg.name;';
    const newLine = 'const label = "新标题"; return cfg?.name;';
    const res = computeWordDiff(oldLine, newLine);
    expect(res).not.toBeNull();
    expect(joinSegments(res!.oldSegments)).toBe(oldLine);
    expect(joinSegments(res!.newSegments)).toBe(newLine);
    expect(changedTexts(res!.oldSegments)).toEqual(["旧标题"]);
    expect(changedTexts(res!.newSegments)).toEqual(["新标题", "?"]);
  });

  it("相同行、超长行与低相似度行安全退回 null", () => {
    expect(computeWordDiff("same()", "same()")).toBeNull();

    const longA = `const a = "${"x".repeat(501)}";`;
    const longB = `const b = "${"x".repeat(501)}";`;
    expect(computeWordDiff(longA, longB)).toBeNull();

    expect(computeWordDiff("alpha();", "completelyDifferentFunctionCall(1, 2, 3);")).toBeNull();

    // 仅共享前导缩进的无关代码也应退回整行，避免碎块高亮
    expect(
      computeWordDiff("        alpha();", "        omega_unrelated_long_call(arg1, arg2);"),
    ).toBeNull();
  });
});

describe("highlightDiffLine 语法高亮与词级 <mark> 无损叠加", () => {
  it("同时保留 hljs-*/syn-* 语法色类与 <mark> 词级标记，字符无丢失无乱序", () => {
    const oldLine = "const count = getUser(id);";
    const newLine = "const total = getAccount(id);";
    const pair = computeWordDiff(oldLine, newLine)!;
    const node = highlightDiffLine("src/app.ts", newLine, pair.newSegments, "wordAdd", "t");
    const html = renderToStaticMarkup(createElement("code", null, node));

    expect(html).toContain("hljs-keyword");
    expect(html).toContain('class="wordAdd"');
    expect(html).toContain("<mark");

    const host = document.createElement("div");
    host.innerHTML = html;
    expect(host.textContent).toBe(newLine);
    const marked = Array.from(host.querySelectorAll("mark")).map((m) => m.textContent);
    expect(marked.join("")).toBe("totalgetAccount");
  });

  it("跨语法 token 的变更区间也保持字符顺序与完整性", () => {
    const oldLine = "const a = foo(1);";
    const newLine = "const a = bar(2);";
    const pair = computeWordDiff(oldLine, newLine)!;
    const node = highlightDiffLine("src/a.ts", newLine, pair.newSegments, "wordAdd", "x");
    const html = renderToStaticMarkup(createElement("code", null, node));

    const host = document.createElement("div");
    host.innerHTML = html;
    expect(host.textContent).toBe(newLine);
    expect(html).toContain("hljs-number");
    expect(html).toContain("hljs-title function_");
    expect(html).toContain("syn-brk-0");
    expect(Array.from(host.querySelectorAll("mark")).map((m) => m.textContent)).toEqual([
      "bar",
      "2",
    ]);
  });

  it("未知语言/纯文本仍叠加词级标记，超 1500 字符安全回退纯文本", () => {
    const plain = "hello old world";
    const next = "hello new world";
    const pair = computeWordDiff(plain, next)!;
    const html = renderToStaticMarkup(
      createElement(
        "code",
        null,
        highlightDiffLine("notes.txt", next, pair.newSegments, "wordAdd"),
      ),
    );
    expect(html).not.toContain("hljs-");
    expect(html).toContain('<mark class="wordAdd">new</mark>');

    const huge = `const x = "${"a".repeat(1501)}";`;
    expect(getCachedSyntaxNodes("typescript", huge)).toBeNull();
    expect(highlightDiffLine("src/huge.ts", huge, null, "wordAdd")).toBe(huge);
  });

  it("LRU 缓存命中返回相同语法节点引用", () => {
    const line = "export const answer = 42;";
    const first = getCachedSyntaxNodes("typescript", line);
    const second = getCachedSyntaxNodes("typescript", line);
    expect(first).not.toBeNull();
    expect(second).toBe(first);
  });
});

describe("buildBlockDiffModel Side-by-Side 配对与补位", () => {
  it("hunk/meta 通栏、ctx 对齐、不对称 del/add 补 null 并产出词级差异索引", () => {
    const diff = [
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -1,5 +1,6 @@",
      " const keep = 1;",
      "-const a = oldVal;",
      "+const a = newVal;",
      "+const extra = 2;",
      "+const more = 3;",
      " const tail = 4;",
    ].join("\n");
    const block = parseUnifiedDiff(diff)[0]!;
    const model = buildBlockDiffModel(block.lines, block.key);

    expect(model.sideBySideRows[0]?.kind).toBe("span");
    expect(model.sideBySideRows[1]).toMatchObject({
      kind: "pair",
      left: { kind: "ctx", oldLine: 1 },
      right: { kind: "ctx", newLine: 1 },
    });
    expect(model.sideBySideRows[2]).toMatchObject({
      kind: "pair",
      left: { kind: "del", oldLine: 2 },
      right: { kind: "add", newLine: 2 },
    });
    expect(model.wordDiffByIndex.has(2)).toBe(true);
    expect(model.wordDiffByIndex.has(3)).toBe(true);
    // 多出的 add 行左侧应补空 null
    expect(model.sideBySideRows[3]).toMatchObject({
      kind: "pair",
      left: null,
      right: { kind: "add", newLine: 3 },
    });
    expect(model.sideBySideRows[4]).toMatchObject({
      kind: "pair",
      left: null,
      right: { kind: "add", newLine: 4 },
    });
    expect(model.sideBySideRows[5]).toMatchObject({
      kind: "pair",
      left: { kind: "ctx", oldLine: 3 },
      right: { kind: "ctx", newLine: 5 },
    });
  });

  it("del 多于 add 时右侧补 null；独立 add 左侧补 null；超 80 行块跳过词级对比", () => {
    const asym = [
      "--- a/a.ts",
      "+++ b/a.ts",
      "@@ -1,3 +1,3 @@",
      "-const x = 1;",
      "-const y = 2;",
      "+const x = 9;",
      " const z = 3;",
      "+const added = 4;",
    ].join("\n");
    const block = parseUnifiedDiff(asym)[0]!;
    const model = buildBlockDiffModel(block.lines, block.key);
    expect(model.sideBySideRows[2]).toMatchObject({
      kind: "pair",
      left: { kind: "del", oldLine: 2 },
      right: null,
    });
    expect(model.sideBySideRows[4]).toMatchObject({
      kind: "pair",
      left: null,
      right: { kind: "add", newLine: 3 },
    });

    const hugeDiffLines = [
      "--- a/big.ts",
      "+++ b/big.ts",
      "@@ -1,81 +1,81 @@",
      ...Array.from({ length: 81 }, (_, i) => `-const v${i} = ${i};`),
      ...Array.from({ length: 81 }, (_, i) => `+const v${i} = ${i + 1};`),
    ].join("\n");
    const hugeBlock = parseUnifiedDiff(hugeDiffLines)[0]!;
    const hugeModel = buildBlockDiffModel(hugeBlock.lines, hugeBlock.key);
    expect(hugeModel.sideBySideRows).toHaveLength(82);
    expect(hugeModel.wordDiffByIndex.size).toBe(0);
  });
});

describe("DiffLines 视图增强（语法高亮、整列横滚左右对照与大文件分批展开）", () => {
  const sampleDiff = [
    "diff --git a/src/sample.ts b/src/sample.ts",
    "--- a/src/sample.ts",
    "+++ b/src/sample.ts",
    "@@ -1,3 +1,3 @@",
    " const base = 1;",
    "-const count = 2;",
    "+const count = 3;",
    " export { base, count };",
  ].join("\n");

  it("Unified 模式下渲染语法高亮、词级 <mark> 并保留完整 textContent，单文件不绘制多余工具栏行", () => {
    const { container } = render(
      createElement(DiffLines, {
        diff: sampleDiff,
        variant: "pane",
      }),
    );

    expect(
      screen.getByText(
        (_, el) =>
          Boolean(el?.matches("[data-diff-kind] > span:last-child")) &&
          el?.textContent === "+const count = 3;",
      ),
    ).toBeTruthy();
    expect(container.querySelector(".hljs-keyword")).not.toBeNull();
    expect(container.querySelectorAll("mark")).toHaveLength(2);
    expect(screen.queryByRole("button", { name: "自动换行" })).toBeNull();
    expect(screen.queryByRole("button", { name: "左右对照" })).toBeNull();
  });

  it("仅 variant='pane' 且 layout='split' 启用左右对照视图：不换行时采用左右整列同步横滚并支持点击选行", () => {
    const onLineClick = vi.fn();
    const cardView = render(
      createElement(DiffLines, {
        diff: sampleDiff,
        variant: "card",
        layout: "split",
      }),
    );
    expect(cardView.container.querySelectorAll('[aria-hidden="true"]')).toBeTruthy();
    // card 模式不应出现左右对照双份 ctx 行
    expect(cardView.container.querySelectorAll('[data-diff-kind="ctx"]')).toHaveLength(2);
    cardView.unmount();

    const splitView = render(
      createElement(DiffLines, {
        diff: sampleDiff,
        variant: "pane",
        layout: "split",
        selectable: true,
        onLineClick,
      }),
    );
    expect(splitView.container.querySelectorAll('[data-diff-kind="ctx"]')).toHaveLength(4);
    expect(splitView.container.querySelectorAll("mark")).toHaveLength(2);
    const panes = splitView.container.querySelectorAll('[class*="splitScrollPane"]');
    expect(panes).toHaveLength(2);

    const [leftPane, rightPane] = Array.from(panes) as HTMLDivElement[];
    Object.defineProperty(leftPane!, "scrollWidth", { value: 900, configurable: true });
    Object.defineProperty(leftPane!, "clientWidth", { value: 400, configurable: true });
    Object.defineProperty(rightPane!, "scrollWidth", { value: 900, configurable: true });
    Object.defineProperty(rightPane!, "clientWidth", { value: 400, configurable: true });
    leftPane!.scrollLeft = 180;
    fireEvent.scroll(leftPane!);
    expect(rightPane!.scrollLeft).toBe(180);

    fireEvent.click(screen.getByRole("button", { name: "选择第 2 行" }));
    expect(onLineClick).toHaveBeenCalledWith(
      expect.objectContaining({
        filePath: "src/sample.ts",
        line: 2,
        newLine: 2,
      }),
    );
  });

  it("左右对照模式对超大文件启用虚拟窗口按需渲染，滚动时推进窗口", async () => {
    const bigDiff = [
      "--- a/big.ts",
      "+++ b/big.ts",
      "@@ -1,450 +1,450 @@",
      ...Array.from({ length: 450 }, (_, i) => ` const line${i} = ${i};`),
    ].join("\n");

    const { container } = render(
      createElement(DiffLines, {
        diff: bigDiff,
        variant: "pane",
        layout: "split",
      }),
    );

    const initialCells = container.querySelectorAll('[data-diff-kind="ctx"]');
    expect(initialCells.length).toBeLessThan(450 * 2);
    expect(initialCells.length).toBeGreaterThan(0);
    const scroller = container.querySelector("pre") as HTMLElement;
    const splitRoot = scroller.querySelector('[class*="splitColumns"]') as HTMLElement;
    Object.defineProperty(scroller, "scrollHeight", { value: 9000, configurable: true });
    Object.defineProperty(scroller, "clientHeight", { value: 600, configurable: true });
    Object.defineProperty(scroller, "scrollTop", { value: 8200, configurable: true });
    vi.spyOn(scroller, "getBoundingClientRect").mockReturnValue({
      top: 0,
      bottom: 600,
      left: 0,
      right: 800,
      width: 800,
      height: 600,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    vi.spyOn(splitRoot, "getBoundingClientRect").mockReturnValue({
      top: -8200,
      bottom: 800,
      left: 0,
      right: 800,
      width: 800,
      height: 9000,
      x: 0,
      y: -8200,
      toJSON: () => ({}),
    });
    fireEvent.scroll(scroller);
    await waitFor(() => expect(container.textContent).toContain("const line449 = 449;"));
  });
});
