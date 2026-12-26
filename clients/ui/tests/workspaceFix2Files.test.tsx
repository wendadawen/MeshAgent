import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { FileEntry } from "../src/state/types";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FileContextMenu } from "../src/views/workspace/FileContextMenu";
import { FileTree } from "../src/views/workspace/FileTree";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { PathBreadcrumbs } from "../src/views/workspace/PathBreadcrumbs";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile } from "./fixtures/domain";

beforeEach(() => {
  resetMeshState({ connection: testConnectedState("hub", "Hub") });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("workspace 文件树与上下文菜单修复回归 (fix2)", () => {
  it("V50-455: React StrictMode 双挂载下 FilesTab 首开仍正常加载目录树", async () => {
    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async () => {
      await Promise.resolve();
      return {
        path: "",
        entries: [{ name: "README.md", path: "README.md", is_dir: false, size: 12 }],
      };
    });

    render(
      <StrictMode>
        <FilesTab
          session={makeSession({
            id: "s1",
            title: "S1",
            provider: "mock",
            model: "mock-1",
            cwd: "/repo",
          })}
        />
      </StrictMode>,
    );

    expect(await screen.findByText("README.md")).toBeTruthy();
    expect(listSpy.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  it("V50-461: 预览态下从隐藏切回 FilesTab 不重复发 listWorkspaceFiles RPC", async () => {
    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 10 }],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(
      testFile("a.ts", "export const a = 1;"),
    );

    const session = makeSession({
      id: "s1",
      title: "S1",
      provider: "mock",
      model: "mock-1",
      cwd: "/repo",
    });
    const { rerender } = render(<FilesTab session={session} active />);
    await screen.findByText("a.ts");
    const callsAfterMount = listSpy.mock.calls.length;

    act(() => openWorkspaceFile("s1", "a.ts"));
    await screen.findByTitle("返回文件树");

    rerender(<FilesTab session={session} active={false} />);
    rerender(<FilesTab session={session} active />);
    await Promise.resolve();

    expect(listSpy.mock.calls.length).toBe(callsAfterMount);
  });

  it("V50-911: 搜索词由 alpha 改为 beta 且 beta 失败时清空旧 alpha 匹配结果", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 10 }],
    });
    const searchSpy = vi
      .spyOn(workspace, "searchWorkspaceFiles")
      .mockResolvedValueOnce([{ path: "a.ts", line: 1, preview: "ALPHA_MATCH" }])
      .mockRejectedValueOnce({ code: "unknown", detail: "search boom" });

    render(
      <FilesTab
        session={makeSession({
          id: "s1",
          title: "S1",
          provider: "mock",
          model: "mock-1",
          cwd: "/repo",
        })}
      />,
    );
    await screen.findByText("a.ts");

    const input = screen.getByPlaceholderText("搜索文件或内容…");
    fireEvent.change(input, { target: { value: "alpha" } });
    expect(await screen.findByText("ALPHA_MATCH")).toBeTruthy();

    fireEvent.change(input, { target: { value: "beta" } });
    await waitFor(() => expect(searchSpy).toHaveBeenLastCalledWith("s1", "beta"));
    await waitFor(() => expect(screen.queryByText("ALPHA_MATCH")).toBeNull());
  });

  it("V50-277/V50-280/V50-443: 零宽字符转义、treeitem/aria-level 与 Home/End/ArrowLeft/ArrowRight 导航", () => {
    const entries: Record<string, FileEntry[]> = {
      "": [
        { name: "src", path: "src", is_dir: true, size: 0 },
        { name: "index\u200b.ts", path: "index\u200b.ts", is_dir: false, size: 5 },
      ],
      src: [{ name: "main.ts", path: "src/main.ts", is_dir: false, size: 8 }],
    };
    const onToggle = vi.fn();
    render(
      <FileTree
        tree={entries}
        expanded={{ src: true }}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        onToggle={onToggle}
        onOpen={() => {}}
        onInsert={() => {}}
      />,
    );

    const items = screen.getAllByRole("treeitem");
    expect(items.length).toBe(3);
    expect(items[0]?.getAttribute("aria-level")).toBe("1");
    expect(items[1]?.getAttribute("aria-level")).toBe("2");
    expect(items[2]?.getAttribute("aria-level")).toBe("1");
    expect(screen.getByText("index[U+200B].ts").tagName.toLowerCase()).toBe("bdi");

    items[0]!.focus();
    fireEvent.keyDown(items[0]!, { key: "ArrowRight" });
    expect(document.activeElement).toBe(items[1]);

    fireEvent.keyDown(items[1]!, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(items[0]);

    fireEvent.keyDown(items[0]!, { key: "End" });
    expect(document.activeElement).toBe(items[2]);

    fireEvent.keyDown(items[2]!, { key: "Home" });
    expect(document.activeElement).toBe(items[0]);

    // 展开的目录按 ArrowLeft 触发折叠
    fireEvent.keyDown(items[0]!, { key: "ArrowLeft" });
    expect(onToggle).toHaveBeenCalledTimes(1);
  });

  it("V50-664: 点击外部输入框或焦点已转移到弹窗时关闭 FileContextMenu 不抢回焦点", () => {
    const prevBtn = document.createElement("button");
    const externalInput = document.createElement("input");
    document.body.appendChild(prevBtn);
    document.body.appendChild(externalInput);
    prevBtn.focus();

    const onClose = vi.fn();
    const { unmount } = render(
      <FileContextMenu
        menu={{ entry: { name: "a.ts", path: "a.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={onClose}
        onCopyPath={() => {}}
        onInsertRef={() => {}}
      />,
    );

    // 外部点击关闭时不抢回 prevBtn 焦点
    fireEvent.pointerDown(externalInput);
    externalInput.focus();
    unmount();
    expect(document.activeElement).toBe(externalInput);

    // 若 prevFocus 落在 inert 祖先中，即使焦点在 body 也不抢回
    const inertWrap = document.createElement("div");
    inertWrap.setAttribute("inert", "");
    const inertBtn = document.createElement("button");
    inertWrap.appendChild(inertBtn);
    document.body.appendChild(inertWrap);
    inertBtn.focus();
    const second = render(
      <FileContextMenu
        menu={{ entry: { name: "a.ts", path: "a.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={() => {}}
        onCopyPath={() => {}}
        onInsertRef={() => {}}
      />,
    );
    second.unmount();
    expect(document.activeElement).not.toBe(inertBtn);

    prevBtn.remove();
    externalInput.remove();
    inertWrap.remove();
  });

  it("V50-901: PathBreadcrumbs 响应容器 resize 重新对齐末尾文件名", () => {
    let roCallback: ResizeObserverCallback | null = null;
    class MockResizeObserver {
      constructor(cb: ResizeObserverCallback) {
        roCallback = cb;
      }
      observe() {}
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockResizeObserver);

    const { container } = render(
      <PathBreadcrumbs path="crates/server/src/lib.rs" onSelectDir={() => {}} />,
    );
    const el = container.querySelector("[data-path-breadcrumbs]") as HTMLDivElement;
    Object.defineProperty(el, "scrollWidth", { value: 420, configurable: true });
    Object.defineProperty(el, "clientWidth", { value: 200, configurable: true });
    el.scrollLeft = 0;

    act(() => {
      roCallback?.([], {} as unknown as ResizeObserver);
    });
    expect(el.scrollLeft).toBe(420);
    vi.unstubAllGlobals();
  });
});
