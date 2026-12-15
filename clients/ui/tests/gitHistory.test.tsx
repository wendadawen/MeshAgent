import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { GitCommitInfo } from "../src/protocol";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { layoutGitGraph } from "../src/views/workspace/gitGraph";
import { GitTab } from "../src/views/workspace/GitTab";
import { testConnectedState } from "./fixtures/bridge";

const commit = (sha: string, ...parents: string[]): GitCommitInfo => ({
  sha,
  short_sha: sha,
  message: `提交 ${sha}`,
  parents,
  author: "测试作者",
  timestamp: 1,
  refs: [],
});
const history = [
  commit("merge", "base", "topic"),
  commit("topic", "root"),
  commit("base", "root"),
  commit("root"),
];

beforeEach(() => {
  useMesh.setState({ connection: testConnectedState("hub", "Hub") });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it("列表以单行标题为主，分支经过其他提交时不断线，点击后仍可看完整详情", async () => {
  vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
    branch: "main",
    branches: [],
    dirty_files: [],
    commits: history,
  });
  const open = vi.spyOn(workspace, "loadGitCommit").mockResolvedValue({
    ...commit("topic", "root"),
    message: "主题分支完整说明",
    files: [],
    diff: "",
    truncated: false,
  });
  const session = makeSession({
    id: "git-view",
    title: "项目",
    provider: "codex",
    model: "gpt-5.6-sol",
  });
  render(<GitTab session={session} />);
  const topic = await screen.findByRole("button", { name: /提交 topic/ });
  expect(screen.queryByText("干净")).toBeNull();
  expect(topic.title).toContain("测试作者");
  expect(topic.querySelectorAll("svg path").length).toBeGreaterThan(1);
  const merge = screen.getByRole("button", { name: /提交 merge/ });
  expect(merge.querySelectorAll("circle")).toHaveLength(2);
  fireEvent.click(topic);
  const detailMsg = await screen.findByText("主题分支完整说明");
  expect(open).toHaveBeenCalledWith("git-view", "topic");
  const detailRoot = detailMsg.closest('[class*="root"]');
  expect(detailRoot).toBeTruthy();
  expect(detailRoot?.hasAttribute("hidden")).toBe(false);
  expect(within(detailRoot as HTMLElement).getByText(/测试作者/)).toBeTruthy();
});

it("主线直通，支线颜色跨行保持到共同父节点", () => {
  const rows = layoutGitGraph(history);
  const [merge, topic, base, root] = [rows[0]!, rows[1]!, rows[2]!, rows[3]!];
  expect(merge.edges).toEqual([
    { from: 0, to: 0, color: merge.color, part: "out" },
    { from: 0, to: 1, color: topic.color, part: "out" },
  ]);
  expect(topic.color).not.toBe(merge.color);
  expect(base.color).toBe(merge.color);
  expect(base.edges).toContainEqual({ from: 1, to: 1, color: topic.color, part: "through" });
  expect(root.edges).toEqual([
    { from: 0, to: 0, color: merge.color, part: "in" },
    { from: 1, to: 0, color: topic.color, part: "in" },
  ]);
});

it("筛选缺失第一父提交时不误连主线，其他父提交独立分叉", () => {
  const rows = layoutGitGraph([
    commit("tip", "missing", "second", "third"),
    commit("unrelated", "omitted"),
    commit("second"),
    commit("third"),
  ]);
  const [tip, unrelated, second, third] = [rows[0]!, rows[1]!, rows[2]!, rows[3]!];
  expect(tip.edges.map((edge) => edge.to)).toEqual([1, 2]);
  expect(unrelated.edges.every((edge) => edge.part === "through")).toBe(true);
  expect(second.lane).toBe(1);
  expect(third.lane).toBe(2);
});

it("整次提交 Diff 被前排大文件截断时，点选后续文件按单文件单独拉取并缓存", async () => {
  vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
    branch: "main",
    branches: [],
    dirty_files: [],
    commits: [commit("big1", "root")],
  });
  const loadCommit = vi
    .spyOn(workspace, "loadGitCommit")
    .mockImplementation(async (_sid, sha, path) => {
      if (path === "docs/dev/工作日志.md") {
        return {
          ...commit(sha, "root"),
          files: [],
          diff: "diff --git a/docs/dev/工作日志.md b/docs/dev/工作日志.md\n@@ -1 +1,2 @@\n+新增日志行\n",
          truncated: false,
        };
      }
      return {
        ...commit(sha, "root"),
        message: "含大 HTML 的提交",
        files: [
          { path: "docs/report.html", status: "M", additions: 199, deletions: 283 },
          { path: "docs/dev/工作日志.md", status: "M", additions: 6, deletions: 0 },
        ],
        diff: "diff --git a/docs/report.html b/docs/report.html\n+<html>huge...",
        truncated: true,
      };
    });
  const session = makeSession({
    id: "git-trunc",
    title: "项目",
    provider: "codex",
    model: "gpt-5.6-sol",
  });
  render(<GitTab session={session} />);
  fireEvent.click(await screen.findByRole("button", { name: /提交 big1/ }));
  expect(await screen.findByText("Diff（前 256 KB）")).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: /工作日志\.md/ }));
  expect(await screen.findByText("+新增日志行")).toBeTruthy();
  expect(loadCommit).toHaveBeenCalledWith("git-trunc", "big1", "docs/dev/工作日志.md");
  // 单文件本身未截断时，不显示误导性的“前 256 KB”标签。
  expect(screen.getByText("Diff")).toBeTruthy();
  expect(screen.queryByText("Diff（前 256 KB）")).toBeNull();

  // 切回查看全部再点同一文件，直接命中缓存不重复请求。
  fireEvent.click(screen.getByRole("button", { name: "查看全部" }));
  expect(screen.getByText("Diff（前 256 KB）")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /工作日志\.md/ }));
  expect(await screen.findByText("+新增日志行")).toBeTruthy();
  expect(loadCommit).toHaveBeenCalledTimes(2);
});
