// 工作区套件（文件多格式渲染/图标、Git 分支与未提交 diff、进程树观测、宿主机 Chrome 实况、用量排行、服务日志与多题提问卡）回归测试。

import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { QuestionCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { HubServicePage } from "../src/views/settings/HubPages";
import { UsagePage } from "../src/views/settings/UsagePage";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { ProcessesTab } from "../src/views/workspace/ProcessesTab";
import { WebTab } from "../src/views/workspace/WebTab";

describe("工作区套件、提问卡片与服务日志", () => {
  let stopBoot: (() => void) | null = null;

  beforeEach(async () => {
    const bridge = createMockBridge();
    stopBoot = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
  });

  afterEach(() => {
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("FilesTab 默认渲染 Markdown 预览，切源码后点击行号可插入引用且无冗长提示语", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, getByTitle, queryByText } = render(<FilesTab session={session} />);
    fireEvent.click(await findByText("README.md"));
    await findByText("多端同步的 AI Agent 协作桌面与移动工作台。");
    expect(queryByText(/点击左侧行号可快速插入/)).toBeNull();
    fireEvent.click(await findByText("源码"));
    const line1 = await waitFor(() => getByTitle("README.md:L1"));
    fireEvent.click(line1);
    const ins = useMesh.getState().composerInsert;
    expect(ins?.sessionId).toBe(session.id);
    expect(ins?.text).toContain("README.md:L1");
  });

  it("GitTab 支持查看未提交改动 Diff 以及单次提交详情", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText } = render(<GitTab session={session} />);
    fireEvent.click(await findByText("1 项未提交"));
    fireEvent.click(await findByText("crates/server/src/lib.rs"));
    await findByText('+println!("updated");');
    fireEvent.click(await findByText("引用"));
    expect(useMesh.getState().composerInsert?.text).toBe("crates/server/src/lib.rs");
  });

  it("ProcessesTab 展示会话进程树并可两步确认终止派生子进程", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, queryByText } = render(<ProcessesTab session={session} />);
    await findByText("cargo test -p mesh-server --lib");
    fireEvent.click(await findByText("终止"));
    fireEvent.click(await findByText("确认终止"));
    await waitFor(() => {
      expect(queryByText("cargo test -p mesh-server --lib")).toBeNull();
    });
  });

  it("ProcessesTab 展示托管后台任务、展开日志并支持两步确认停止", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText } = render(<ProcessesTab session={session} />);
    await findByText("监控发布流水线");
    fireEvent.click(await findByText("日志"));
    await findByText(/正在监听 GitHub Actions 流水线/);
    fireEvent.click(await findByText("停止"));
    fireEvent.click(await findByText("确认停止"));
    await findByText("已停止");
  });

  it("WebTab 自动连接宿主机浏览器，默认隐藏输入键盘条并可按需展开", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, getByTitle, queryByPlaceholderText, queryByText } = render(
      <WebTab session={session} />,
    );
    await findByText("MeshAgent Preview");
    expect(queryByText("供 Agent 共控")).toBeNull();
    expect(queryByPlaceholderText("输入文字到页面焦点…")).toBeNull();
    fireEvent.click(getByTitle("输入键盘"));
    expect(queryByPlaceholderText("输入文字到页面焦点…")).not.toBeNull();
  });

  it("WebTab 按根会话隔离标签页：不同顶层会话互不串台且切换回来保留各自标签", async () => {
    const sessions = useMesh.getState().sessions;
    const rootA = sessions[0]!;
    const rootB = sessions.find((s) => s.id !== rootA.id && !s.parent_id && !s.archived)!;

    const view = render(<WebTab session={rootA} />);
    await view.findByText("MeshAgent Preview");

    // 切到另一顶层会话 rootB：看不到 rootA 的 MeshAgent Preview，自动分配专属空白页
    view.rerender(<WebTab session={rootB} />);
    await view.findByText("新标签页");
    expect(view.queryByText("MeshAgent Preview")).toBeNull();

    // 切回 rootA：依然只看到 rootA 自己的标签页
    view.rerender(<WebTab session={rootA} />);
    await view.findByText("MeshAgent Preview");
    expect(view.queryByText("新标签页")).toBeNull();

    // 模拟本会话 Agent 通过 MCP 新开页面（触发 web_targets_changed），右侧面板自动同步显示
    const { createCdpTab } = await import("../src/state/workspace");
    await createCdpTab(9222, "https://evolueval.woa.com/", rootA.id);
    await view.findByText("https://evolueval.woa.com/");
  });

  it("HubServicePage 展示日志弹窗且不含遗留的「第 5 期」占位标签", async () => {
    const { findByText, queryByText } = render(<HubServicePage />);
    expect(queryByText(/第\s*5\s*期/)).toBeNull();
    fireEvent.click(await findByText("查看"));
    await findByText(/MeshAgent Hub 已启动/);
  });

  it("UsagePage 展示会话用量排行", async () => {
    const { findByText } = render(<UsagePage />);
    await findByText("会话用量排行（近 7 天）");
    await findByText(useMesh.getState().sessions[0]!.title);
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
