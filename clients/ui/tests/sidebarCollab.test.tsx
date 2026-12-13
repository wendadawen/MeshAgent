// 侧栏主会话组织、旧归档协作找回、待人处理可见性与父归档整体确认回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import * as connection from "../src/state/connection";
import { restoreSessionList, useMesh } from "../src/state/store";
import type { BgTaskInfo, Session } from "../src/state/types";
import * as workspaceMod from "../src/state/workspace";
import { SessionList } from "../src/views/sidebar/SessionList";
import { Sidebar } from "../src/views/sidebar/Sidebar";

function makeSession(overrides: Partial<Session> & { id: string; title: string }): Session {
  return {
    provider: "codex",
    model: "gpt-5.4",
    effort: null,
    fast: false,
    thinking: false,
    context_tier: null,
    cwd: "/tmp/mesh",
    permission: "auto",
    status: "idle",
    external_id: null,
    parent_id: null,
    archived: false,
    unread: false,
    pinned_at: null,
    context_used: 0,
    context_limit: 0,
    process_alive: false,
    created_at: 1_000,
    updated_at: Date.now() - 60_000,
    ...overrides,
  };
}

function makeBgTask(overrides: Partial<BgTaskInfo> & { id: string }): BgTaskInfo {
  return {
    name: "task",
    kind: "command",
    command: "npm test",
    status: "running",
    pid: 123,
    exit_code: null,
    started_at: 1_000,
    finished_at: null,
    fire_at: null,
    log_preview: "",
    ...overrides,
  };
}

describe("侧栏主会话视图与父归档整体确认", () => {
  beforeEach(() => {
    useMesh.setState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      mode: "chat",
      runStartedAt: {},
      pendingVersion: 0,
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("默认仅展示顶层主会话与单独继续后的独立会话，不渲染旧子会话管理树", () => {
    const main = makeSession({ id: "p1", title: "发布主会话" });
    const child = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "附着子任务",
      status: "running",
    });
    const oldChild = makeSession({
      id: "c-old",
      parent_id: "p1",
      title: "旧版归档子任务",
      archived: true,
    });
    const detached = makeSession({ id: "d1", parent_id: null, title: "单独继续独立会话" });
    useMesh.setState({ sessions: [main, child, oldChild, detached] });

    const view = render(<SessionList query="" narrow={false} />);
    expect(view.container.textContent).toContain("发布主会话");
    expect(view.container.textContent).toContain("单独继续独立会话");
    expect(view.container.textContent).not.toContain("附着子任务");
    expect(view.container.textContent).not.toContain("旧版归档子任务");
    expect(view.container.querySelector('button[title*="子会话"]')).toBeNull();
  });

  it("搜索能通过原主会话找到旧归档与活跃协作记录，且不提供子级独立归档或恢复菜单", async () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const activeParent = makeSession({ id: "p1", title: "登录重构" });
    const legacyArchivedKid = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "排查超时日志",
      archived: true,
    });
    const archivedParent = makeSession({ id: "p2", title: "旧支付改造", archived: true });
    const archivedKid = makeSession({
      id: "c2",
      parent_id: "p2",
      title: "核对账单差异",
      archived: true,
    });
    useMesh.setState({ sessions: [activeParent, legacyArchivedKid, archivedParent, archivedKid] });

    const view1 = render(<SessionList query="超时日志" narrow={false} />);
    expect(view1.container.textContent).toContain("登录重构");
    expect(view1.container.textContent).toContain("含旧归档协作：排查超时日志");
    expect(view1.container.querySelector('[title="排查超时日志"]')).toBeNull();
    fireEvent.click(view1.getByText("登录重构"));
    expect(selectSpy).toHaveBeenCalledWith("p1");
    view1.unmount();

    const view2 = render(<SessionList query="账单差异" narrow={false} />);
    expect(view2.container.textContent).toContain("旧支付改造");
    expect(view2.container.textContent).toContain("已归档 · 含协作：核对账单差异");
    const restoreBtn = view2.container.querySelector('button[title="恢复"]');
    expect(restoreBtn).not.toBeNull();
    if (restoreBtn) fireEvent.click(restoreBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p2", false));
  });

  it("已归档抽屉按原主会话展示归档项与旧归档协作入口，绝不列出子会话独立恢复", async () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const activeParent = makeSession({ id: "p-live", title: "活跃主会话" });
    const legacyKid = makeSession({
      id: "c-legacy",
      parent_id: "p-live",
      title: "旧版子协作",
      archived: true,
    });
    const archivedParent = makeSession({ id: "p-arch", title: "已归档主会话", archived: true });
    const archivedKid = makeSession({
      id: "c-arch",
      parent_id: "p-arch",
      title: "随主归档子协作",
      archived: true,
    });
    useMesh.setState({ sessions: [activeParent, legacyKid, archivedParent, archivedKid] });

    const view = render(<Sidebar narrow={false} onCollapse={() => {}} />);
    const archToggle = Array.from(view.container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("已归档"),
    );
    expect(archToggle).toBeDefined();
    if (archToggle) fireEvent.click(archToggle);

    expect(view.container.textContent).toContain("已归档主会话");
    expect(view.container.textContent).toContain("含 1 条归档协作");
    expect(view.container.textContent).toContain("原主会话 · 含 1 条旧归档协作");
    expect(view.container.textContent).not.toContain("旧版子协作");
    expect(view.container.textContent).not.toContain("随主归档子协作");

    // 点击旧归档协作的原主会话入口，直接打开原主会话，且无子级恢复/归档按钮
    const legacyJump = view.getByText("原主会话 · 含 1 条旧归档协作");
    const legacyRow = legacyJump.closest('[title="活跃主会话"]');
    expect(legacyRow?.querySelector('button[title="恢复"]')).toBeNull();
    expect(legacyRow?.querySelector('button[title="归档"]')).toBeNull();
    fireEvent.click(legacyJump);
    expect(selectSpy).toHaveBeenCalledWith("p-live");

    // 恢复按钮仅作用于已归档主会话
    const archRow = view.getByTitle("已归档主会话");
    const restoreBtn = archRow.querySelector('button[title="恢复"]');
    expect(restoreBtn).not.toBeNull();
    if (restoreBtn) fireEvent.click(restoreBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p-arch", false));
  });

  it("不隐藏等待真人处理的协作：主行标黄、超出预览不被折叠，待处理入口仍可直接审批", async () => {
    const invokeSpy = vi.spyOn(connection, "invoke").mockResolvedValue({
      type: "session_detail",
      session: makeSession({
        id: "c-wait",
        parent_id: "p4",
        title: "审批子任务",
        status: "waiting_approval",
      }),
      events: [],
      has_more: false,
      queue: [],
      pending_approvals: [
        {
          id: "ap-1",
          tool: "bash",
          summary: "rm -rf build",
          detail: "清理构建目录",
          created_at: Date.now() - 5_000,
          history: false,
        },
      ],
      pending_questions: [],
      stats: { input_tokens: 0, output_tokens: 0, total_tokens: 0, turns: 0, duration_ms: 0 },
      collab: [],
    });
    const decideSpy = vi.spyOn(actionsMod, "decide").mockResolvedValue(undefined);
    const sessions = [
      makeSession({ id: "p1", title: "普通1", cwd: "/tmp/app" }),
      makeSession({ id: "p2", title: "普通2", cwd: "/tmp/app" }),
      makeSession({ id: "p3", title: "普通3", cwd: "/tmp/app" }),
      makeSession({ id: "p4", title: "第四个主会话", cwd: "/tmp/app" }),
      makeSession({
        id: "c-wait",
        parent_id: "p4",
        title: "审批子任务",
        cwd: "/tmp/app",
        status: "waiting_approval",
      }),
    ];
    useMesh.setState({ sessions });

    const view = render(<Sidebar narrow={false} onCollapse={() => {}} />);
    // 第 4 个主会话虽超出 PREVIEW=3，但因附属协作待审批而强制展示并标黄
    const p4Row = view.getByTitle("第四个主会话");
    expect(p4Row.querySelector('[title="协作等待审批或回答"]')).not.toBeNull();

    // 现有「待处理」入口唯一且可直批子会话工具审批，不新增第二个收件箱
    await waitFor(() => expect(invokeSpy).toHaveBeenCalled());
    const inboxBtns = Array.from(view.container.querySelectorAll("button")).filter((b) =>
      b.textContent?.includes("待处理"),
    );
    expect(inboxBtns).toHaveLength(1);
    fireEvent.click(inboxBtns[0]);
    const allowBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "允许",
    );
    expect(allowBtn).toBeDefined();
    if (allowBtn) fireEvent.click(allowBtn);
    expect(decideSpy).toHaveBeenCalledWith("c-wait", "ap-1", "allow");
  });

  it("归档核查期间新打开的菜单不能遮住确认框，系统返回只取消本次归档", async () => {
    const archive = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    useMesh.setState({ sessions: [makeSession({ id: "p", title: "主会话", status: "running" })] });
    const view = render(<SessionList query="" narrow />);
    const more = view.getByTitle("更多操作");
    fireEvent.click(more);
    fireEvent.click(view.getByText("归档"));
    fireEvent.click(more);
    await view.findByRole("dialog", { name: "确认归档会话" });
    expect(document.querySelector("[data-mesh-popover]")).toBeNull();
    act(() => expect(dispatchBack()).toBe(true));
    expect(view.queryByRole("dialog")).toBeNull();
    expect(archive).not.toHaveBeenCalled();
  });

  it("父归档涉及运行中附属协作或主执行时必须整体确认，取消不归档，确认后仅调用归档", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const invokeSpy = vi.spyOn(connection, "invoke");
    const parent = makeSession({ id: "p1", title: "主会话" });
    const runningKid = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "运行中子协作",
      status: "running",
    });
    useMesh.setState({ sessions: [parent, runningKid] });

    const view = render(<SessionList query="" narrow={false} />);
    const archBtn = view.getByTitle("主会话").querySelector('button[title="归档"]');
    expect(archBtn).not.toBeNull();
    if (archBtn) fireEvent.click(archBtn);

    await waitFor(() => expect(document.body.textContent).toContain("1 个进行中的附属协作"));
    expect(document.body.textContent).toContain("已单独继续的独立会话不受影响");
    expect(archiveSpy).not.toHaveBeenCalled();

    const cancelBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消",
    );
    expect(cancelBtn).toBeDefined();
    if (cancelBtn) fireEvent.click(cancelBtn);
    expect(archiveSpy).not.toHaveBeenCalled();

    if (archBtn) fireEvent.click(archBtn);
    await waitFor(() => expect(document.body.textContent).toContain("确认停止并归档"));
    const confirmBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "确认停止并归档",
    );
    if (confirmBtn) fireEvent.click(confirmBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p1", true));
    expect(invokeSpy).not.toHaveBeenCalledWith(
      expect.objectContaining({ type: "interrupt_session_all" }),
    );
  });

  it("已连接时父归档按 BgTaskList 核查后台命令与定时器，已完成任务与已脱离会话不误拦截", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const listBgSpy = vi.spyOn(workspaceMod, "listBgTasks").mockImplementation(async (sid) => {
      if (sid === "p-bg") {
        return [
          makeBgTask({ id: "t1", kind: "command", status: "running" }),
          makeBgTask({ id: "t2", kind: "timer", status: "running" }),
          makeBgTask({ id: "t3", kind: "command", status: "completed" }),
        ];
      }
      if (sid === "p-fail") throw new Error("timeout");
      return [makeBgTask({ id: "t-done", kind: "command", status: "completed" })];
    });
    const pBg = makeSession({ id: "p-bg", title: "有后台任务" });
    const pIdle = makeSession({ id: "p-idle", title: "纯空闲主会话" });
    const pFail = makeSession({ id: "p-fail", title: "探测失败会话" });
    const detachedRunning = makeSession({
      id: "d-run",
      parent_id: null,
      title: "独立运行会话",
      status: "running",
    });
    useMesh.setState({
      connection: { state: "connected", via: "lan" },
      sessions: [pBg, pIdle, pFail, detachedRunning],
    });

    const view = render(<SessionList query="" narrow={false} />);

    // 1. 有运行中命令与定时器：一次整体确认列出两项
    const bgArch = view.getByTitle("有后台任务").querySelector('button[title="归档"]');
    if (bgArch) fireEvent.click(bgArch);
    await waitFor(() => expect(document.body.textContent).toContain("1 个运行中的后台命令"));
    expect(document.body.textContent).toContain("1 个运行中的定时唤醒");
    expect(archiveSpy).not.toHaveBeenCalled();
    const confirmBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "确认停止并归档",
    );
    if (confirmBtn) fireEvent.click(confirmBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p-bg", true));
    archiveSpy.mockClear();

    // 2. 仅有已完成任务（即使旁边有独立运行会话）：不误拦截，直接归档
    const idleArch = view.getByTitle("纯空闲主会话").querySelector('button[title="归档"]');
    if (idleArch) fireEvent.click(idleArch);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p-idle", true));
    expect(listBgSpy).not.toHaveBeenCalledWith("d-run");
    archiveSpy.mockClear();

    // 3. 后台任务查询失败：保守弹出确认，不静默归档
    const failArch = view.getByTitle("探测失败会话").querySelector('button[title="归档"]');
    if (failArch) fireEvent.click(failArch);
    await waitFor(() =>
      expect(document.body.textContent).toContain("未能核实后台命令或定时唤醒状态"),
    );
    expect(archiveSpy).not.toHaveBeenCalled();
  });

  it("项目分组归档包含运行中会话时，二次确认后仍须经过整体确认弹窗", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(undefined);
    const s1 = makeSession({ id: "g1", title: "空闲会话", cwd: "/tmp/proj" });
    const s2 = makeSession({ id: "g2", title: "运行中会话", cwd: "/tmp/proj", status: "running" });
    useMesh.setState({ sessions: [s1, s2] });

    const view = render(<SessionList query="" narrow={false} />);
    const groupArch = view.container.querySelector('button[title="归档「proj」全部 2 个会话"]');
    expect(groupArch).not.toBeNull();
    if (groupArch) fireEvent.click(groupArch);
    const armBtn = Array.from(view.container.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "确认(2)",
    );
    expect(armBtn).toBeDefined();
    if (armBtn) fireEvent.click(armBtn);

    await waitFor(() => expect(document.body.textContent).toContain("1 个执行中的主会话"));
    expect(archiveSpy).not.toHaveBeenCalled();

    const confirmBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "确认停止并归档",
    );
    if (confirmBtn) fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(archiveSpy).toHaveBeenCalledWith("g1", true);
      expect(archiveSpy).toHaveBeenCalledWith("g2", true);
    });
  });

  it("restoreSessionList 初次只自动选中未归档顶层主会话，同时保留已明确选中的子审批会话", () => {
    const archivedTop = makeSession({
      id: "top-arch",
      title: "已归档顶层",
      archived: true,
      updated_at: 5000,
    });
    const newerChild = makeSession({
      id: "child-new",
      title: "最近更新子审批",
      parent_id: "top-live",
      status: "waiting_approval",
      updated_at: 4000,
    });
    const liveTop = makeSession({
      id: "top-live",
      title: "活跃主会话",
      updated_at: 3000,
    });

    // 初次恢复：即使子会话 updated_at 最新、已归档顶层更新更晚，仍只默认选中未归档顶层主会话
    useMesh.setState({ activeId: null, newChat: null, sessions: [] });
    restoreSessionList([archivedTop, newerChild, liveTop]);
    expect(useMesh.getState().activeId).toBe("top-live");

    // 仅剩子会话与已归档顶层时，不得自动落入隐藏子会话
    useMesh.setState({ activeId: null, newChat: null, sessions: [] });
    restoreSessionList([archivedTop, newerChild]);
    expect(useMesh.getState().activeId).toBeNull();

    // 明确选中待审批子会话后重连刷新，保留该子会话定位
    useMesh.setState({ activeId: "child-new", newChat: null });
    restoreSessionList([archivedTop, newerChild, liveTop]);
    expect(useMesh.getState().activeId).toBe("child-new");
  });
});
