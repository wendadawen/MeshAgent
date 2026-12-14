// 工作区文件树 VS Code 风格增强测试：Git 状态着色与冒泡、忽略置灰、缩进引导线、仅看改动筛选、全部折叠与预览直切 Diff。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { FileEntry } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";

describe("FilesTab Git 状态、筛选与单文件 Diff 预览", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat" });
    const bridge = createMockBridge();
    stopBoot = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    stopBoot?.();
    stopBoot = null;
  });

  it("渲染目录冒泡圆点、文件 Git 角标、忽略置灰与缩进引导线，并支持仅看改动自动展开与全部折叠", async () => {
    const session = useMesh.getState().sessions[0]!;
    const treeData: Record<string, FileEntry[]> = {
      "": [
        { name: "src", path: "src", is_dir: true, size: 0, git_status: "M" },
        { name: "target", path: "target", is_dir: true, size: 0, git_ignored: true },
        { name: "README.md", path: "README.md", is_dir: false, size: 120 },
      ],
      src: [
        { name: "app.ts", path: "src/app.ts", is_dir: false, size: 512, git_status: "M" },
        { name: "new.ts", path: "src/new.ts", is_dir: false, size: 88, git_status: "U" },
        { name: "clean.ts", path: "src/clean.ts", is_dir: false, size: 64 },
      ],
    };
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async (_sid, rel) => ({
      path: rel ?? "",
      entries: treeData[rel ?? ""] ?? [],
    }));

    render(<FilesTab session={session} />);
    const srcRow = (await screen.findByText("src")).closest("button");
    const targetRow = screen.getByText("target").closest("button");
    expect(srcRow?.getAttribute("data-git")).toBe("M");
    expect(srcRow?.querySelector('[class*="gitDot"]')).toBeTruthy();
    expect(targetRow?.getAttribute("data-ignored")).toBe("true");

    // 开启「仅看 Git 改动」：隐藏干净与忽略项，自动展开含改动目录并渲染缩进引导线与角标。
    fireEvent.click(screen.getByTitle("仅看 Git 改动"));
    await waitFor(() => expect(screen.getByText("app.ts")).toBeTruthy());
    expect(screen.getByText("new.ts")).toBeTruthy();
    expect(screen.queryByText("README.md")).toBeNull();
    expect(screen.queryByText("target")).toBeNull();
    expect(screen.queryByText("clean.ts")).toBeNull();

    const appRow = screen.getByText("app.ts").closest("button");
    expect(appRow?.getAttribute("data-git")).toBe("M");
    expect(appRow?.querySelector('[class*="gitBadge"]')?.textContent).toBe("M");
    expect(appRow?.querySelectorAll('[class*="guide"]')).toHaveLength(1);

    // 点击「折叠全部目录」立即收起已展开子树。
    fireEvent.click(screen.getByTitle("折叠全部目录"));
    expect(screen.queryByText("app.ts")).toBeNull();
  });

  it("打开已改动文件可在预览顶栏一键切换 Diff，并支持子目录 git_path 与仅暂存自动回退", async () => {
    const session = useMesh.getState().sessions[0]!;
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [
        {
          name: "lib.rs",
          path: "src/lib.rs",
          is_dir: false,
          size: 40,
          git_status: "M",
          git_staged: true,
          git_path: "sub/src/lib.rs",
        },
      ],
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue({
      path: "src/lib.rs",
      content: "pub fn ok() {}\n",
      truncated: false,
      binary: false,
      size: 15,
      mime_type: null,
      data_base64: null,
    });
    const diffSpy = vi.spyOn(workspace, "loadGitDiff").mockResolvedValue({
      diff: "--- a/sub/src/lib.rs\n+++ b/sub/src/lib.rs\n@@ -1 +1,2 @@\n pub fn ok() {}\n+pub fn hi() {}\n",
      truncated: false,
    });

    const { container } = render(<FilesTab session={session} />);
    fireEvent.click(await screen.findByText("lib.rs"));
    await screen.findByText("src/lib.rs");
    expect(container.querySelector('[data-code-line="1"]')?.textContent).toContain("pub fn ok()");

    fireEvent.click(screen.getByRole("button", { name: "Diff" }));
    await screen.findByText("+pub fn hi() {}");
    expect(screen.getByText("已暂存变更")).toBeTruthy();
    expect(diffSpy).toHaveBeenCalledWith(session.id, "sub/src/lib.rs", true);

    // 切回源码正常还原。
    fireEvent.click(screen.getByRole("button", { name: "源码" }));
    await waitFor(() =>
      expect(container.querySelector('[data-code-line="1"]')?.textContent).toContain("pub fn ok()"),
    );
  });

  it("Agent 由运行态结束回空闲态时静默刷新目录树 Git 状态", async () => {
    const session = { ...useMesh.getState().sessions[0]!, status: "running" as const };
    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.rs", path: "a.rs", is_dir: false, size: 10 }],
    });

    const { rerender } = render(<FilesTab session={session} />);
    await screen.findByText("a.rs");
    expect(listSpy).toHaveBeenCalledTimes(1);

    listSpy.mockResolvedValue({
      path: "",
      entries: [{ name: "a.rs", path: "a.rs", is_dir: false, size: 20, git_status: "M" }],
    });
    act(() => {
      rerender(<FilesTab session={{ ...session, status: "idle" }} />);
    });
    await waitFor(() => {
      expect(screen.getByText("a.rs").closest("button")?.getAttribute("data-git")).toBe("M");
    });
  });

  it("支持单子目录自动合并展开（Compact Folders）、点文件开关以及行内/预览一键插入 @路径", async () => {
    const session = useMesh.getState().sessions[0]!;
    const treeData: Record<string, FileEntry[]> = {
      "": [
        { name: ".gitignore", path: ".gitignore", is_dir: false, size: 12 },
        { name: "crates", path: "crates", is_dir: true, size: 0 },
      ],
      crates: [{ name: "server", path: "crates/server", is_dir: true, size: 0 }],
      "crates/server": [{ name: "src", path: "crates/server/src", is_dir: true, size: 0 }],
      "crates/server/src": [
        { name: "lib.rs", path: "crates/server/src/lib.rs", is_dir: false, size: 80 },
      ],
    };
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async (_sid, rel) => ({
      path: rel ?? "",
      entries: treeData[rel ?? ""] ?? [],
    }));
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue({
      path: "crates/server/src/lib.rs",
      content: "pub fn main() {}\n",
      truncated: false,
      binary: false,
      size: 17,
      mime_type: null,
      data_base64: null,
    });

    render(<FilesTab session={session} />);
    await screen.findByText(".gitignore");

    // 切换隐藏点文件开关。
    fireEvent.click(screen.getByTitle("隐藏点文件"));
    expect(screen.queryByText(".gitignore")).toBeNull();
    fireEvent.click(screen.getByTitle("显示隐藏文件"));
    expect(screen.getByText(".gitignore")).toBeTruthy();

    // 单击 crates 自动穿透展开单子目录链并合并为一行显示 crates / server / src。
    fireEvent.click(screen.getByText("crates"));
    await waitFor(() => expect(screen.getByText("crates / server / src")).toBeTruthy());
    expect(screen.getByText("lib.rs")).toBeTruthy();

    // 点击文件行快捷引用按钮，自动插入 @路径 到输入框。
    fireEvent.click(screen.getByRole("button", { name: "插入路径 crates/server/src/lib.rs" }));
    expect(useMesh.getState().composerInsert?.text).toBe("@crates/server/src/lib.rs");

    // 点击合并目录行一次折叠整条链。
    fireEvent.click(screen.getByText("crates / server / src"));
    expect(screen.queryByText("lib.rs")).toBeNull();
    expect(screen.getByText("crates")).toBeTruthy();
  });
});
