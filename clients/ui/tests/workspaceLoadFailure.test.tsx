// Git 与文件树读取失败：原因和「重试」写在列表位置，不弹提示。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession } from "./fixtures/domain";

const session = testSession({ id: "s1", cwd: "/repo" });

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("工作区读取失败", () => {
  it("Git 读取失败不冒充空仓库，重试成功后恢复列表", async () => {
    const load = vi
      .spyOn(workspace, "loadGitGraph")
      .mockRejectedValueOnce({ code: "workspace", detail: "index.lock 被占用" })
      .mockResolvedValue({ branch: "main", dirty_files: [], branches: [], commits: [] });

    render(<GitTab session={session} />);
    expect((await screen.findByRole("alert")).textContent).toContain("index.lock 被占用");
    expect(screen.queryByText("暂无提交记录")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText("暂无提交记录")).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(load).toHaveBeenCalledTimes(2);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("不是 Git 目录时只说明原因，不给重试", async () => {
    vi.spyOn(workspace, "loadGitGraph").mockRejectedValue({
      code: "workspace",
      detail: "当前目录不是 Git 仓库",
    });

    render(<GitTab session={session} />);
    expect((await screen.findByRole("alert")).textContent).toBe("这个目录没有用 Git");
    expect(screen.queryByRole("button", { name: "重试" })).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("翻页失败只在列表底部提示一次，不另发重读", async () => {
    const commits = Array.from({ length: 80 }, (_, i) => ({
      sha: String(i).padStart(40, "0"),
      short_sha: String(i).padStart(7, "0"),
      parents: [],
      refs: [],
      author: "Alice",
      timestamp: 1_700_000_000 - i,
      message: `commit ${i}`,
    }));
    const page = { branch: "main", dirty_files: [], branches: [], commits };
    const load = vi
      .spyOn(workspace, "loadGitGraph")
      .mockResolvedValueOnce(page)
      .mockRejectedValueOnce({ code: "workspace", detail: "读取超时" })
      .mockResolvedValue(page);

    render(<GitTab session={session} />);
    fireEvent.click(await screen.findByRole("button", { name: "加载更多" }));
    expect((await screen.findByRole("alert")).textContent).toContain("读取超时");
    await act(async () => undefined);
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(load).toHaveBeenCalledTimes(2);

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect(load.mock.calls.map((call) => call[1])).toEqual([80, 140, 140]);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("展开提交读取失败时保持展开，原处重试", async () => {
    const commit = {
      sha: "a".repeat(40),
      short_sha: "aaaaaaa",
      parents: [],
      refs: [],
      author: "Alice",
      timestamp: 1_700_000_000,
      message: "feat: first",
    };
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      branches: [],
      commits: [commit],
    });
    const load = vi
      .spyOn(workspace, "loadGitCommit")
      .mockRejectedValue({ code: "workspace", detail: "对象损坏" });

    render(<GitTab session={session} />);
    fireEvent.click(await screen.findByRole("button", { name: /feat: first/ }));
    expect((await screen.findByRole("alert")).textContent).toContain("对象损坏");
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() => expect(load).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("文件树根目录和子目录读取失败都在原处重试", async () => {
    const list = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockRejectedValueOnce({ code: "workspace", detail: "读不了根目录" })
      .mockResolvedValueOnce({
        path: "",
        entries: [{ name: "src", path: "src", is_dir: true, size: 0 }],
      })
      .mockRejectedValueOnce({ code: "workspace", detail: "读不了 src" })
      .mockResolvedValue({
        path: "src",
        entries: [{ name: "a.ts", path: "src/a.ts", is_dir: false, size: 1 }],
      });

    render(<FilesTab session={session} />);
    expect((await screen.findByRole("alert")).textContent).toContain("读不了根目录");
    fireEvent.click(screen.getByRole("button", { name: "重试" }));

    fireEvent.click(await screen.findByRole("treeitem", { name: /src/ }));
    expect((await screen.findByRole("alert")).textContent).toBe("读不了 src");
    fireEvent.click(screen.getByRole("button", { name: /重试/ }));
    expect(await screen.findByRole("treeitem", { name: /a\.ts/ })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(list).toHaveBeenCalledTimes(4);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("打开文件失败后重试，仍按原来的行号打开", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "readWorkspaceFile")
      .mockRejectedValueOnce({ code: "workspace", detail: "读取超时" })
      .mockResolvedValue(testFile("a.ts", "one\ntwo\nthree"));

    openWorkspaceFile("s1", "a.ts", 3);
    const { container } = render(<FilesTab session={session} />);
    fireEvent.click(await screen.findByRole("button", { name: "重试" }));
    await waitFor(() =>
      expect(container.querySelector('[data-code-line="3"]')?.className).toMatch(/codeLineHit/),
    );
  });

  it("单文件差异重试仍读原来那个文件，它已经没有改动就如实显示", async () => {
    useMesh.setState({ sessions: [session] });
    const page = { branch: "main", branches: [], commits: [] };
    const dirty = (path: string) => ({
      ...page,
      dirty_files: [{ path, status: "M", staged: false }],
    });
    vi.spyOn(workspace, "loadGitGraph")
      .mockResolvedValueOnce(dirty("a.ts"))
      .mockResolvedValue(dirty("b.ts"));
    const diff = vi
      .spyOn(workspace, "loadGitDiff")
      .mockRejectedValueOnce({ code: "workspace", detail: "读取超时" })
      .mockResolvedValue({
        diff: "",
        truncated: false,
        source: "empty",
        has_unstaged: false,
        has_staged: false,
      });

    render(<GitTab session={session} />);
    fireEvent.click(await screen.findByTitle("a.ts"));
    await screen.findByRole("button", { name: "重试" });
    // 回合结束的自动刷新把它移出改动列表，详情还开着。
    act(() => useMesh.setState({ sessions: [{ ...session, status: "running" }] }));
    act(() => useMesh.setState({ sessions: [session] }));
    await waitFor(() => expect(workspace.loadGitGraph).toHaveBeenCalledTimes(2));
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText("无文本差异")).toBeTruthy();
    expect(diff.mock.calls.map((call) => call[1])).toEqual(["a.ts", "a.ts"]);
  });
});
