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
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { togglePanel } from "../src/state/ui";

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
    expect(line1?.tagName).toBe("BUTTON");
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
    expect(useMesh.getState().composerInsert?.text).toBe("@crates/server/src/lib.rs");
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

  it("Workspace 单层顶栏：仅点击 + 新建网页标签、支持地址栏导航，关闭最后网页标签彻底消失并切回文件页不重生", async () => {
    const session = useMesh.getState().sessions[0]!;
    const rawInvoke = bridge!.invoke.bind(bridge);
    const invokeSpy = vi.spyOn(bridge!, "invoke").mockImplementation(rawInvoke);
    useMesh.setState({ activeId: session.id, mode: "chat" });
    togglePanel(session.id, false);
    const view = render(<Workspace narrow={false} />);

    // 初始无空白占位“网页”标签，也不自动启动浏览器。
    expect(view.queryByText("网页")).toBeNull();
    expect(view.queryByText("终端")).toBeNull();
    expect(view.queryByText("任务")).toBeTruthy();
    expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "web_browser_ensure")).toBe(false);

    // 主动点击顶栏 + 创建/打开网页标签。
    fireEvent.click(view.getByTitle("新建网页标签"));
    await view.findByText("MeshAgent Preview");
    const addr = view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement;
    expect(view.queryByTitle(/提取页面正文/)).toBeNull();
    expect(view.queryByTitle(/桌面宽屏/)).toBeNull();
    expect(view.queryByTitle(/下载/)).toBeNull();
    expect(view.queryByTitle("输入键盘")).toBeNull();
    expect(view.queryByRole("button", { name: /已打开页面/ })).toBeNull();

    // 地址栏回车补全 https:// 并导航。
    fireEvent.focus(addr);
    fireEvent.change(addr, { target: { value: "example.com/start" } });
    fireEvent.keyDown(addr, { key: "Enter" });
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) =>
            cmd.type === "web_cdp_navigate" &&
            cmd.action.kind === "goto" &&
            cmd.action.url === "https://example.com/start",
        ),
      ).toBe(true);
    });

    // 关闭最后一个网页标签：彻底移除并切回文件页；后续收到 web_targets_changed(null) 也不重生。
    const ensureBeforeClose = invokeSpy.mock.calls.filter(
      ([, cmd]) => cmd.type === "web_browser_ensure",
    ).length;
    fireEvent.click(view.getByLabelText("关闭 MeshAgent Preview"));
    await waitFor(() => {
      expect(view.queryByText("MeshAgent Preview")).toBeNull();
    });
    expect(view.queryByText("网页")).toBeNull();
    expect(useMesh.getState().panels[session.id]?.tabs).toEqual([]);
    expect(useMesh.getState().panels[session.id]?.tab).toBe("files");
    await view.findByText("README.md");

    // 模拟 Hub 广播关页后的 web_targets_changed(active_target_id: null)，不得触发 ensureWebBrowser 重生空白页。
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_targets_changed",
          owner_id: session.id,
          active_target_id: null,
        },
      });
    });
    await waitFor(() => {
      expect(useMesh.getState().panels[session.id]?.tabs).toEqual([]);
    });
    expect(invokeSpy.mock.calls.filter(([, cmd]) => cmd.type === "web_browser_ensure").length).toBe(
      ensureBeforeClose,
    );
  });

  it("Workspace 网页标签按根会话隔离：支持多标签同步、MCP 新开页面与一键退出当前会话浏览器", async () => {
    const sessions = useMesh.getState().sessions;
    const rootA = sessions[0]!;
    const rootB = sessions.find((s) => s.id !== rootA.id && !s.parent_id && !s.archived)!;
    const hubId = useMesh.getState().hubId!;

    useMesh.setState({ activeId: rootA.id, mode: "chat" });
    togglePanel(rootA.id, false);
    const view = render(<Workspace narrow={false} />);
    fireEvent.click(view.getByTitle("新建网页标签"));
    await view.findByText("MeshAgent Preview");

    // 在 rootA 点 + 新开第二个标签页，两个页面并排显示。
    fireEvent.click(view.getByTitle("新建网页标签"));
    await view.findByText("新标签页");
    expect(view.getByText("MeshAgent Preview")).toBeTruthy();

    // 模拟 Agent 通过 MCP 在 rootA 新开页面（广播 web_targets_changed），顶栏自动同步显示。
    await bridge!.invoke(hubId, {
      type: "web_cdp_new_tab",
      port: 9222,
      url: "https://docs.example.com/",
      session_id: rootA.id,
    });
    await view.findByText("https://docs.example.com/");

    // rootB 的独立网页标签不受 rootA 关闭浏览器影响，且绝不串入 rootA 顶栏。
    await bridge!.invoke(hubId, {
      type: "web_cdp_new_tab",
      port: 9222,
      url: "https://b.example.com/",
      session_id: rootB.id,
    });
    expect(view.queryByText("https://b.example.com/")).toBeNull();

    // 点击「关闭全部网页并退出浏览器」仅清空 rootA 标签并切回文件页。
    fireEvent.click(view.getByTitle("关闭全部网页并退出浏览器"));
    await waitFor(() => {
      expect(view.queryByText("MeshAgent Preview")).toBeNull();
      expect(view.queryByText("https://docs.example.com/")).toBeNull();
      expect(useMesh.getState().panels[rootA.id]?.tabs).toEqual([]);
    });

    // 即使随后收到 web_targets_changed 触发 syncFromHub 回流刷新，rootA 也绝不吞入 rootB 的网页标签。
    const invokeSpy = vi.spyOn(bridge!, "invoke");
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: rootA.id,
        event: {
          type: "web_targets_changed",
          owner_id: rootA.id,
          active_target_id: null,
        },
      });
    });
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) => cmd.type === "web_cdp_targets" && cmd.session_id === rootA.id,
        ),
      ).toBe(true);
    });
    invokeSpy.mockRestore();
    expect(useMesh.getState().panels[rootA.id]?.tabs).toEqual([]);
    expect(view.queryByText("https://b.example.com/")).toBeNull();

    const bTargets = await bridge!.invoke(hubId, {
      type: "web_cdp_targets",
      port: 9222,
      session_id: rootB.id,
    });
    expect(bTargets.type).toBe("web_cdp_targets");
    if (bTargets.type === "web_cdp_targets") {
      expect(bTargets.targets.map((t) => t.url)).toEqual(["https://b.example.com/"]);
    }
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

  it("桌面同机默认直接在面板内展示网页（不抢窗口），有头模式下支持手动切换外置 Chrome 窗口", async () => {
    const session = useMesh.getState().sessions[0]!;
    const rawInvoke = bridge!.invoke.bind(bridge);
    const invokeSpy = vi.spyOn(bridge!, "invoke").mockImplementation(async (hubId, cmd) => {
      if (cmd.type === "web_browser_ensure" || cmd.type === "web_browser_status") {
        const res = await rawInvoke(hubId, cmd);
        if (res.type === "web_browser" && res.port > 0) return { ...res, headed: true };
        return res;
      }
      return rawInvoke(hubId, cmd);
    });
    // 标记当前 Hub 为本机回环同机 Hub
    useMesh.setState((s) => ({
      activeId: session.id,
      mode: "chat",
      hubs: s.hubs.map((h) =>
        h.hubId === s.hubId ? { ...h, lanUrls: ["ws://127.0.0.1:19876/ws"] } : h,
      ),
    }));
    vi.stubGlobal(
      "Image",
      class {
        decode() {
          return Promise.resolve();
        }
      },
    );
    togglePanel(session.id, false);
    const view = render(<Workspace narrow={false} />);

    // 默认直接走面板内推流预览，不弹窗抢焦点、不先展示外置窗口卡片。
    fireEvent.click(view.getByTitle("新建网页标签"));
    let attachedTabId = "";
    await waitFor(() => {
      const hit = invokeSpy.mock.calls.find(([, cmd]) => cmd.type === "web_cdp_attach");
      expect(hit).toBeTruthy();
      if (hit && hit[1].type === "web_cdp_attach") attachedTabId = hit[1].tab_id;
    });
    expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "web_browser_focus")).toBe(false);
    expect(view.queryByText("等待画面…")).toBeTruthy();
    act(() => {
      emitWorkspaceEvent({
        seq: 0,
        ts: Date.now(),
        session_id: session.id,
        event: {
          type: "web_screencast_frame",
          tab_id: attachedTabId,
          target_url: "https://cn.aliyun.com/",
          title: "阿里云",
          image_base64: "iVBORw0KGgo=",
          width: 1280,
          height: 800,
        },
      });
    });
    await waitFor(() => {
      expect(view.queryByText("等待画面…")).toBeNull();
    });

    // 仅当有头模式且用户主动点击「切到 Chrome 窗口」时，才断开面板内推流并允许外置窗口控制。
    fireEvent.click(view.getByTitle("切到 Chrome 窗口"));
    await waitFor(() => {
      expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "web_cdp_detach")).toBe(true);
    });
    await view.findByText("在面板内预览");
    fireEvent.click(view.getByText("切到 Chrome 窗口"));
    await waitFor(() => {
      expect(invokeSpy.mock.calls.some(([, cmd]) => cmd.type === "web_browser_focus")).toBe(true);
    });

    // 外置窗口模式下，地址栏与后退/前进按钮均直达 web_browser_focus。
    const addr = view.getByPlaceholderText("输入网址后按回车…") as HTMLInputElement;
    fireEvent.focus(addr);
    fireEvent.change(addr, { target: { value: "cn.aliyun.com" } });
    fireEvent.keyDown(addr, { key: "Enter" });
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) =>
            cmd.type === "web_browser_focus" &&
            cmd.action?.kind === "goto" &&
            cmd.action.url === "https://cn.aliyun.com",
        ),
      ).toBe(true);
    });
    fireEvent.click(view.getByTitle("后退"));
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) => cmd.type === "web_browser_focus" && cmd.action?.kind === "back",
        ),
      ).toBe(true);
    });
    fireEvent.click(view.getByTitle("前进"));
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.some(
          ([, cmd]) => cmd.type === "web_browser_focus" && cmd.action?.kind === "forward",
        ),
      ).toBe(true);
    });

    // 切回「在面板内预览」立即恢复面板推流。
    fireEvent.click(view.getByText("在面板内预览"));
    await waitFor(() => {
      expect(
        invokeSpy.mock.calls.filter(([, cmd]) => cmd.type === "web_cdp_attach").length,
      ).toBeGreaterThanOrEqual(2);
    });
    vi.unstubAllGlobals();
  });
});
