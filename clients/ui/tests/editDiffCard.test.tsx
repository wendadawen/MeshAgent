// 编辑卡片：进行中露出改动预览，展开与收起样式连续，回合结束后收成单行。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ToolCard } from "../src/components/ToolCard";
import type { Part } from "../src/state/types";
import { TurnView } from "../src/views/chat/TurnView";
import { testTurn } from "./fixtures/domain";

afterEach(cleanup);

describe("编辑卡片", () => {
  it("预览与展开是同一份内容，可反复切换，回合结束后收成单行", () => {
    const shortDiff = [
      "--- a/src/short.ts",
      "+++ b/src/short.ts",
      "@@ -1,2 +1,10 @@",
      " const a = 0;",
      "-const b = 1;",
      ...Array.from({ length: 8 }, (_, i) => `+const x${i} = ${i};`),
    ].join("\n");
    const shortView = render(
      <ToolCard
        name="edit_file"
        input="File src/short.ts"
        output={shortDiff}
        ok
        duration="0.0s"
        diffPreview
      />,
    );
    expect(screen.getByText("src/short.ts")).toBeTruthy();
    expect(shortView.container.textContent).not.toContain("其余");
    shortView.unmount();

    const diff = [
      "--- a/src/demo.ts",
      "+++ b/src/demo.ts",
      "@@ -1,2 +1,14 @@",
      " const header = 0;",
      "-const oldVal = 1;",
      ...Array.from({ length: 12 }, (_, i) => `+const line${i + 1} = ${i + 1};`),
    ].join("\n");
    const editCard = (live: boolean) => (
      <ToolCard
        name="edit_file"
        input="Edit File src/demo.ts"
        output={diff}
        ok
        duration="0.1s"
        diffPreview={live}
      />
    );
    const editView = render(editCard(true));
    const preview = () => editView.container.querySelector("[data-edit-diff-preview]");
    const rows = () =>
      [...editView.container.querySelectorAll("[data-diff-kind]")].map((el) => el.textContent);
    const head = () => screen.getByRole("button", { name: /src\/demo\.ts/ });
    expect(screen.getByText("+12")).toBeTruthy();
    expect(screen.getByText("-1")).toBeTruthy();
    expect(screen.getByText("其余 6 行")).toBeTruthy();
    const previewRows = rows();
    expect(previewRows).toHaveLength(8);

    // 展开后是同一份内容往下接，不换样式也不重复标题与路径。
    fireEvent.click(preview()!);
    expect(preview()).toBeNull();
    expect(rows()).toHaveLength(14);
    expect(rows().slice(0, 8)).toEqual(previewRows);
    expect(editView.container.textContent).not.toContain("@@");
    expect(screen.getAllByText("src/demo.ts")).toHaveLength(1);

    // 进行中收起回到预览，可反复切换；回合结束后收成单行，仍可展开。
    fireEvent.click(screen.getByRole("button", { name: "收起" }));
    expect(rows()).toEqual(previewRows);
    editView.rerender(editCard(false));
    expect(preview()).toBeNull();
    expect(rows()).toHaveLength(0);
    fireEvent.click(head());
    expect(rows()).toHaveLength(14);
    fireEvent.click(head());
    expect(rows()).toHaveLength(0);
  });

  it("插话后的编辑步骤在回合结束时归组收起，不散开也不残留预览", () => {
    const diff = ["@@ -1,1 +1,2 @@", " const a = 0;", "+const b = 1;"].join("\n");
    const edit = (id: string): Part => ({
      kind: "tool",
      id,
      name: "edit_file",
      input: `File src/${id}.ts`,
      output: diff,
      ok: true,
      startedAt: 1,
      durationMs: 1,
    });
    const parts: Part[] = [
      edit("e1"),
      { kind: "steer", id: "s1", ts: 2, text: "顺便改一下", images: [] },
      edit("e2"),
      edit("e3"),
      { kind: "text", id: "x1", text: "改好了" },
    ];
    const turn = (state: "live" | "done") => testTurn({ key: "t-steer", state, parts });
    const view = render(<TurnView sessionId="s1" turn={turn("live")} isLast />);
    expect(view.container.querySelectorAll("[data-edit-diff-preview]")).toHaveLength(1);
    view.rerender(<TurnView sessionId="s1" turn={turn("done")} isLast />);
    expect(view.container.querySelector("[data-edit-diff-preview]")).toBeNull();
    expect(screen.getByRole("button", { name: /查看执行过程 · 1 项操作/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: /查看执行过程 · 2 项操作/ })).toBeTruthy();
  });
});
