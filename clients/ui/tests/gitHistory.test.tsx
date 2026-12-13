import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { GitCommitInfo } from "../src/protocol";
import * as workspace from "../src/state/workspace";
import { layoutGitGraph } from "../src/views/workspace/gitGraph";
import { GitTab } from "../src/views/workspace/GitTab";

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
  expect(await screen.findByText("主题分支完整说明")).toBeTruthy();
  expect(open).toHaveBeenCalledWith("git-view", "topic");
  expect(screen.getByText(/测试作者/)).toBeTruthy();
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
