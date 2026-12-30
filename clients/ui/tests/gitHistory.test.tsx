import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { GitCommitInfo } from "../src/protocol";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import {
  buildBranchGroups,
  compactCommitRefs,
  layoutGitGraph,
} from "../src/views/workspace/gitGraph";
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

it("列表以单行标题为主，完整展示长分支名不截断，分支经过其他提交时不断线，点击就地展开变更文件面板", async () => {
  const longBranch = "feature/team/very-long-workspace-branch-name";
  const richHistory = [{ ...history[0]!, refs: [longBranch, "origin/main"] }, ...history.slice(1)];
  vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
    branch: longBranch,
    branches: [],
    dirty_files: [],
    commits: richHistory,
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
    model: "gpt-5",
  });
  render(<GitTab session={session} />);
  const topic = await screen.findByRole("button", { name: /提交 topic/ });
  expect(screen.queryByText("干净")).toBeNull();
  // 完整展示多个长分支名，不折叠为 +1
  const merge = screen.getByRole("button", { name: /提交 merge/ });
  expect(within(merge).getByText(longBranch)).toBeTruthy();
  expect(within(merge).getByText("origin/main")).toBeTruthy();
  expect(screen.queryByText("+1")).toBeNull();
  expect(topic.title).toContain("测试作者");
  expect(topic.querySelectorAll("svg path").length).toBeGreaterThan(1);
  expect(merge.querySelector("svg")?.querySelectorAll("circle")).toHaveLength(2);
  fireEvent.click(topic);
  const detailMsg = await screen.findByText("主题分支完整说明");
  expect(open).toHaveBeenCalledWith("git-view", "topic");
  const panel = detailMsg.closest('[data-commit-files="topic"]');
  expect(panel).toBeTruthy();
  expect(within(panel as HTMLElement).getByText(/测试作者/)).toBeTruthy();
  expect(within(panel as HTMLElement).getByText("修改了 0 个文件")).toBeTruthy();
  // 再次点击同一提交行收起展开面板
  fireEvent.click(topic);
  expect(screen.queryByText("主题分支完整说明")).toBeNull();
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

it("点击提交先就地展示变更文件数量与清单，点选文件再按需拉取单文件 Diff 并缓存", async () => {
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
        diff: "",
        truncated: false,
      };
    });
  const session = makeSession({
    id: "git-trunc",
    title: "项目",
    provider: "codex",
    model: "gpt-5",
  });
  const { container } = render(<GitTab session={session} />);
  fireEvent.click(await screen.findByRole("button", { name: /提交 big1/ }));
  expect(await screen.findByText("修改了 2 个文件")).toBeTruthy();
  expect(screen.getByText("report.html")).toBeTruthy();
  expect(screen.getByText("工作日志.md")).toBeTruthy();
  expect(container.textContent).not.toContain("+新增日志行");

  fireEvent.click(screen.getByTitle("docs/dev/工作日志.md"));
  await waitFor(() => expect(container.textContent).toContain("+新增日志行"));
  expect(loadCommit).toHaveBeenCalledWith("git-trunc", "big1", "docs/dev/工作日志.md");
  // 单文件本身未截断时，不显示误导性的“前 256 KB”标签。
  expect(screen.queryByText("Diff（前 256 KB）")).toBeNull();

  // 返回提交图列表后该提交仍保持展开，再次点选同一文件直接命中缓存不重复请求。
  fireEvent.click(screen.getByTitle("返回"));
  expect(screen.getByText("修改了 2 个文件")).toBeTruthy();
  fireEvent.click(screen.getByTitle("docs/dev/工作日志.md"));
  await waitFor(() => expect(container.textContent).toContain("+新增日志行"));
  expect(loadCommit).toHaveBeenCalledTimes(2);
});

it("分支下拉去掉误导星号并归入次级当前标注，同提交本地与远程同名引用合并单行展示", () => {
  const groups = buildBranchGroups(
    [
      { name: "personal/dev-a3b", current: true, remote: false, ahead: 1, behind: 0 },
      { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
    ],
    "personal/dev-a3b",
  );
  const local = groups.find((g) => g.label.startsWith("本地分支"));
  expect(local?.options[0]).toEqual({
    value: "personal/dev-a3b",
    label: "personal/dev-a3b",
    meta: "当前 · ↑1",
  });

  expect(
    compactCommitRefs([
      "personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni",
      "origin/personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni",
      "origin/main",
    ]),
  ).toEqual([
    {
      key: "personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni",
      label: "personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni",
      remote: "origin",
      title:
        "personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni · origin/personal/wendadawen/dev-v0.34.0-kunlun-a3b-omni",
    },
    {
      key: "origin/main",
      label: "origin/main",
      remote: undefined,
      title: "origin/main",
    },
  ]);
});
