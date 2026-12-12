// 工作区套件（文件多格式渲染/图标、Git 分支与未提交 diff、进程树观测、宿主机 Chrome 实况、官方额度页、服务日志与多题提问卡）回归测试。

import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { QuestionCard } from "../src/components/DecisionCards";
import { Markdown } from "../src/components/Markdown";
import * as workspace from "../src/state/workspace";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { HubServicePage } from "../src/views/settings/HubPages";
import { UsagePage } from "../src/views/settings/UsagePage";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { Workspace } from "../src/views/workspace/Workspace";
import { selectTab, togglePanel } from "../src/state/ui";

describe("工作区套件、提问卡片与服务日志", () => {
  let stopBoot: (() => void) | null = null;
  let bridge: ReturnType<typeof createMockBridge> | null = null;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", quotas: [] });
    bridge = createMockBridge();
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
    bridge = null;
  });

  it("FilesTab 默认渲染 Markdown 预览，切源码后仅展示只读行号且不插入引用", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { container, findByText, getByTitle, queryByRole, queryByText, queryByTitle } = render(
      <FilesTab session={session} />,
    );
    fireEvent.click(await findByText("README.md"));
    await findByText("多端同步的 AI Agent 协作桌面与移动工作台。");
    // 顶部工具栏保持精简：无引用入口，全屏后仅保留唯一退出按钮，刷新/下载/复制归入「更多操作」
    expect(queryByRole("button", { name: "引用" })).toBeNull();
    expect(queryByText("引用")).toBeNull();
    fireEvent.click(getByTitle("全屏阅读"));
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

  it("GitTab 支持查看未提交改动 Diff 以及单次提交详情", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText } = render(<GitTab session={session} />);
    fireEvent.click(await findByText("1 项未提交"));
    fireEvent.click(await findByText("crates/server/src/lib.rs"));
    await findByText('+println!("updated");');
    fireEvent.click(await findByText("引用"));
    expect(useMesh.getState().composerInsert?.text).toBe("crates/server/src/lib.rs");
  });

  it("TasksTab 展示会话进程树并可两步确认终止派生子进程", async () => {
    const session = useMesh.getState().sessions[0]!;
    const { findByText, queryByText } = render(<TasksTab session={session} />);
    expect(queryByText("cargo test -p mesh-server --lib")).toBeNull();
    fireEvent.click(await findByText("会话进程树"));
    await findByText("cargo test -p mesh-server --lib");
    fireEvent.click(await findByText("终止"));
    fireEvent.click(await findByText("确认终止"));
    await waitFor(() => {
      expect(queryByText("cargo test -p mesh-server --lib")).toBeNull();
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

  it("主会话汇总子任务，重名任务的停止与日志精确路由；进程树未展开时不扫描",async()=>{
    const session=useMesh.getState().sessions[0]!;
    const child={...session,id:"child",title:"独立子会话",parent_id:session.id};
    useMesh.setState({sessions:[session,child]});
    const tree=vi.spyOn(workspace,"listSessionProcessTree");
    const logs=vi.spyOn(workspace,"readBgTaskLog");
    const stop=vi.spyOn(workspace,"stopBgTask");
    try {
      const view=render(<TasksTab session={session}/>);
      const owner=(await view.findAllByText("独立子会话"))[0];
      const row=owner?.parentElement?.parentElement;
      if (!row) throw new Error("任务缺少来源");
      expect(tree).not.toHaveBeenCalled();
      fireEvent.click(within(row).getByText("日志"));
      await waitFor(()=>expect(logs).toHaveBeenCalledWith("child","bg-demo01"));
      fireEvent.click(within(row).getByText("停止"));
      fireEvent.click(within(row).getByText("确认停止"));
      await waitFor(()=>expect(stop).toHaveBeenCalledExactlyOnceWith("child","bg-demo01"));
      await view.findByText("已停止");
      expect(view.getByText("运行中")).toBeTruthy();
    } finally {tree.mockRestore();logs.mockRestore();stop.mockRestore();}
  });

  it("Workspace 单层顶栏直连宿主机浏览器：无新建网页入口、关闭后保留网页观察入口", async () => {
    const session = useMesh.getState().sessions[0]!;
    const rawInvoke = bridge!.invoke.bind(bridge);
    const invokeSpy = vi.spyOn(bridge!, "invoke").mockImplementation(rawInvoke);
    useMesh.setState({ activeId: session.id, mode: "chat" });
    togglePanel(session.id, false);
    selectTab(session.id, "web");
    const { findByText, queryByText, queryByTitle, getByLabelText } = render(
      <Workspace narrow={false} />,
    );
    await findByText("MeshAgent Preview");
    expect(queryByText("供 Agent 共控")).toBeNull();
    expect(queryByText("前往")).toBeNull();
    expect(queryByTitle("输入键盘")).toBeNull();
    expect(queryByTitle("新建网页标签")).toBeNull();
    expect("createCdpTab" in workspace).toBe(false);

    expect(queryByText("终端")).toBeNull();
    expect(queryByText("任务")).toBeTruthy();
    // 关闭最后一个真实网页标签后，不发建标签指令并保留「网页」观察入口
    fireEvent.click(getByLabelText("关闭 MeshAgent Preview"));
    await waitFor(() => {
      expect(queryByText("MeshAgent Preview")).toBeNull();
    });
    expect(queryByText("网页")).not.toBeNull();
    expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "web_cdp_new_tab")).toBe(false);
  });

  it("Workspace 顶栏按根会话隔离网页标签：切换顶层会话互不串台且同步 Agent 新开页面", async () => {
    const sessions = useMesh.getState().sessions;
    const rootA = sessions[0]!;
    const rootB = sessions.find((s) => s.id !== rootA.id && !s.parent_id && !s.archived)!;

    useMesh.setState({ activeId: rootA.id, mode: "chat" });
    togglePanel(rootA.id, false);
    selectTab(rootA.id, "web");
    const view = render(<Workspace narrow={false} />);
    await view.findByText("MeshAgent Preview");

    // 切到另一顶层会话 rootB：看不到 rootA 的 MeshAgent Preview，自动分配专属空白页
    useMesh.setState({ activeId: rootB.id, mode: "chat" });
    togglePanel(rootB.id, false);
    selectTab(rootB.id, "web");
    await view.findByText("新标签页");
    expect(view.queryByText("MeshAgent Preview")).toBeNull();

    // 切回 rootA：依然只看到 rootA 自己的标签页
    useMesh.setState({ activeId: rootA.id, mode: "chat" });
    await view.findByText("MeshAgent Preview");
    expect(view.queryByText("新标签页")).toBeNull();

    // 模拟本会话 Agent 在 Hub 侧通过 MCP 新开页面（触发 web_targets_changed），顶栏自动同步显示
    const hubId = useMesh.getState().hubId!;
    await bridge!.invoke(hubId, {
      type: "web_cdp_new_tab",
      port: 9222,
      url: "https://docs.example.com/",
      session_id: rootA.id,
    });
    await view.findByText("https://docs.example.com/");
  });

  it("HubServicePage 可打开服务日志并查看内容", async () => {
    const { findByText } = render(<HubServicePage />);
    fireEvent.click(await findByText("查看"));
    await findByText(/MeshAgent Hub 已启动/);
  });

  it("UsagePage 经真实 bridge 首载与手动刷新，展示加载态且不发送排行请求", async () => {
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
      const view = render(<UsagePage />);
      await view.findByText("正在读取各 Agent 官方额度…");
      expect((view.getByRole("button", { name: "刷新中…" }) as HTMLButtonElement).disabled).toBe(true);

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
        expect((view.getByRole("button", { name: "刷新中…" }) as HTMLButtonElement).disabled).toBe(true);
        expect(release).not.toBeNull();
      });
      await act(async () => {
        release?.();
        release = null;
      });
      await waitFor(() =>
        expect((view.getByRole("button", { name: "刷新" }) as HTMLButtonElement).disabled).toBe(false),
      );

      const commandTypes = invokeSpy.mock.calls.map((c) => c[1].type);
      expect(commandTypes.filter((t) => t === "probe_provider_quotas")).toHaveLength(2);
      expect(commandTypes).not.toContain("session_usage_ranking");
    } finally {
      release?.();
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
