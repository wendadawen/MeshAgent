// 工作区文件树 VS Code 风格增强测试：Git 状态着色与冒泡、忽略置灰、缩进引导线、仅看改动筛选、全部折叠与预览直切 Diff。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { FileEntry } from "../src/state/types";
import { togglePanel } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { resolveCompactFolderChain } from "../src/views/workspace/filesTreeHelpers";
import { Workspace } from "../src/views/workspace/Workspace";
import { bootMockBridge } from "./fixtures/stubs";

describe("FilesTab Git 状态、筛选与单文件 Diff 预览", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    stopBoot = (await bootMockBridge({ mesh: { panels: {}, mode: "chat" } })).stop;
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
    // 文件树行不再显示大小，大小只在文件「⋯」菜单里。
    expect(screen.getByText("README.md")).toBeTruthy();
    expect(screen.queryByText("120 B")).toBeNull();

    // 开启「仅看 Git 改动」：隐藏干净与忽略项，自动展开含改动目录并渲染缩进引导线与角标。
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "仅看 Git 改动" }));
    await waitFor(() => expect(screen.getByText("app.ts")).toBeTruthy());
    expect(screen.getByText("new.ts")).toBeTruthy();
    expect(screen.queryByText("README.md")).toBeNull();
    expect(screen.queryByText("target")).toBeNull();
    expect(screen.queryByText("clean.ts")).toBeNull();

    const appRow = screen.getByText("app.ts").closest("button");
    expect(appRow?.getAttribute("data-git")).toBe("M");
    expect(appRow?.querySelector('[class*="gitBadge"]')?.textContent).toBe("M");
    expect(appRow?.getAttribute("data-depth")).toBe("1");

    // 点击「折叠全部目录」立即收起已展开子树。
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "折叠全部目录" }));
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
      source: "staged",
      has_unstaged: false,
      has_staged: true,
    });

    const { container } = render(<FilesTab session={session} />);
    fireEvent.click(await screen.findByText("lib.rs"));
    const headerPath = await screen.findByTitle("src/lib.rs");
    expect(headerPath.textContent).toBe("src/lib.rs");
    expect(container.querySelector('[data-code-line="1"]')?.textContent).toContain("pub fn ok()");

    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "查看 Diff" }));
    await waitFor(() => expect(container.textContent).toContain("+pub fn hi() {}"));
    expect(screen.getByText("已暂存变更")).toBeTruthy();
    expect(diffSpy).toHaveBeenCalledWith(session.id, "sub/src/lib.rs", {
      scope: "auto",
      pathInRepo: true,
      baseSha: undefined,
      headSha: undefined,
    });

    // 切回源码正常还原。
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "源码" }));
    await waitFor(() =>
      expect(container.querySelector('[data-code-line="1"]')?.textContent).toContain("pub fn ok()"),
    );
  });

  it("经由真实 Workspace 渲染时，store session.status 回合结束仍静默刷新目录树 Git 状态", async () => {
    const base = useMesh.getState().sessions[0]!;
    useMesh.setState({
      activeId: base.id,
      mode: "chat",
      sessions: useMesh
        .getState()
        .sessions.map((s) => (s.id === base.id ? { ...s, status: "running" as const } : s)),
    });
    togglePanel(base.id, false);

    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.rs", path: "a.rs", is_dir: false, size: 10 }],
    });

    render(<Workspace narrow={false} />);
    await screen.findByText("a.rs");
    expect(listSpy).toHaveBeenCalledTimes(1);

    // 仅变更 store 中 session.status（Workspace Panel memo 故意跳过 status 比较），FilesTab 仍应自动静默刷新。
    listSpy.mockResolvedValue({
      path: "",
      entries: [{ name: "a.rs", path: "a.rs", is_dir: false, size: 20, git_status: "M" }],
    });
    act(() => {
      useMesh.setState((state) => ({
        sessions: state.sessions.map((s) =>
          s.id === base.id ? { ...s, status: "idle" as const } : s,
        ),
      }));
    });
    await waitFor(() => {
      expect(screen.getByText("a.rs").closest("button")?.getAttribute("data-git")).toBe("M");
    });
    expect(listSpy).toHaveBeenCalledTimes(2);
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
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "隐藏点文件" }));
    expect(screen.queryByText(".gitignore")).toBeNull();
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "显示隐藏文件" }));
    expect(screen.getByText(".gitignore")).toBeTruthy();

    // 单击 crates 自动穿透展开单子目录链并合并为一行显示 crates / server / src。
    fireEvent.click(screen.getByText("crates"));
    await waitFor(() => expect(screen.getByText("crates / server / src")).toBeTruthy());
    expect(screen.getByText("lib.rs")).toBeTruthy();

    // 右键文件行，从菜单引用文件，自动插入 @路径 到输入框。
    fireEvent.contextMenu(screen.getByText("lib.rs"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "引用文件到输入框" }));
    expect(useMesh.getState().composerInsert?.text).toBe("@crates/server/src/lib.rs");

    // 点击合并目录行一次折叠整条链。
    fireEvent.click(screen.getByText("crates / server / src"));
    expect(screen.queryByText("lib.rs")).toBeNull();
    expect(screen.getByText("crates")).toBeTruthy();
  });

  it("refreshOpenDirs 限制并发池上限为 4，且按顺序完成所有已展开目录刷新", async () => {
    const session = useMesh.getState().sessions[0]!;
    const dirs = Array.from({ length: 10 }, (_, i) => `d${i}`);
    const rootEntries: FileEntry[] = dirs.map((name) => ({
      name,
      path: name,
      is_dir: true,
      size: 0,
    }));

    let gateRefresh = false;
    let inFlight = 0;
    let maxInFlight = 0;
    const pending: Array<() => void> = [];

    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid, rel) => {
        const key = rel ?? "";
        const entries =
          key === ""
            ? rootEntries
            : [{ name: `${key}.ts`, path: `${key}/${key}.ts`, is_dir: false, size: 10 }];
        if (!gateRefresh) return { path: key, entries };
        inFlight += 1;
        maxInFlight = Math.max(maxInFlight, inFlight);
        await new Promise<void>((resolve) => {
          pending.push(() => {
            inFlight -= 1;
            resolve();
          });
        });
        return { path: key, entries };
      });

    render(<FilesTab session={session} />);
    await screen.findByText("d0");
    for (const d of dirs) {
      fireEvent.click(screen.getByText(d));
      await screen.findByText(`${d}.ts`);
    }

    listSpy.mockClear();
    gateRefresh = true;
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新目录" }));

    await waitFor(() => expect(pending.length).toBe(4));
    expect(maxInFlight).toBeLessThanOrEqual(4);
    expect(listSpy).toHaveBeenCalledTimes(4);

    while (pending.length > 0 || listSpy.mock.calls.length < 11) {
      await act(async () => {
        const batch = pending.splice(0, pending.length);
        for (const release of batch) release();
        await Promise.resolve();
      });
    }
    expect(maxInFlight).toBeLessThanOrEqual(4);
    expect(listSpy).toHaveBeenCalledTimes(11);
  });

  it("目录树与单子目录折叠链全面防环，遇到循环路径不栈溢出也不无限拉取", async () => {
    const a: FileEntry = { name: "a", path: "a", is_dir: true, size: 0 };
    const b: FileEntry = { name: "b", path: "b", is_dir: true, size: 0 };
    const cyclicTree: Record<string, FileEntry[]> = { "": [a], a: [b], b: [a] };

    // 纯辅助函数防环：a -> b -> a 在回到已访问节点前止步；预置祖先集中已含 a 时立刻返回。
    const compact = resolveCompactFolderChain(
      a,
      cyclicTree,
      { a: true, b: true },
      { dirtyOnly: false, showHidden: true },
      new Set([""]),
    );
    expect(compact.chain.map((item) => item.path)).toEqual(["a", "b"]);
    const blocked = resolveCompactFolderChain(
      a,
      cyclicTree,
      { a: true, b: true },
      { dirtyOnly: false, showHidden: true },
      new Set(["a"]),
    );
    expect(blocked.chain.map((item) => item.path)).toEqual(["a"]);

    // 真实组件点击展开循环目录：自动停止且界面稳定渲染 a / b。
    const session = useMesh.getState().sessions[0]!;
    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid, rel) => ({
        path: rel ?? "",
        entries: cyclicTree[rel ?? ""] ?? [],
      }));
    render(<FilesTab session={session} />);
    fireEvent.click(await screen.findByText("a"));
    await waitFor(() => expect(screen.getByText("a / b")).toBeTruthy());
    expect(listSpy.mock.calls.length).toBeLessThanOrEqual(4);
  });

  it("刷新清理已折叠旧缓存、静默移除已删展开目录，且仅看改动不强标超预算目录与文件变干净立即清脏标", async () => {
    const session = useMesh.getState().sessions[0]!;
    useMesh.setState({ toasts: [] });
    let srcFile = "old.ts";
    let goneDeleted = false;
    let aDirty = true;

    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid, rel) => {
        if (!rel) {
          return {
            path: "",
            entries: [
              { name: "src", path: "src", is_dir: true, size: 0 },
              ...(goneDeleted ? [] : [{ name: "gone", path: "gone", is_dir: true, size: 0 }]),
              {
                name: "a.rs",
                path: "a.rs",
                is_dir: false,
                size: 10,
                ...(aDirty ? { git_status: "M" } : {}),
              },
            ],
          };
        }
        if (rel === "src") {
          return {
            path: "src",
            entries: [{ name: srcFile, path: `src/${srcFile}`, is_dir: false, size: 5 }],
          };
        }
        if (rel === "gone") {
          if (goneDeleted) throw { code: "path_not_found", detail: "目录已删除" };
          return {
            path: "gone",
            entries: [{ name: "x.ts", path: "gone/x.ts", is_dir: false, size: 5 }],
          };
        }
        return { path: rel, entries: [] };
      });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue({
      path: "a.rs",
      content: "fn main() {}\n",
      truncated: false,
      binary: false,
      size: 13,
      mime_type: null,
      data_base64: null,
    });

    render(<FilesTab session={session} />);
    fireEvent.click(await screen.findByText("src"));
    await screen.findByText("old.ts");
    fireEvent.click(screen.getByText("gone"));
    await screen.findByText("x.ts");

    // 折叠 src 后变更后端内容并删除 gone，点击刷新：src 旧缓存被清、gone 静默移除不弹 Toast。
    fireEvent.click(screen.getByText("src"));
    srcFile = "fresh.ts";
    goneDeleted = true;
    listSpy.mockClear();
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新目录" }));
    await waitFor(() => expect(screen.queryByText("gone")).toBeNull());
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 再次刷新不再请求已移除的 gone；重新展开 src 拿到新文件 fresh.ts。
    listSpy.mockClear();
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "刷新目录" }));
    await waitFor(() => expect(listSpy).toHaveBeenCalledWith(session.id, null));
    expect(listSpy.mock.calls.some(([, rel]) => rel === "gone")).toBe(false);
    fireEvent.click(screen.getByText("src"));
    await screen.findByText("fresh.ts");
    expect(screen.queryByText("old.ts")).toBeNull();

    // 打开脏文件 a.rs 显示脏标并在更多菜单提供查看 Diff；变干净后刷新预览立即清除脏标与查看 Diff。
    fireEvent.click(screen.getByText("a.rs"));
    await waitFor(() =>
      expect(document.querySelector('[class*="gitChip"]')?.textContent).toBe("M"),
    );
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.getByRole("menuitem", { name: "查看 Diff" })).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    aDirty = false;
    // 经由会话由忙转闲触发目录静默刷新更新 tree，再点预览「刷新」验证脏标与查看 Diff 被清除。
    act(() => {
      useMesh.setState((state) => ({
        sessions: state.sessions.map((s) =>
          s.id === session.id ? { ...s, status: "running" as const } : s,
        ),
      }));
    });
    act(() => {
      useMesh.setState((state) => ({
        sessions: state.sessions.map((s) =>
          s.id === session.id ? { ...s, status: "idle" as const } : s,
        ),
      }));
    });
    await waitFor(() => expect(listSpy).toHaveBeenCalled());
    fireEvent.click(screen.getByTitle("更多操作"));
    fireEvent.click(await screen.findByText("刷新"));
    await waitFor(() => expect(document.querySelector('[class*="gitChip"]')).toBeNull());
    fireEvent.click(screen.getByTitle("更多操作"));
    expect(screen.queryByRole("menuitem", { name: "查看 Diff" })).toBeNull();
  });

  it("仅看改动超出 MAX_DIRTY_AUTO_FETCH 预算时，绝不对未拉取目录强标展开", async () => {
    const session = useMesh.getState().sessions[0]!;
    const dirs = Array.from({ length: 24 }, (_, i) => `m${i}`);
    const fetched = new Set<string>();
    vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async (_sid, rel) => {
      if (!rel) {
        return {
          path: "",
          entries: dirs.map((name) => ({
            name,
            path: name,
            is_dir: true,
            size: 0,
            git_status: "M",
          })),
        };
      }
      fetched.add(rel);
      return {
        path: rel,
        entries: [
          { name: `${rel}.rs`, path: `${rel}/${rel}.rs`, is_dir: false, size: 8, git_status: "M" },
        ],
      };
    });

    render(<FilesTab session={session} />);
    await screen.findByText("m0");
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "仅看 Git 改动" }));

    await waitFor(() => expect(screen.getByText("m19.rs")).toBeTruthy());
    expect(fetched.size).toBe(20);
    expect(fetched.has("m20")).toBe(false);
    expect(screen.queryByText("m20.rs")).toBeNull();

    // 未在预算内拉取的 m20 仍处于折叠态，点击一次即可正常展开并加载其子项。
    fireEvent.click(screen.getByText("m20"));
    await screen.findByText("m20.rs");
  });
});
