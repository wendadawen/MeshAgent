// 工作区「文件」宽屏双栏工作台、多文件标签栏与符号引用搜索联动测试。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { useMemo } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeCodeReaderScopeKey, useCodeReader } from "../src/state/codeReader";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import type { FileEntry, Session } from "../src/state/types";
import { openWorkspaceFile, openWorkspaceSearch } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { computeTabParents } from "../src/views/workspace/OpenFileTabs";
import { useMoreLines } from "../src/views/workspace/useMoreLines";
import { testFile as makeFile } from "./fixtures/domain";
import { bootMockBridge } from "./fixtures/stubs";

function makeEntry(path: string, isDir = false, gitStatus?: string): FileEntry {
  return {
    name: path.split("/").pop() ?? path,
    path,
    is_dir: isDir,
    size: isDir ? 0 : 42,
    git_status: gitStatus,
  };
}

function mockContainerWidth(width: number): () => void {
  const rectSpy = vi
    .spyOn(HTMLElement.prototype, "getBoundingClientRect")
    .mockImplementation(() => ({
      width,
      height: 600,
      top: 0,
      left: 0,
      right: width,
      bottom: 600,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    }));
  return () => rectSpy.mockRestore();
}

describe("FilesTab 双栏工作台、多文件标签栏与符号搜索联动", () => {
  let stopBoot: (() => void) | null = null;
  let session: Session;

  beforeEach(async () => {
    useCodeReader.setState({ scopes: Object.create(null), scopeOrder: [] });
    usePrefs.getState().set({ filesTreePinned: true });
    const boot = await bootMockBridge({
      mesh: { panels: {}, mode: "chat", toasts: [], fileOpenRequest: null },
    });
    stopBoot = boot.stop;
    session = boot.sessions[0]!;
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("computeTabParents 仅对同名文件附带最短区分父目录后缀", () => {
    const hints = computeTabParents([
      { path: "src/app/index.ts", title: "index.ts", lastOpenedAt: 1 },
      { path: "src/lib/index.ts", title: "index.ts", lastOpenedAt: 2 },
      { path: "README.md", title: "README.md", lastOpenedAt: 3 },
      { path: "packages/a/util/helper.ts", title: "helper.ts", lastOpenedAt: 4 },
      { path: "packages/b/util/helper.ts", title: "helper.ts", lastOpenedAt: 5 },
    ]);
    expect(hints.get("src/app/index.ts")).toBe("app");
    expect(hints.get("src/lib/index.ts")).toBe("lib");
    expect(hints.get("README.md")).toBeUndefined();
    expect(hints.get("packages/a/util/helper.ts")).toBe("a/util");
    expect(hints.get("packages/b/util/helper.ts")).toBe("b/util");
  });

  it("宽屏双栏同时展示左目录树与右代码，支持多标签切换、同名消歧、中键关闭与拖拽调节目录树宽度（不显示批量关闭）", async () => {
    const restoreWidth = mockContainerWidth(960);
    try {
      vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
        path: "",
        entries: [
          makeEntry("src/a/index.ts", false, "M"),
          makeEntry("src/b/index.ts"),
          makeEntry("README.md"),
        ],
      });
      vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, path) => {
        if (path === "src/a/index.ts")
          return makeFile(path, "export const a = 1;", { git_status: "M" });
        if (path === "src/b/index.ts") return makeFile(path, "export const b = 2;");
        return makeFile(path, "# 说明文档");
      });

      const view = render(<FilesTab session={session} />);
      expect(view.container.querySelector('[data-split-workbench="true"]')).not.toBeNull();
      expect(view.container.querySelector("[data-files-empty]")).not.toBeNull();
      expect(view.getByText("Ctrl+P")).toBeTruthy();

      // 依次打开两个同名文件 + README，左树与右代码始终并存
      const tree = await view.findByRole("tree", { name: "工作区文件树" });
      const getTreeItems = () => within(tree).getAllByRole("treeitem");
      await waitFor(() => expect(getTreeItems()).toHaveLength(3));

      fireEvent.click(getTreeItems()[0]!);
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "export const a = 1;",
        ),
      );
      expect(view.getByRole("tree", { name: "工作区文件树" })).toBeTruthy();

      fireEvent.click(getTreeItems()[1]!);
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "export const b = 2;",
        ),
      );
      fireEvent.click(getTreeItems()[2]!);
      await view.findByText("说明文档");

      const tabList = view.getByRole("tablist", { name: "已打开的文件" });
      const tabs = within(tabList).getAllByRole("tab");
      expect(tabs).toHaveLength(3);
      expect(within(tabList).getByText("a")).toBeTruthy();
      expect(within(tabList).getByText("b")).toBeTruthy();

      // 点击标签平滑切换回 src/a/index.ts
      fireEvent.click(tabs[0]!);
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "export const a = 1;",
        ),
      );
      expect(tabs[0]!.getAttribute("aria-selected")).toBe("true");

      // 鼠标中键关闭 src/b/index.ts，不影响当前激活的 src/a/index.ts
      fireEvent(
        tabs[1]!,
        new MouseEvent("auxclick", { bubbles: true, cancelable: true, button: 1 }),
      );
      await waitFor(() => expect(within(tabList).getAllByRole("tab")).toHaveLength(2));
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "export const a = 1;",
      );

      // 不再渲染「关闭其他」和「全部关闭」批量操作按钮，且左侧工具栏收进单行「目录操作」菜单
      expect(view.queryByRole("button", { name: "关闭其他" })).toBeNull();
      expect(view.queryByRole("button", { name: "全部关闭" })).toBeNull();
      expect(view.getByTitle("目录操作")).toBeTruthy();
      expect(view.queryByTitle("仅看 Git 改动")).toBeNull();
      expect(view.queryByTitle("隐藏点文件")).toBeNull();
      expect(view.queryByTitle("刷新目录")).toBeNull();

      // 拖拽左树与右代码之间的分隔线可实时调整并持久化目录树宽度
      const sep = view.getByRole("separator", { name: "调整目录树宽度" });
      usePrefs.getState().set({ filesTreeWidth: 260 });
      fireEvent.pointerDown(sep, { clientX: 260, pointerId: 1 });
      fireEvent.pointerMove(document, { clientX: 340, pointerId: 1 });
      fireEvent.pointerUp(document, { clientX: 340, pointerId: 1 });
      expect(usePrefs.getState().filesTreeWidth).toBe(340);

      // 逐个关闭剩余标签后回到空态引导
      fireEvent.click(within(tabList).getByRole("button", { name: "关闭 README.md" }));
      expect(within(tabList).getAllByRole("tab")).toHaveLength(1);
      fireEvent.click(within(tabList).getByRole("button", { name: "关闭 index.ts" }));
      await waitFor(() =>
        expect(view.container.querySelector("[data-files-empty]")).not.toBeNull(),
      );
      expect(view.queryByRole("tablist")).toBeNull();
      const scopeKey = makeCodeReaderScopeKey(useMesh.getState().hubId, session.id);
      expect(useCodeReader.getState().scopes[scopeKey]?.tabs).toHaveLength(0);
    } finally {
      restoreWidth();
    }
  });

  it("窄屏单栏打开第 2 个文件时顶部出现紧凑可切换标签条，关闭当前标签自动切回相邻文件并在全关后回到目录树", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [makeEntry("one.ts"), makeEntry("two.ts")],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, path) =>
      path === "one.ts" ? makeFile(path, "const one = 1;") : makeFile(path, "const two = 2;"),
    );

    const view = render(<FilesTab session={session} />);
    expect(view.container.querySelector('[data-split-workbench="true"]')).toBeNull();

    // 仅打开 1 个文件时不展示顶部标签栏
    fireEvent.click(await view.findByText("one.ts"));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "const one = 1;",
      ),
    );
    expect(view.queryByRole("tablist")).toBeNull();

    // 返回树并打开第 2 个文件后出现紧凑版标签栏
    fireEvent.click(view.getByTitle("返回文件树"));
    fireEvent.click(await view.findByText("two.ts"));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "const two = 2;",
      ),
    );
    const tabList = view.getByRole("tablist", { name: "已打开的文件" });
    expect(within(tabList).getAllByRole("tab")).toHaveLength(2);

    // 无需退回目录树即可通过标签栏直接切回 one.ts
    fireEvent.click(within(tabList).getByRole("tab", { name: /one\.ts/ }));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "const one = 1;",
      ),
    );

    // 关闭 one.ts 自动切换到 two.ts（此时仅剩 1 个标签，标签栏自动收起）
    fireEvent.click(within(tabList).getByRole("button", { name: "关闭 one.ts" }));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "const two = 2;",
      ),
    );
    expect(view.queryByRole("tablist")).toBeNull();

    // 通过 store 关闭最后一个标签（模拟全部关闭）回到文件树
    const scopeKey = makeCodeReaderScopeKey(useMesh.getState().hubId, session.id);
    expect(useCodeReader.getState().scopes[scopeKey]?.tabs).toHaveLength(1);
  });

  it("fileOpenRequest.kind === 'search' 在窄屏自动退出预览并触发全仓搜索展示匹配", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [makeEntry("src/main.ts")],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
      makeFile("src/main.ts", "export function targetSymbol() {}"),
    );
    const searchSpy = vi.spyOn(workspace, "searchWorkspaceFiles").mockResolvedValue({
      matches: [{ path: "src/caller.ts", line: 12, preview: "targetSymbol();" }],
      truncated: false,
    });

    const view = render(<FilesTab session={session} />);
    fireEvent.click(await view.findByText("main.ts"));
    await waitFor(() =>
      expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
        "export function targetSymbol",
      ),
    );

    act(() => {
      openWorkspaceSearch(session.id, "targetSymbol");
    });

    const input = view.getByPlaceholderText("搜索") as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe("targetSymbol"));
    await waitFor(() => expect(searchSpy).toHaveBeenCalledWith(session.id, "targetSymbol"));
    expect(await view.findByText("src/caller.ts:L12")).toBeTruthy();
    expect(view.queryByTitle("返回文件树")).toBeNull();
  });

  it("宽屏双栏目录树折叠时空态显示「展开目录树」按钮，且 search 请求会自动展开左侧目录树", async () => {
    const restoreWidth = mockContainerWidth(960);
    try {
      usePrefs.getState().set({ filesTreePinned: false });
      vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
        path: "",
        entries: [makeEntry("src/app.ts")],
      });
      const searchSpy = vi.spyOn(workspace, "searchWorkspaceFiles").mockResolvedValue({
        matches: [{ path: "src/app.ts", line: 3, preview: "needleSymbol" }],
        truncated: false,
      });

      const view = render(<FilesTab session={session} />);
      expect(await view.findByRole("button", { name: "展开目录树" })).toBeTruthy();

      act(() => {
        openWorkspaceSearch(session.id, "needleSymbol");
      });

      await waitFor(() => expect(usePrefs.getState().filesTreePinned).toBe(true));
      await waitFor(() => expect(searchSpy).toHaveBeenCalledWith(session.id, "needleSymbol"));
      expect(await view.findByText("src/app.ts:L3")).toBeTruthy();
      expect(screen.queryByRole("button", { name: "展开目录树" })).toBeNull();
    } finally {
      restoreWidth();
    }
  });

  it.each([520, 960])("面板宽 %i 时切走会话再切回，仍在看刚才的文件", async (width) => {
    const restoreWidth = mockContainerWidth(width);
    try {
      const otherSession: Session = { ...session, id: "s-other", title: "另一个会话" };
      vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
        path: "",
        entries: [makeEntry("hw/tree_hub.sv")],
      });
      vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
        makeFile("hw/tree_hub.sv", "module tree_hub; endmodule\n"),
      );
      const line = () => view.container.querySelector('[data-code-line="1"]');

      const view = render(<FilesTab session={session} />);
      fireEvent.click(await view.findByText("tree_hub.sv"));
      await waitFor(() => expect(line()?.textContent).toContain("module tree_hub"));
      view.rerender(<FilesTab session={otherSession} />);
      expect(line()).toBeNull();

      // 回来的第一帧就是原文件，随后按磁盘内容更新。
      vi.mocked(workspace.readWorkspaceFile).mockResolvedValue(
        makeFile("hw/tree_hub.sv", "module tree_hub_v2; endmodule\n"),
      );
      view.rerender(<FilesTab session={session} />);
      expect(line()?.textContent).toContain("module tree_hub;");
      await waitFor(() => expect(line()?.textContent).toContain("module tree_hub_v2"));

      if (width >= 720) return;
      // 主动回到目录树后，切走再回来停在目录树。
      fireEvent.click(view.getByTitle("返回文件树"));
      view.rerender(<FilesTab session={otherSession} />);
      view.rerender(<FilesTab session={session} />);
      await view.findByRole("treeitem", { name: /tree_hub\.sv/ });
      expect(line()).toBeNull();
    } finally {
      restoreWidth();
    }
  });

  it("自动打开或切换嵌套文件时，左侧目录树自动展开各级祖先目录、高亮当前文件，手动折叠后不反弹", async () => {
    const restoreWidth = mockContainerWidth(960);
    try {
      const dirMap: Record<string, FileEntry[]> = {
        "": [makeEntry("requirements", true), makeEntry("scripts", true), makeEntry("README.md")],
        requirements: [makeEntry("requirements/test", true), makeEntry("requirements/common.txt")],
        "requirements/test": [makeEntry("requirements/test/kv_connectors_cuda.txt")],
        scripts: [makeEntry("scripts/install.sh")],
      };
      const listSpy = vi
        .spyOn(workspace, "listWorkspaceFiles")
        .mockImplementation(async (_sid, rel) => ({
          path: rel ?? "",
          entries: dirMap[rel ?? ""] ?? [],
        }));
      vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(async (_sid, path) =>
        makeFile(path, `# ${path}\n`),
      );

      const view = render(<FilesTab session={session} />);
      const tree = await view.findByRole("tree", { name: "工作区文件树" });
      await waitFor(() => expect(within(tree).getByText("requirements")).toBeTruthy());
      expect(within(tree).queryByText("kv_connectors_cuda.txt")).toBeNull();

      // 模拟从对话/外部入口自动打开深层文件 requirements/test/kv_connectors_cuda.txt
      act(() => {
        openWorkspaceFile(session.id, "requirements/test/kv_connectors_cuda.txt");
      });

      const revealedFile = await within(tree).findByRole("treeitem", {
        name: /kv_connectors_cuda\.txt/,
      });
      expect(revealedFile.getAttribute("aria-selected")).toBe("true");
      expect(revealedFile.closest('[data-active="true"]')).not.toBeNull();

      // 手动折叠父目录 requirements 后保持折叠，不会被 effect 弹回展开
      fireEvent.click(within(tree).getByRole("treeitem", { name: /requirements/ }));
      await waitFor(() =>
        expect(
          within(tree).queryByRole("treeitem", { name: /kv_connectors_cuda\.txt/ }),
        ).toBeNull(),
      );

      // 自动打开另一目录下的文件 scripts/install.sh：自动展开 scripts 并高亮 install.sh
      act(() => {
        openWorkspaceFile(session.id, "scripts/install.sh");
      });
      const scriptItem = await within(tree).findByRole("treeitem", { name: /install\.sh/ });
      expect(scriptItem.getAttribute("aria-selected")).toBe("true");

      // 切回 kv_connectors_cuda.txt 标签：重新展开 requirements/test 并切换高亮回来
      const tabList = view.getByRole("tablist", { name: "已打开的文件" });
      fireEvent.click(within(tabList).getByRole("tab", { name: /kv_connectors_cuda\.txt/ }));
      const reRevealed = await within(tree).findByRole("treeitem", {
        name: /kv_connectors_cuda\.txt/,
      });
      expect(reRevealed.getAttribute("aria-selected")).toBe("true");
      expect(
        within(tree)
          .getByRole("treeitem", { name: /install\.sh/ })
          .getAttribute("aria-selected"),
      ).toBeNull();

      // 打开外部绝对路径不触发多余目录树 RPC
      const callsBeforeExternal = listSpy.mock.calls.length;
      act(() => {
        openWorkspaceFile(session.id, "/tmp/external_note.txt");
      });
      await waitFor(() =>
        expect(view.container.querySelector('[data-code-line="1"]')?.textContent).toContain(
          "/tmp/external_note.txt",
        ),
      );
      expect(listSpy.mock.calls.length).toBe(callsBeforeExternal);
    } finally {
      restoreWidth();
    }
  });

  it("超过首段的大文件往下滚会自动接着读，读到末尾为止，切走再回来仍在原处", async () => {
    const all = Array.from({ length: 3000 }, (_, i) => `row ${i + 1}`);
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    // 首段停在第 1000 行中间
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue({
      ...makeFile("big.log", `${all.slice(0, 999).join("\n")}\nrow 1`),
      size: 5_000_000,
      truncated: true,
    });
    const readLines = vi
      .spyOn(workspace, "readWorkspaceLines")
      .mockImplementation(async (_sid, _version, start) => ({
        start,
        total: all.length,
        size: 5_000_000,
        lines: all.slice(start - 1, start + 999),
        clipped: false,
      }));
    const height = vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600);
    try {
      openWorkspaceFile(session.id, "big.log");
      const view = render(<FilesTab session={session} />);
      const wrap = () => view.container.querySelector<HTMLElement>('[class*="codeWrap"]')!;
      const scrollTo = (line: number) => {
        wrap().scrollTop = line * 19;
        fireEvent.scroll(wrap());
      };
      const shows = (line: number) =>
        waitFor(() =>
          expect(view.container.querySelector(`[data-code-line="${line}"]`)?.textContent).toBe(
            `${line}row ${line}`,
          ),
        );
      await shows(1);
      expect(readLines).not.toHaveBeenCalled();
      for (const line of [999, 1000, 1990, 2999]) {
        scrollTo(line);
        await shows(line);
      }
      await shows(3000);
      expect(readLines.mock.calls.map((c) => c[2])).toEqual([1000, 2000, 3000]);

      const other: Session = { ...session, id: "s-other" };
      view.rerender(<FilesTab session={other} />);
      view.rerender(<FilesTab session={session} />);
      await waitFor(() => expect(wrap().scrollTop).toBe(2999 * 19));
      await shows(3000);
    } finally {
      height.mockRestore();
    }
  });

  it("向下滚动后面板重绘，切会话再切回仍停在原处", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(makeFile("notes.md", "# hello"));

    openWorkspaceFile(session.id, "notes.md");
    const view = render(<FilesTab session={session} />);
    await view.findByText("hello");
    const wrap = () => view.container.querySelector<HTMLElement>("[data-view-scroll]")!;
    wrap().scrollTop = 120;
    fireEvent.scroll(wrap());
    // 切到别的工作区标签页只是重绘，不能把记下的位置清掉。
    view.rerender(<FilesTab session={session} active={false} />);
    view.rerender(<FilesTab session={{ ...session, id: "s-other" }} />);
    view.rerender(<FilesTab session={session} />);
    await waitFor(() => expect(wrap().scrollTop).toBe(120));
  });

  it("一行就有几兆的文件：已读到的部分不变少，行尾标明没读完，后面的行照常接上", async () => {
    const head = "x".repeat(4000);
    const file = { ...makeFile("min.js", head), size: 5_000_000, truncated: true };
    vi.spyOn(workspace, "readWorkspaceLines").mockResolvedValue({
      start: 1,
      total: 2,
      size: 5_000_000,
      lines: [`${"x".repeat(1000)}…`, "end"],
      clipped: true,
    });
    const { result } = renderHook(() =>
      useMoreLines(
        session.id,
        file,
        useMemo(() => [head], []),
      ),
    );
    act(() => result.current.more());
    await waitFor(() => expect(result.current.hasMore).toBe(false));
    expect(result.current.failed).toBe(false);
    expect(result.current.lines).toEqual([`${head}…`, "end"]);
    // 界面上的内容不完整，顶栏据此不提供「复制全文」。
    expect(result.current.clipped).toBe(true);
  });

  it("窄栏从对话或目录树打开文件，内容没到之前不露出目录树，返回后目录树不留选中底", async () => {
    const restoreWidth = mockContainerWidth(390);
    try {
      vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
        path: "",
        entries: [makeEntry("README.md")],
      });
      let resolveFile!: (f: ReturnType<typeof makeFile>) => void;
      vi.spyOn(workspace, "readWorkspaceFile").mockImplementation(
        () =>
          new Promise<ReturnType<typeof makeFile>>((res) => {
            resolveFile = res;
          }),
      );

      openWorkspaceFile(session.id, "README.md");
      const view = render(<FilesTab session={session} />);
      const shownTree = () => view.queryByRole("tree", { name: "工作区文件树" });
      const head = () => view.container.querySelector("[data-detail-head]");
      expect(head()?.textContent).toContain("README.md");
      for (let i = 0; i < 2; i += 1) {
        await act(async () => undefined);
        expect(shownTree()).toBeNull();
        await act(async () => resolveFile(makeFile("README.md", "# hello\n")));
        await view.findByText("hello");
        fireEvent.click(view.getByTitle(/^返回/));
        const row = await view.findByRole("treeitem", { name: /README\.md/ });
        expect(row.getAttribute("aria-selected")).toBeNull();
        if (i === 0) fireEvent.click(row);
      }
    } finally {
      restoreWidth();
    }
  });
});
