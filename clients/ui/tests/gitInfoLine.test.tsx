// Git 三个子页的分支信息行。

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession } from "./fixtures/domain";

const BRANCH = "fix/updater-resume-and-collab-rail";
const line = (box: HTMLElement) => box.querySelector("[data-git-info]")?.textContent;
const current = { name: BRANCH, current: true, remote: false, ahead: 3, behind: 1 };

describe("GitTab 分支信息行", () => {
  beforeEach(() => {
    resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    useMesh.setState({ sessions: [] });
  });

  it("改动页：分支名、上下游与总增删，两边都有改动时分成两组", async () => {
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: BRANCH,
      dirty_files: [
        { path: "both.ts", status: "M", staged: true, additions: 100, deletions: 20 },
        { path: "both.ts", status: "M", staged: false, additions: 20, deletions: 10 },
        { path: "logo.png", status: "?", staged: false },
      ],
      branches: [{ ...current, upstream: `origin/${BRANCH}` }],
      commits: [],
    });
    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    await screen.findByTitle("logo.png");
    // 页签按文件数算，同一文件两边都改只算一个。
    expect(screen.getByRole("tab", { name: "改动 2 个文件" }).textContent).toBe("改动2");
    expect(line(container)).toBe(`${BRANCH}↑3↓1+120−30`);
    expect(
      screen.getByTitle(`3 个提交未推送到 origin/${BRANCH}，origin/${BRANCH} 上有 1 个提交未拉取`),
    ).toBeTruthy();
    const name = screen.getByRole("button", { name: BRANCH });
    fireEvent.click(name);
    expect(name.getAttribute("aria-expanded")).toBe("true");

    const rows = () => screen.getAllByTitle("both.ts").map((row) => row.textContent);
    expect(rows()).toEqual(["Mboth.ts+100−20", "Mboth.ts+20−10"]);
    expect(screen.getByTitle("logo.png").textContent).toBe("?logo.png");
    fireEvent.click(screen.getByRole("button", { name: /^已暂存/ }));
    expect(rows()).toEqual(["Mboth.ts+20−10"]);
    expect(screen.getByRole("button", { name: /^未暂存\s*2$/ })).toBeTruthy();
  });

  it("只有已暂存时不分组，在信息行写明；没有上游显示未推送，分离 HEAD 显示短哈希", async () => {
    const staged = [{ path: "a.ts", status: "A", staged: true, additions: 1, deletions: 0 }];
    const graph = vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: BRANCH,
      dirty_files: staged,
      branches: [{ ...current, ahead: 0, behind: 0 }],
      commits: [],
    });
    const first = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    await screen.findByTitle("a.ts");
    expect(line(first.container)).toBe(`${BRANCH}未推送已暂存+1`);
    expect(screen.queryByRole("button", { name: /^已暂存/ })).toBeNull();
    first.unmount();

    graph.mockResolvedValue({
      branch: null,
      detached_sha: "a1b2c3d",
      dirty_files: staged,
      branches: [],
      commits: [],
    });
    const second = render(<GitTab session={testSession({ id: "s2", cwd: "/repo2" })} />);
    await screen.findByTitle("a.ts");
    expect(line(second.container)).toBe("a1b2c3d已暂存+1");
  });
});

const commit = (sha: string, author: string, unpushed?: boolean) => ({
  sha: sha.repeat(40),
  short_sha: sha.repeat(8),
  parents: [],
  author,
  timestamp: Date.now() - 60_000,
  message: `提交 ${sha}`,
  refs: [],
  unpushed,
});
const branches = [
  { ...current, ahead: 1, behind: 0, upstream: `origin/${BRANCH}` },
  { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
];
const compared = {
  current_branch: BRANCH,
  base_ref: "main",
  commit_count: 42,
  behind_count: 3,
  files: [{ path: "src/a.ts", status: "M", additions: 24726, deletions: 15990 }],
  diff: "",
  truncated: false,
};

describe("GitTab 提交页信息行", () => {
  beforeEach(() => {
    resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: BRANCH,
      dirty_files: [],
      branches,
      commits: [commit("a", "甲", true), commit("b", "乙")],
      total_commits: 1642,
    });
    vi.spyOn(workspace, "loadGitCompare").mockResolvedValue(compared);
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("分支、未推送数与比基线多出的提交同一行，点最后一句进入对比", async () => {
    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    const ahead = await screen.findByRole("button", { name: "比 main 多 42 个提交 · 少 3 个" });
    expect(line(container)).toBe(`${BRANCH}↑1比 main 多 42 个提交 · 少 3 个`);
    // 大数缩写，悬停与无障碍标签给准确数字。
    const tab = screen.getByRole("tab", { name: "提交 1642 个" });
    expect([tab.textContent, tab.title]).toEqual(["提交1.6k", "提交 1642 个"]);
    expect(screen.getByRole("tab", { name: "对比 1 个文件" }).textContent).toBe("对比1");
    // 未推送写进悬停说明，不加文字标签；有两位作者时行内带作者。
    expect(screen.getByRole("button", { name: /提交 a/ }).title).toContain("未推送");
    expect(screen.getByRole("button", { name: /提交 b/ }).title).not.toContain("未推送");
    expect(screen.getByRole("button", { name: /提交 a/ }).textContent).toContain("甲");
    expect(container.querySelectorAll('[class*="hollow"]')).toHaveLength(1);
    fireEvent.click(ahead);
    expect(screen.getByRole("tab", { selected: true }).textContent).toContain("对比");
  });
});

describe("GitTab 对比页信息行", () => {
  beforeEach(() => {
    resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("基线、提交数差与总增删，「提交 N」默认收起、展开才按范围读取", async () => {
    const graph = vi
      .spyOn(workspace, "loadGitGraph")
      .mockImplementation(async (_sid, _limit, _branch, _search, baseRef) => ({
        branch: BRANCH,
        dirty_files: [],
        branches,
        commits: baseRef ? [commit("c", "甲")] : [],
      }));
    vi.spyOn(workspace, "loadGitCompare").mockResolvedValue(compared);
    vi.spyOn(workspace, "loadGitCommit").mockResolvedValue({
      ...commit("c", "甲"),
      files: [{ path: "in-commit.ts", status: "M", additions: 1, deletions: 0 }],
      diff: "",
      truncated: false,
    });
    const { container } = render(<GitTab session={testSession({ id: "s1", cwd: "/repo" })} />);
    fireEvent.click(await screen.findByRole("tab", { name: /^对比/ }));
    expect(line(container)).toBe("←main多 42 个提交 · 少 3 个+24726−15990");
    expect(graph).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: /^提交\s*42$/ }));
    fireEvent.click(await screen.findByRole("button", { name: /提交 c/ }));
    expect(graph).toHaveBeenLastCalledWith("s1", 80, null, null, "main");
    expect(await screen.findByTitle("in-commit.ts")).toBeTruthy();
    // 仍在对比页，改动文件树照旧在下面。
    expect(screen.getByRole("tab", { selected: true }).textContent).toContain("对比");
    expect(screen.getByTitle("src/a.ts")).toBeTruthy();
  });
});
