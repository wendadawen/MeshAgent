// 侧栏主会话组织、旧归档协作找回、待人处理可见性与父归档整体确认回归测试。

import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as actionsMod from "../src/state/actions";
import { dispatchBack } from "../src/state/back";
import { restoreSessionList, useMesh, dismissToast } from "../src/state/store";
import type { BgTaskInfo, Session } from "../src/state/types";
import * as workspaceMod from "../src/state/workspace";
import { SessionList } from "../src/views/sidebar/SessionList";
import { Sidebar } from "../src/views/sidebar/Sidebar";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testSession, testTask } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";

const makeSession = (overrides: Partial<Session> & { id: string; title: string }) =>
  testSession({
    model: "gpt-5.4",
    cwd: "/tmp/mesh",
    permission: "auto",
    created_at: 1_000,
    updated_at: Date.now() - 60_000,
    ...overrides,
  });

const makeBgTask = (overrides: Partial<BgTaskInfo> & { id: string }) =>
  testTask({ command: "npm test", pid: 123, started_at: 1_000, ...overrides });

describe("侧栏主会话视图与父归档整体确认", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-1",
      hubName: "本机 Hub",
      connection: testConnectedState("hub-1", "本机 Hub"),
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("默认按顶层主会话组织，活跃子代理默认收起为单行汇总，展开后直达且不展示已结清或归档子项", () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const main = makeSession({ id: "p1", title: "发布主会话" });
    const child = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "附着子任务",
      status: "running",
    });
    const idleChild = makeSession({
      id: "c-idle",
      parent_id: "p1",
      title: "已完成已读子任务",
      status: "idle",
      unread: false,
    });
    const oldChild = makeSession({
      id: "c-old",
      parent_id: "p1",
      title: "旧版归档子任务",
      archived: true,
    });
    const solo = makeSession({ id: "d1", parent_id: null, title: "另一个顶层会话" });
    useMesh.setState({ sessions: [main, child, idleChild, oldChild, solo] });

    const view = render(<SessionList query="" narrow={false} />);
    expect(view.container.textContent).toContain("发布主会话");
    expect(view.container.textContent).toContain("另一个顶层会话");
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(0);
    expect(view.container.textContent).not.toContain("已完成已读子任务");
    expect(view.container.textContent).not.toContain("旧版归档子任务");
    expect(view.container.querySelector('button[title*="子会话"]')).toBeNull();

    // 默认收起为单行汇总，点击展开后显示活跃子代理并支持一键直达
    fireEvent.click(view.getByRole("button", { name: "1 个子代理 · 1 运行中" }));
    expect(view.container.textContent).toContain("附着子任务");
    const childRow = view.container.querySelector('[data-child-row="true"][data-session-id="c1"]');
    expect(childRow).not.toBeNull();
    expect(childRow?.querySelector('button[title="归档"]')).toBeNull();
    fireEvent.click(view.getByText("附着子任务"));
    expect(selectSpy).toHaveBeenCalledWith("c1");
  });

  it("搜索能通过原主会话找到协作记录，且不提供子级独立归档或恢复菜单", async () => {
    const selectSpy = vi.spyOn(actionsMod, "selectSession").mockImplementation(() => {});
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
    const activeParent = makeSession({ id: "p1", title: "登录重构" });
    const activeKid = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "排查超时日志",
    });
    const archivedParent = makeSession({ id: "p2", title: "旧支付改造", archived: true });
    const archivedKid = makeSession({
      id: "c2",
      parent_id: "p2",
      title: "核对账单差异",
      archived: true,
    });
    useMesh.setState({ sessions: [activeParent, activeKid, archivedParent, archivedKid] });

    const view1 = render(<SessionList query="超时日志" narrow={false} />);
    expect(view1.container.textContent).toContain("登录重构");
    expect(view1.container.textContent).toContain("含协作：排查超时日志");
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

  it("已归档抽屉仅展示已归档主会话，不重复塞入未归档主会话，也不列出子会话独立恢复", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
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
    expect(view.container.textContent).not.toContain("原主会话 · 含");
    expect(view.container.textContent).not.toContain("旧版子协作");
    expect(view.container.textContent).not.toContain("随主归档子协作");
    // 未归档主会话仅在主列表出现一次，绝不重复进入已归档抽屉
    expect(view.getAllByTitle("活跃主会话")).toHaveLength(1);

    // 恢复按钮仅作用于已归档主会话
    const archRow = view.getByTitle("已归档主会话");
    const restoreBtn = archRow.querySelector('button[title="恢复"]');
    expect(restoreBtn).not.toBeNull();
    if (restoreBtn) fireEvent.click(restoreBtn);
    await waitFor(() => expect(archiveSpy).toHaveBeenCalledWith("p-arch", false));
  });

  it("不隐藏等待真人处理的协作：主行标黄、超出预览不被折叠，待处理入口仍可直接审批", async () => {
    const invokeSpy = stubInvoke().mockResolvedValue({
      type: "pending",
      approvals: [
        {
          id: "ap-1",
          session_id: "c-wait",
          tool_name: "bash",
          summary: "rm -rf build",
          detail: "清理构建目录",
          created_at: Date.now() - 5_000,
        },
      ],
      questions: [],
    });
    const decideSpy = vi.spyOn(actionsMod, "decide").mockResolvedValue(true);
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
    await waitFor(() => expect(invokeSpy).toHaveBeenCalledWith({ type: "list_pending" }));
    const inboxBtn = await view.findByRole("button", { name: "待处理 1" });
    fireEvent.click(inboxBtn);
    const allowBtn = Array.from(document.body.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "允许",
    );
    expect(allowBtn).toBeDefined();
    if (allowBtn) fireEvent.click(allowBtn);
    expect(decideSpy).toHaveBeenCalledWith("c-wait", "ap-1", "allow");
  });

  it("归档后弹出可撤销提示，撤销恢复会话与原置顶顺序；4 秒后提示消失", async () => {
    vi.spyOn(workspaceMod, "listBgTasks").mockResolvedValue([]);
    const sent: unknown[] = [];
    stubInvoke().mockImplementation(async (cmd) => {
      sent.push(cmd);
      const patch = (id: string, v: Partial<Session>) =>
        useMesh.setState((s) => ({
          sessions: s.sessions.map((x) => (x.id === id ? { ...x, ...v } : x)),
        }));
      if (cmd.type === "archive_session") {
        patch(cmd.session_id, { archived: cmd.archived, pinned_at: null });
      }
      if (cmd.type === "pin_session") patch(cmd.session_id, { pinned_at: 9_000 });
      if (cmd.type === "reorder_pinned_sessions") return { type: "sessions", sessions: [] };
      return { type: "ok" };
    });
    useMesh.setState({
      sessions: [
        makeSession({ id: "a", title: "置顶甲", pinned_at: 3_000 }),
        makeSession({ id: "b", title: "置顶乙", pinned_at: 2_000 }),
      ],
    });
    const view = render(<SessionList query="" narrow={false} />);
    const pins = () =>
      [...view.container.querySelectorAll<HTMLElement>("[data-pin-id]")].map(
        (el) => el.dataset.pinId,
      );
    const archiveB = async () => {
      fireEvent.click(view.getByTitle("置顶乙").querySelector('button[title="归档"]')!);
      await waitFor(() => expect(useMesh.getState().toasts).toHaveLength(1));
      return useMesh.getState().toasts[0]!;
    };

    const tip = await archiveB();
    expect(tip.text).toBe("已归档「置顶乙」");
    expect(pins()).toEqual(["a"]);
    // 点按钮后收起由提示组件负责，这里照它的做法先关再执行。
    await act(async () => {
      dismissToast(tip.id);
      tip.action!.onClick();
    });
    await waitFor(() => expect(pins()).toEqual(["a", "b"]));

    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      await archiveB();
      act(() => vi.advanceTimersByTime(4_100));
      expect(useMesh.getState().toasts).toHaveLength(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("归档核查期间新打开的菜单不能遮住确认框，系统返回只取消本次归档", async () => {
    const archive = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
    useMesh.setState({ sessions: [makeSession({ id: "p", title: "主会话", status: "running" })] });
    const view = render(<SessionList query="" narrow />);
    fireEvent.contextMenu(view.getByText("主会话"));
    fireEvent.click(view.getByRole("menuitem", { name: "归档" }));
    fireEvent.contextMenu(view.getByText("主会话"));
    await view.findByRole("dialog", { name: "确认归档会话" });
    expect(document.querySelector("[data-mesh-popover]")).toBeNull();
    act(() => expect(dispatchBack()).toBe(true));
    expect(view.queryByRole("dialog")).toBeNull();
    expect(archive).not.toHaveBeenCalled();
  });

  it("父归档涉及运行中附属协作或主执行时必须整体确认，取消不归档，确认后仅调用归档", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
    const invokeSpy = stubInvoke();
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
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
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
      connection: testConnectedState("hub-1", "本机 Hub"),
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
    await waitFor(() => expect(document.body.textContent).toContain("后台任务状态未核实"));
    expect(archiveSpy).not.toHaveBeenCalled();
  });

  it("项目分组归档包含运行中会话时，点菜单后仍须经过整体确认弹窗", async () => {
    const archiveSpy = vi.spyOn(actionsMod, "archive").mockResolvedValue(true);
    const s1 = makeSession({ id: "g1", title: "空闲会话", cwd: "/tmp/proj" });
    const s2 = makeSession({ id: "g2", title: "运行中会话", cwd: "/tmp/proj", status: "running" });
    useMesh.setState({ sessions: [s1, s2] });

    const view = render(<SessionList query="" narrow={false} />);
    fireEvent.contextMenu(view.getByRole("button", { name: "proj" }));
    fireEvent.click(view.getByRole("menuitem", { name: "归档 2 个会话" }));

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

  it("查看子会话时侧栏自动展开分组、露出并高亮当前子会话行且最小入屏", () => {
    const parent = makeSession({ id: "p-active", title: "父会话", cwd: "/tmp/proj-a" });
    const child = makeSession({
      id: "c-active",
      parent_id: "p-active",
      title: "子会话",
      cwd: "/tmp/proj-a",
    });
    const other = makeSession({ id: "p-other", title: "其他会话", cwd: "/tmp/proj-b" });
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });
    useMesh.setState({
      sessions: [parent, child, other],
      activeId: "p-other",
      mode: "chat",
    });

    const view = render(<SessionList query="" narrow={false} />);
    // 先折叠 proj-a 分组。
    fireEvent.click(view.getByText("proj-a"));
    expect(view.container.querySelector('[data-session-id="p-active"]')).toBeNull();

    // 通过外部动作切入子会话 c-active：应自动展开 proj-a、在父会话下露出并高亮子会话行且最小入屏。
    scrollIntoView.mockClear();
    act(() => {
      useMesh.setState({ activeId: "c-active" });
    });
    const parentRow = view.container.querySelector('[data-session-id="p-active"]');
    const childRow = view.container.querySelector('[data-session-id="c-active"]');
    expect(parentRow).toBeTruthy();
    expect(childRow).toBeTruthy();
    expect(childRow?.className).toMatch(/childRowOn/);
    expect(parentRow?.className).not.toMatch(/rowOn/);
    expect(scrollIntoView).toHaveBeenCalledWith({ block: "nearest" });
  });

  it("活跃子代理超过 3 个时默认折叠为「更多 (N)」可展开收起，且置顶含子会话包层标记 data-row-bundle 不叠加缩进", () => {
    const pinnedParent = makeSession({
      id: "p-flux",
      title: "FluxLLM开发",
      pinned_at: 2_000,
    });
    const pinnedSolo = makeSession({
      id: "p-solo",
      title: "MeshAgent开发",
      pinned_at: 1_000,
    });
    const kids = Array.from({ length: 8 }, (_, idx) =>
      makeSession({
        id: `c-${idx + 1}`,
        parent_id: "p-flux",
        title: `子代理任务-${idx + 1}`,
        status: "running",
        updated_at: 10_000 - idx * 100,
      }),
    );
    useMesh.setState({ sessions: [pinnedParent, pinnedSolo, ...kids], activeId: "p-solo" });

    const view = render(<SessionList query="" narrow={false} />);
    const bundle = view.container.querySelector("[data-row-bundle]");
    expect(bundle).not.toBeNull();
    expect(bundle?.querySelector('[data-session-id="p-flux"]')).not.toBeNull();
    // 空闲与运行中主会话均保留固定宽度状态槽位，杜绝转圈时标题右移产生伪二级缩进。
    expect(
      view.container.querySelector('[data-session-id="p-flux"] [data-status-slot]'),
    ).not.toBeNull();
    expect(
      view.container.querySelector('[data-session-id="p-solo"] [data-status-slot]'),
    ).not.toBeNull();

    // 默认收起为单行汇总
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(0);
    const summaryBtn = view.getByRole("button", { name: "8 个子代理 · 8 运行中" });
    expect(summaryBtn.getAttribute("aria-expanded")).toBe("false");

    // 点击展开为 3 个预览 + 「更多 (5)」与「收起」入口
    fireEvent.click(summaryBtn);
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(3);
    const moreBtn = view.getByRole("button", { name: "更多 (5)" });
    expect(moreBtn.getAttribute("aria-expanded")).toBe("false");

    // 展开全部 8 个子代理，再点「收起」恢复为单行汇总
    fireEvent.click(moreBtn);
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(8);
    const collapseBtn = view.getByRole("button", { name: "收起" });
    expect(collapseBtn.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(collapseBtn);
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(0);

    // 处于折叠态时切入第 6 个子代理，仍自动展开并确保当前子代理可见
    act(() => {
      useMesh.setState({ activeId: "c-6" });
    });
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(3);
    expect(
      view.container.querySelector('[data-child-row="true"][data-session-id="c-6"]'),
    ).not.toBeNull();
  });

  it("子代理默认收起为单行汇总，写出待处理与运行中的数量，可展开与再收起", () => {
    const parent = makeSession({
      id: "p-3",
      title: "FluxLLM开发",
      status: "running",
      updated_at: 20_000,
    });
    const kids = [1, 2, 3].map((i) =>
      makeSession({
        id: `k-${i}`,
        parent_id: "p-3",
        title: `子代理-${i}`,
        status: i === 1 ? "waiting_approval" : "running",
        updated_at: 20_000 - i,
      }),
    );
    useMesh.setState({ sessions: [parent, ...kids], activeId: "p-3" });
    const view = render(<SessionList query="" narrow={false} />);
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(0);
    fireEvent.click(view.getByRole("button", { name: "3 个子代理 · 1 待处理 · 2 运行中" }));
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(3);
    fireEvent.click(view.getByRole("button", { name: "收起" }));
    expect(view.container.querySelectorAll('[data-child-row="true"]')).toHaveLength(0);
  });

  it("空闲但有后台任务的会话在时间前写出数量，运行中不写", () => {
    const idle = makeSession({ id: "p-bg", title: "值守会话", active_bg_tasks: 2 });
    const busy = makeSession({
      id: "p-run",
      title: "忙碌会话",
      status: "running",
      active_bg_tasks: 3,
    });
    useMesh.setState({ sessions: [idle, busy] });
    const view = render(<SessionList query="" narrow={false} />);
    expect(view.getByText("后台 2")).toBeTruthy();
    expect(view.queryByText("后台 3")).toBeNull();
  });
});
