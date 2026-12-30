// 工作区套件（文件多格式渲染/图标、Git 分支与未提交 diff、进程树观测、官方额度页、服务日志与多题提问卡）回归测试。

import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { QuestionCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import * as workspace from "../src/state/workspace";
import { useMesh } from "../src/state/store";
import { HubServicePage } from "../src/views/settings/HubPages";
import { QuotaPopover } from "../src/views/sidebar/QuotaPopover";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { bootMockBridge } from "./fixtures/stubs";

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
    // 顶部工具栏保持精简：无引用入口，桌面端全屏与刷新/下载/复制归入「更多操作」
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

  it("TasksTab 展示会话进程树单行摘要，点击展开完整命令并可两步确认终止派生子进程", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, queryByText } = render(<TasksTab session={session} />);
    expect(queryByText("cargo test")).toBeNull();
    fireEvent.click(await findByText("会话进程树"));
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
    const { findByText } = render(<TasksTab session={session} />);
    await findByText("监控发布流水线");
    fireEvent.click(await findByText("日志"));
    await findByText(/正在监听 GitHub Actions 流水线/);
    fireEvent.click(await findByText("停止"));
    fireEvent.click(await findByText("确认停止"));
    await findByText("已停止");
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
      const row = owner?.parentElement?.parentElement;
      if (!row) throw new Error("任务缺少来源");
      expect(tree).not.toHaveBeenCalled();
      fireEvent.click(within(row).getByText("日志"));
      await waitFor(() => expect(logs).toHaveBeenCalledWith("child", "bg-demo01"));
      fireEvent.click(within(row).getByText("停止"));
      fireEvent.click(within(row).getByText("确认停止"));
      await waitFor(() => expect(stop).toHaveBeenCalledExactlyOnceWith("child", "bg-demo01"));
      await view.findByText("已停止");
      expect(view.getByText("运行中")).toBeTruthy();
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
            options: [
              { id: "o1", label: "Caddy" },
              { id: "o2", label: "Nginx" },
            ],
          },
          {
            id: "q-1",
            prompt: "包含哪些模块？",
            multi_select: true,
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
    expect(onAnswer).toHaveBeenCalledWith("1. Caddy\n2. Relay、Docs");
  });

  it("Markdown 对抗边界：Shell $$、嵌套 4 反引号围栏、引用块单行 $$、邻接公式与孤立 PUA", () => {
    const sample = [
      "当前 PID 是 $$，子进程是 $$；请用 ``` 包裹代码，公式 \\(a\\)$b$。",
      "````markdown\n```text\n演示 \\(a + b\\) 原文\n```\n````",
      "> 推导：\n> $$x = 1$$\n> 完毕",
      '前文 \uE200 重要结论保留，见 \uE200entity\uE202["code","`foo`"]\uE201 文档。',
    ].join("\n\n");
    const { container } = render(<Markdown text={sample} />);
    expect(container.querySelector(".katex-error")).toBeNull();
    expect(container.textContent).toContain("当前 PID 是 $$，子进程是 $$");
    expect(container.querySelector("pre code")?.textContent).toContain("演示 \\(a + b\\) 原文");
    expect(container.querySelectorAll("blockquote")).toHaveLength(1);
    expect(container.querySelector("blockquote .katex-display")).not.toBeNull();
    expect(container.textContent).toContain("重要结论保留");
    expect(container.textContent).toContain("foo");
    expect(container.textContent).not.toContain('"]');
  });
});
