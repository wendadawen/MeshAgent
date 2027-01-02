// Git 提交图布局与按需单文件 Diff、工作区套件（文件预览/未提交 Diff/进程树/后台任务/额度/服务日志/多题提问卡）回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { QuestionCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import type { GitCommitInfo } from "../src/protocol";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { HubServicePage } from "../src/views/settings/HubPages";
import { QuotaPopover } from "../src/views/sidebar/QuotaStrip";
import { FilesTab } from "../src/views/workspace/FilesTab";
import {
  buildBranchGroups,
  compactCommitRefs,
  layoutGitGraph,
} from "../src/views/workspace/gitGraph";
import { GitTab } from "../src/views/workspace/GitTab";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { testConnectedState } from "./fixtures/bridge";
import { bootMockBridge } from "./fixtures/stubs";

describe("Git 提交图布局与按需单文件 Diff", () => {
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
    const richHistory = [
      { ...history[0]!, refs: [longBranch, "origin/main"] },
      ...history.slice(1),
    ];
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
    expect(screen.queryByText("改动太多，只显示了前面一部分")).toBeNull();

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
});

describe("工作区套件、提问卡片与服务日志", () => {
  let stopBoot: (() => void) | null = null;
  let bridge: ReturnType<typeof createMockBridge> | null = null;

  beforeEach(async () => {
    const boot = await bootMockBridge({ mesh: { panels: {}, mode: "chat", quotas: [] } });
    bridge = boot.bridge;
    stopBoot = boot.stop;
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    stopBoot?.();
    stopBoot = null;
    bridge = null;
  });

  it("FilesTab 默认渲染 Markdown 预览，切源码后仅展示只读行号且不插入引用", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { container, findByText, getByRole, getByTitle, queryByRole, queryByText, queryByTitle } =
      render(<FilesTab session={session} />);
    fireEvent.click(await findByText("README.md"));
    await findByText("多端同步的 AI Agent 协作桌面与移动工作台。");
    expect(queryByRole("button", { name: "引用" })).toBeNull();
    expect(queryByText("引用")).toBeNull();
    fireEvent.click(getByTitle("更多操作"));
    fireEvent.click(getByRole("menuitem", { name: "全屏阅读" }));
    expect(getByTitle("退出全屏")).toBeTruthy();
    fireEvent.click(getByTitle("退出全屏"));
    fireEvent.click(getByTitle("更多操作"));
    await findByText("下载原文件");
    await findByText("复制全文");
    fireEvent.click(await findByText("源码"));
    await findByText("# MeshAgent");
    expect(queryByTitle("README.md:L1")).toBeNull();
    expect(queryByRole("button", { name: "1" })).toBeNull();
    const line1 = container.querySelector('[class*="lineNo"]');
    expect(line1?.tagName).toBe("SPAN");
    expect(line1?.textContent).toBe("1");
    fireEvent.click(line1!);
    expect(useMesh.getState().composerInsert).toBeNull();
  });

  it("GitTab 支持查看未提交改动 Diff 并通过更多菜单打开文件（不展示引用按钮）", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { container, findByRole, findByTitle, getByRole, getByTitle, queryByRole } = render(
      <GitTab session={session} />,
    );
    fireEvent.click(await findByRole("tab", { name: /改动\s*1/ }));
    fireEvent.click(await findByTitle("crates/server/src/lib.rs"));
    await waitFor(() => expect(container.textContent).toContain('+println!("updated");'));
    expect(queryByRole("button", { name: "引用" })).toBeNull();
    expect(queryByRole("button", { name: "打开文件" })).toBeNull();
    fireEvent.click(getByTitle("更多操作"));
    fireEvent.click(getByRole("menuitem", { name: "打开文件" }));
    expect(useMesh.getState().fileOpenRequest?.path).toBe("crates/server/src/lib.rs");
  });

  it("TasksTab 展示进程单行摘要，点击展开完整命令并可两步确认终止派生子进程", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, queryByText } = render(<TasksTab session={session} />);
    expect(queryByText("cargo test")).toBeNull();
    fireEvent.click(await findByText("进程"));
    await findByText("cargo test");
    expect(queryByText("cargo test -p mesh-server --lib")).toBeNull();
    fireEvent.click(await findByText("cargo test"));
    await findByText("cargo test -p mesh-server --lib");
    fireEvent.click(await findByText("终止"));
    fireEvent.click(await findByText("确认终止"));
    await waitFor(() => {
      expect(queryByText("cargo test")).toBeNull();
    });
  });

  it("TasksTab 展示托管后台任务、展开日志并支持两步确认停止", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, findByRole } = render(<TasksTab session={session} />);
    fireEvent.click(await findByText("监控发布流水线"));
    await findByText(/正在监听 GitHub Actions 流水线/);
    fireEvent.click(await findByRole("button", { name: "停止" }));
    fireEvent.click(await findByRole("button", { name: "确认停止" }));
    await findByRole("img", { name: "已停止" });
  });

  it("主会话汇总子任务，重名任务的停止与日志精确路由；进程树未展开时不扫描", async () => {
    const session = useMesh.getState().sessions[0]!;
    const child = { ...session, id: "child", title: "独立子会话", parent_id: session.id };
    useMesh.setState({ sessions: [session, child] });
    const tree = vi.spyOn(workspace, "listSessionProcessTree");
    const logs = vi.spyOn(workspace, "readBgTaskLog");
    const stop = vi.spyOn(workspace, "stopBgTask");
    try {
      const view = render(<TasksTab session={session} />);
      const owner = (await view.findAllByText("独立子会话"))[0];
      const row = owner?.parentElement?.parentElement?.parentElement;
      if (!row) throw new Error("任务缺少来源");
      expect(tree).not.toHaveBeenCalled();
      fireEvent.click(within(row).getByText("监控发布流水线"));
      await waitFor(() => expect(logs).toHaveBeenCalledWith("child", "bg-demo01"));
      fireEvent.click(within(row).getByRole("button", { name: "停止" }));
      fireEvent.click(within(row).getByRole("button", { name: "确认停止" }));
      await waitFor(() => expect(stop).toHaveBeenCalledExactlyOnceWith("child", "bg-demo01"));
      await view.findByRole("img", { name: "已停止" });
      expect(view.getByRole("img", { name: "运行中" })).toBeTruthy();
    } finally {
      tree.mockRestore();
      logs.mockRestore();
      stop.mockRestore();
    }
  });

  it("HubServicePage 可打开服务日志并查看内容", async () => {
    const { findByText } = render(<HubServicePage />);
    fireEvent.click(await findByText("查看"));
    await findByText(/MeshAgent Hub 已启动/);
  });

  it("QuotaPopover 经真实 bridge 首载与手动刷新，展示加载态且不发送排行请求", async () => {
    useMesh.setState({ quotas: [] });
    const rawInvoke = bridge!.invoke.bind(bridge);
    let release: (() => void) | null = null;
    const invokeSpy = vi.spyOn(bridge!, "invoke").mockImplementation(async (hubId, cmd) => {
      if (cmd.type === "probe_provider_quotas") {
        await new Promise<void>((resolve) => {
          release = resolve;
        });
      }
      return rawInvoke(hubId, cmd);
    });
    try {
      const view = render(<QuotaPopover currentProvider="codex" currentModel="gpt-5" />);
      await view.findByText("正在读取各 Agent 官方额度…");
      expect((view.getByRole("button", { name: "刷新中…" }) as HTMLButtonElement).disabled).toBe(
        true,
      );

      await waitFor(() => expect(release).not.toBeNull());
      await act(async () => {
        release?.();
        release = null;
      });
      await view.findByText("Claude Code");
      await view.findByText("首轮对话后同步");
      const refreshBtn = (await view.findByRole("button", { name: "刷新" })) as HTMLButtonElement;
      expect(refreshBtn.disabled).toBe(false);
      expect(view.queryByText("会话用量排行（近 7 天）")).toBeNull();
      expect(view.queryByText(useMesh.getState().sessions[0]!.title)).toBeNull();

      fireEvent.click(refreshBtn);
      await waitFor(() => {
        expect((view.getByRole("button", { name: "刷新中…" }) as HTMLButtonElement).disabled).toBe(
          true,
        );
        expect(release).not.toBeNull();
      });
      await act(async () => {
        release?.();
        release = null;
      });
      await waitFor(() =>
        expect((view.getByRole("button", { name: "刷新" }) as HTMLButtonElement).disabled).toBe(
          false,
        ),
      );

      const commandTypes = invokeSpy.mock.calls.map((c) => c[1].type);
      expect(commandTypes.filter((t) => t === "probe_provider_quotas")).toHaveLength(2);
      expect(commandTypes).not.toContain("session_usage_ranking");
    } finally {
      (release as (() => void) | null)?.();
      invokeSpy.mockRestore();
    }
  });

  it("QuestionCard 支持多题与多选组合提交", () => {
    const onAnswer = vi.fn();
    const { getByText } = render(
      <QuestionCard
        prompt="确认方案（共 2 题）"
        options={[]}
        items={[
          {
            id: "q-0",
            prompt: "选择部署方式",
            multi_select: false,
            required: false,
            allow_text: true,
            options: [
              { id: "o1", label: "Caddy" },
              { id: "o2", label: "Nginx" },
            ],
          },
          {
            id: "q-1",
            prompt: "包含哪些模块？",
            multi_select: true,
            required: false,
            allow_text: true,
            options: [
              { id: "o3", label: "Relay" },
              { id: "o4", label: "Docs" },
            ],
          },
        ]}
        answer={null}
        by="human"
        cancelled={false}
        onAnswer={onAnswer}
      />,
    );
    fireEvent.click(getByText("Caddy"));
    fireEvent.click(getByText("下一题"));
    fireEvent.click(getByText("Relay"));
    fireEvent.click(getByText("Docs"));
    fireEvent.click(getByText("提交回答"));
    expect(onAnswer).toHaveBeenCalledWith([
      { item_id: "q-0", option_ids: ["o1"], text: "" },
      { item_id: "q-1", option_ids: ["o3", "o4"], text: "" },
    ]);
  });

  it("Markdown 对抗边界：Shell $$、嵌套 4 反引号围栏、引用块单行 $$、邻接公式与孤立 PUA", async () => {
    const sample = [
      "当前 PID 是 $$，子进程是 $$；请用 ``` 包裹代码，公式 \\(a\\)$b$。",
      "````markdown\n```text\n演示 \\(a + b\\) 原文\n```\n````",
      "> 推导：\n> $$x = 1$$\n> 完毕",
      '前文 \uE200 重要结论保留，见 \uE200entity\uE202["code","`foo`"]\uE201 文档。',
    ].join("\n\n");
    const { container } = render(<Markdown text={sample} />);
    await waitFor(() =>
      expect(container.querySelector("blockquote .katex-display")).not.toBeNull(),
    );
    expect(container.querySelector(".katex-error")).toBeNull();
    expect(container.textContent).toContain("当前 PID 是 $$，子进程是 $$");
    expect(container.querySelector("pre code")?.textContent).toContain("演示 \\(a + b\\) 原文");
    expect(container.querySelectorAll("blockquote")).toHaveLength(1);
    expect(container.textContent).toContain("重要结论保留");
    expect(container.textContent).toContain("foo");
    expect(container.textContent).not.toContain('"]');
  });
});
